use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rand::Rng;
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::{
    QueueConfig,
    backend::Backend,
    fetch::ClaimedJob,
    job::{JobContext, JobId},
    leader::MAINTENANCE_ROLE,
    worker::WorkerRegistry,
};

pub(crate) const NOTIFY_CHANNEL: &str = "eddyq_job";

/// How far an idle fetcher may back off, as a multiple of the configured
/// `fetch_poll_interval`. Expressed as a multiple so that shortening the
/// interval to tighten delayed-job latency still tightens the worst case.
const IDLE_BACKOFF_MAX_FACTOR: u32 = 8;

/// Hard ceiling on the idle backoff regardless of the configured interval.
/// A queue that has been quiet for a while should still notice a job whose
/// `scheduled_at` has just passed within a reasonable time, and nothing
/// publishes a wakeup at that moment.
const IDLE_BACKOFF_ABSOLUTE_MAX: Duration = Duration::from_secs(30);

/// How often the leader reconciles concurrency counters, independent of
/// `sweep_interval`.
///
/// Counter drift is a bug, not a routine event, and repairing it is never
/// urgent — a lane that has lost a slot stays wrong for minutes at worst.
/// Deliberately decoupled from the sweep: `sweep_interval` is tuned for how
/// fast a dead worker's jobs come back (500ms in the test suite), and opening a
/// transaction that often to look for damage that is almost never there wastes
/// a connection every tick and puts the maintenance loop in contention with
/// shutdown's own reclaim.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(300);

/// The furthest an idle fetcher will back off for a given poll interval.
fn idle_ceiling(poll_interval: Duration) -> Duration {
    poll_interval
        .saturating_mul(IDLE_BACKOFF_MAX_FACTOR)
        .min(IDLE_BACKOFF_ABSOLUTE_MAX)
}

/// One step of the idle escalation, clamped to `ceiling`.
fn escalate_idle(current: Duration, ceiling: Duration) -> Duration {
    current.saturating_mul(2).min(ceiling)
}

/// Shared set of in-flight job IDs for the batch heartbeat task. Also read
/// by `Queue::shutdown_with(ShutdownMode::Force)` so we can proactively
/// reclaim jobs this pod has claimed but won't get to finish.
pub(crate) type InFlightJobs = Arc<std::sync::Mutex<HashSet<i64>>>;

/// What the fetcher and the workers share about this process's worker slots.
#[derive(Clone)]
struct WorkerSlots {
    /// One permit per worker not running a job. The fetcher claims only this many.
    idle: Arc<Semaphore>,
    in_flight: InFlightJobs,
    /// The subset of `in_flight` a worker has taken. The rest never ran, so a
    /// stop returns them without counting a stall.
    started: InFlightJobs,
}

pub(crate) struct RuntimeHandles {
    /// None once `stop_fetcher` has awaited it.
    pub fetcher: Option<JoinHandle<()>>,
    pub workers: Vec<JoinHandle<()>>,
    pub sweeper: JoinHandle<()>,
    pub scheduler: JoinHandle<()>,
    pub cleanup: JoinHandle<()>,
    pub listener: Option<JoinHandle<()>>,
    pub heartbeat: JoinHandle<()>,
    pub leader: JoinHandle<()>,
    /// Snapshot read-source for force-shutdown reclaim. Owned here so it
    /// stays alive as long as the runtime is running.
    pub in_flight: InFlightJobs,
    /// The subset of `in_flight` a worker has taken; the rest never started.
    pub started: InFlightJobs,
}

impl RuntimeHandles {
    /// Abort every spawned task without awaiting. Used by force/abandon
    /// shutdown — Tokio drops the futures on next yield.
    pub fn abort_all(&self) {
        if let Some(h) = self.fetcher.as_ref() {
            h.abort();
        }
        for h in &self.workers {
            h.abort();
        }
        self.sweeper.abort();
        self.scheduler.abort();
        self.cleanup.abort();
        if let Some(h) = self.listener.as_ref() {
            h.abort();
        }
        self.heartbeat.abort();
        self.leader.abort();
    }

    /// Snapshot abort handles for every spawned task. Lets a caller initiate
    /// a graceful `await_all` (which consumes `self`) while keeping the ability
    /// to forcibly abort the runtime if the await exceeds a deadline.
    pub fn abort_handle_list(&self) -> Vec<tokio::task::AbortHandle> {
        let mut v = Vec::with_capacity(7 + self.workers.len());
        if let Some(h) = self.fetcher.as_ref() {
            v.push(h.abort_handle());
        }
        v.push(self.sweeper.abort_handle());
        v.push(self.scheduler.abort_handle());
        v.push(self.cleanup.abort_handle());
        v.push(self.heartbeat.abort_handle());
        v.push(self.leader.abort_handle());
        if let Some(h) = self.listener.as_ref() {
            v.push(h.abort_handle());
        }
        for h in &self.workers {
            v.push(h.abort_handle());
        }
        v
    }

    /// Waits for the fetcher to exit after the shutdown token fired, so no
    /// claim lands after this returns: a claim already sent to the database
    /// completes and records its jobs in `in_flight` before the fetcher sees
    /// the token. Bounded by `limit` (a claim stuck on the database); past it
    /// the fetcher is aborted and a claim it may still commit is left to the
    /// stale sweep.
    pub async fn stop_fetcher(&mut self, limit: std::time::Duration) {
        let Some(mut fetcher) = self.fetcher.take() else {
            return;
        };
        if tokio::time::timeout(limit, &mut fetcher).await.is_err() {
            fetcher.abort();
            warn!(
                limit_ms = limit.as_millis() as u64,
                "fetcher did not stop in time; aborted (a claim in progress is left to the stale sweep)"
            );
        }
    }
}

pub(crate) fn start<B: Backend>(
    backend: Arc<B>,
    registry: Arc<WorkerRegistry>,
    config: QueueConfig,
    queues: Vec<String>,
    shutdown: CancellationToken,
) -> RuntimeHandles {
    let (tx, rx) = mpsc::channel::<ClaimedJob>(config.worker_concurrency.max(1));
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    let wakeup = Arc::new(tokio::sync::Notify::new());

    // Shared in-flight job set for batch heartbeats.
    let in_flight: InFlightJobs = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let started: InFlightJobs = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let slots = WorkerSlots {
        idle: Arc::new(Semaphore::new(config.worker_concurrency)),
        in_flight: in_flight.clone(),
        started: started.clone(),
    };

    // Leader election state.
    let is_leader = Arc::new(AtomicBool::new(false));
    let maintenance_id = Uuid::new_v4();

    let fetcher = tokio::spawn(fetch_loop(
        backend.clone(),
        tx,
        config.clone(),
        registry.clone(),
        queues,
        shutdown.clone(),
        wakeup.clone(),
        slots.clone(),
    ));

    let workers = (0..config.worker_concurrency)
        .map(|n| {
            tokio::spawn(worker_loop(
                n,
                backend.clone(),
                registry.clone(),
                rx.clone(),
                config.clone(),
                shutdown.clone(),
                slots.clone(),
            ))
        })
        .collect();

    let heartbeat = tokio::spawn(heartbeat_loop(
        backend.clone(),
        in_flight.clone(),
        config.clone(),
        shutdown.clone(),
    ));

    let leader = tokio::spawn(leader_loop(
        backend.clone(),
        maintenance_id,
        is_leader.clone(),
        config.clone(),
        shutdown.clone(),
    ));

    let sweeper = tokio::spawn(sweeper_loop(
        backend.clone(),
        config.clone(),
        shutdown.clone(),
        is_leader.clone(),
    ));

    let scheduler = tokio::spawn(scheduler_loop(
        backend.clone(),
        config.clone(),
        shutdown.clone(),
        is_leader.clone(),
    ));

    let cleanup = tokio::spawn(cleanup_loop(
        backend.clone(),
        config.clone(),
        shutdown.clone(),
        is_leader.clone(),
    ));

    // Wakeup listener (LISTEN/NOTIFY for PG, pubsub for Redis). The backend
    // returns `None` when configured to skip (e.g. PgBouncer in transaction
    // mode), in which case the fetcher relies on poll-interval only.
    let listener = if config.poll_only {
        None
    } else {
        backend
            .clone()
            .spawn_wakeup_listener(wakeup.clone(), shutdown.clone())
    };

    RuntimeHandles {
        fetcher: Some(fetcher),
        workers,
        sweeper,
        scheduler,
        cleanup,
        listener,
        heartbeat,
        leader,
        in_flight,
        started,
    }
}

#[allow(clippy::too_many_arguments)]
async fn fetch_loop<B: Backend>(
    backend: Arc<B>,
    tx: mpsc::Sender<ClaimedJob>,
    config: QueueConfig,
    registry: Arc<WorkerRegistry>,
    queues: Vec<String>,
    shutdown: CancellationToken,
    wakeup: Arc<tokio::sync::Notify>,
    slots: WorkerSlots,
) {
    let worker_id = Uuid::new_v4();
    let kinds = registry.kinds();
    info!(%worker_id, ?kinds, ?queues, "eddyq fetcher started");
    let _ = registry; // keep registry alive only for kinds snapshot

    // Backoff for an idle queue, reset the moment there is work again.
    //
    // Every empty poll still costs a full claim transaction, and on Postgres
    // that transaction opens by taking `FOR UPDATE` on the subscribed queues'
    // rows. In a deployment with several worker services that statement was
    // measured at 40% of total database load -- paid almost entirely by
    // fetchers finding nothing. The cost scales with processes times poll
    // rate, so it grows every time a service scales out.
    //
    // Backing off does not delay new work: an enqueue publishes a wakeup
    // (LISTEN/NOTIFY on Postgres, pubsub on Redis) and the select! below
    // treats that as a reset. What it does delay, by at most the ceiling, is
    // noticing that a job's `scheduled_at` has passed, since nothing notifies
    // at that moment. The ceiling is therefore expressed as a multiple of the
    // operator's configured interval rather than an absolute -- whoever
    // shortened the interval for delayed-job latency keeps that guarantee.
    let ceiling = idle_ceiling(config.fetch_poll_interval);
    let mut idle_backoff = config.fetch_poll_interval;

    loop {
        if shutdown.is_cancelled() {
            break;
        }

        // Claim only what an idle worker can start now. A row claimed ahead of a
        // free worker holds its concurrency budget and waits behind a job that may
        // run for minutes, while an idle worker elsewhere cannot have it. Rescuing
        // it from the buffer is worse: the claimer still runs it when a worker frees
        // up, so the job executes twice.
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            permit = slots.idle.acquire() => match permit {
                Ok(permit) => drop(permit),
                Err(_) => break,
            },
        }
        // Only this loop takes permits, so this many stay available through the claim.
        let capacity = slots.idle.available_permits();
        let batch_size = config.fetch_batch_size.min(capacity);
        let claimed = match backend
            .claim_batch(worker_id, batch_size, &kinds, &queues)
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                error!(?err, "fetch failed");
                tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(config.fetch_cooldown) => continue,
                }
            }
        };

        let got = claimed.len();
        // Every claimed job is recorded before any is handed over: heartbeating
        // from the claim leaves no gap before a worker takes it, and a stop that
        // waits for this loop to exit finds all of them in `in_flight`.
        {
            let mut set = slots.in_flight.lock().expect("in_flight lock poisoned");
            for job in &claimed {
                set.insert(job.id);
            }
        }
        for job in claimed {
            slots
                .idle
                .try_acquire()
                .expect("claimed no more jobs than idle workers")
                .forget();
            // Workers stop receiving once the token fires: a job not handed over
            // stays in `in_flight` for the stop to return to the queue.
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                sent = tx.send(job) => if sent.is_err() {
                    debug!("worker channel closed, fetcher exiting");
                    return;
                },
            }
        }
        if shutdown.is_cancelled() {
            break;
        }

        // A full batch signals a deep backlog — re-fetch immediately instead
        // of sleeping, otherwise throughput caps at batch_size / cooldown
        // (~100 jobs/s at defaults). Waiting for an idle worker at the top of
        // the loop applies backpressure once workers are saturated.
        if got == batch_size && got > 0 {
            continue;
        }

        let sleep = if got == 0 {
            let s = jitter(idle_backoff);
            idle_backoff = escalate_idle(idle_backoff, ceiling);
            s
        } else {
            // Work exists: forget the queue was ever quiet.
            idle_backoff = config.fetch_poll_interval;
            config.fetch_cooldown
        };

        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            () = wakeup.notified() => {
                // A notify means work arrived, so the backoff is stale
                // regardless of what the last fetch returned -- reset before
                // re-polling or the first job after a quiet spell would be
                // claimed at the ceiling's pace.
                idle_backoff = config.fetch_poll_interval;
                // Immediate re-poll after a notify, but respect fetch_cooldown so a
                // notify storm can't trigger back-to-back fetches.
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(config.fetch_cooldown) => {}
                }
            }
            () = tokio::time::sleep(sleep) => {}
        }
    }

    info!("eddyq fetcher stopped");
}

async fn worker_loop<B: Backend>(
    n: usize,
    backend: Arc<B>,
    registry: Arc<WorkerRegistry>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<ClaimedJob>>>,
    config: QueueConfig,
    shutdown: CancellationToken,
    slots: WorkerSlots,
) {
    let WorkerSlots {
        idle: idle_workers,
        in_flight,
        started,
    } = slots;
    let worker_id = Uuid::new_v4();
    info!(worker = n, %worker_id, "eddyq worker started");

    loop {
        let job = {
            let mut guard = rx.lock().await;
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                next = guard.recv() => next,
            }
        };

        let Some(mut job) = job else { break };
        started
            .lock()
            .expect("started lock poisoned")
            .insert(job.id);
        // Back on every path out of this iteration, so a slot cannot leak.
        let _idle_again = IdleOnDrop(&idle_workers);

        let ctx = JobContext {
            id: job.id,
            kind: job.kind.clone(),
            attempt: job.attempt,
            max_attempts: job.max_attempts,
            stalled_count: job.stalled_count,
            max_stalled_count: job.max_stalled_count,
            worker_id,
        };

        let handler = match registry.get(&job.kind) {
            Ok(h) => h,
            Err(err) => {
                warn!(id = job.id, kind = %job.kind, ?err, "no handler for job kind");
                let entry = crate::error::HandlerFailure {
                    message: err.to_string(),
                    name: Some("UnknownKind".into()),
                    ..Default::default()
                }
                .as_error_entry();
                if let Err(db_err) = backend
                    .mark_failed(job.id, job.worker_id, entry, None)
                    .await
                {
                    error!(?db_err, "failed to mark unknown-kind job as failed");
                }
                finished(&in_flight, &started, job.id);
                continue;
            }
        };

        // Hand the payload to the handler without a deep clone — it isn't
        // read again on this code path.
        let inner = handler(std::mem::take(&mut job.payload), ctx);
        let caught_fut = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(inner));

        // If the queue has a configured default timeout, wrap the handler in
        // `tokio::time::timeout`. On timeout, synthesize a JobResult::Err so
        // the downstream retry/fail plumbing treats it like any other failure.
        // The queue's own timeout wins; the runtime default is only a backstop
        // against a handler that never returns at all, which would otherwise
        // hold its concurrency slot for as long as the process lives.
        let effective_timeout = job.timeout.or(config.default_job_timeout);
        let result = match effective_timeout {
            Some(t) => match tokio::time::timeout(t, caught_fut).await {
                Ok(caught) => caught,
                Err(_elapsed) => Ok(Err(anyhow::anyhow!(format!("job timed out after {:?}", t)))),
            },
            None => caught_fut.await,
        };

        // The job stays in the in-flight set until its outcome is recorded: a
        // force stop that aborts this worker mid-write must find the row in
        // its snapshot and return it (reclaim skips rows no longer running).
        match result {
            Ok(Ok(value)) => {
                let stored = match value {
                    serde_json::Value::Null => None,
                    other => Some(other),
                };
                if let Err(err) = backend.mark_completed(job.id, job.worker_id, stored).await {
                    error!(id = job.id, ?err, "failed to mark job completed");
                }
            }
            Ok(Err(err)) => {
                // If the handler attached a HandlerFailure (via downcast), honor
                // its directive. Otherwise build a minimal failure from the
                // anyhow display.
                let failure = err
                    .downcast_ref::<crate::error::HandlerFailure>()
                    .cloned()
                    .unwrap_or_else(|| crate::error::HandlerFailure::from_message(err.to_string()));
                let retry_at = match failure.directive {
                    Some(crate::error::Directive::Cancel) => None,
                    Some(crate::error::Directive::Retry { delay_ms }) => {
                        Some(chrono::Utc::now() + chrono::Duration::milliseconds(delay_ms as i64))
                    }
                    None => retry_schedule(job.attempt, job.max_attempts, &config),
                };
                warn!(
                    id = job.id, attempt = job.attempt, max = job.max_attempts,
                    retry_at = ?retry_at, directive = ?failure.directive,
                    error = %failure, "job failed"
                );
                if let Err(db_err) = backend
                    .mark_failed(job.id, job.worker_id, failure.as_error_entry(), retry_at)
                    .await
                {
                    error!(id = job.id, ?db_err, "failed to record job failure");
                }
            }
            Err(panic) => {
                let msg = panic_message(&panic);
                let retry_at = retry_schedule(job.attempt, job.max_attempts, &config);
                error!(id = job.id, attempt = job.attempt, retry_at = ?retry_at, msg = %msg, "job panicked");
                let entry = crate::error::HandlerFailure {
                    message: msg,
                    name: Some("Panic".into()),
                    ..Default::default()
                }
                .as_error_entry();
                if let Err(db_err) = backend
                    .mark_failed(job.id, job.worker_id, entry, retry_at)
                    .await
                {
                    error!(id = job.id, ?db_err, "failed to record panic");
                }
            }
        }
        finished(&in_flight, &started, job.id);
    }

    info!(worker = n, "eddyq worker stopped");
}

/// Forgets a job once it is recorded as finished, never before: a stop that
/// reads `in_flight` must see every job whose row may still be running.
fn finished(in_flight: &InFlightJobs, started: &InFlightJobs, id: i64) {
    in_flight
        .lock()
        .expect("in_flight lock poisoned")
        .remove(&id);
    started.lock().expect("started lock poisoned").remove(&id);
}

/// Marks a worker idle again when its job is finished, whichever way it finished.
struct IdleOnDrop<'a>(&'a Semaphore);

impl Drop for IdleOnDrop<'_> {
    fn drop(&mut self) {
        self.0.add_permits(1);
    }
}

/// Single shared heartbeat loop — one round trip every `heartbeat_interval`
/// regardless of concurrency. Replaces per-job heartbeat tasks.
async fn heartbeat_loop<B: Backend>(
    backend: Arc<B>,
    in_flight: InFlightJobs,
    config: QueueConfig,
    shutdown: CancellationToken,
) {
    info!("eddyq heartbeat loop started");
    let mut interval = tokio::time::interval(config.heartbeat_interval);
    interval.tick().await; // first tick fires immediately; skip it
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            _ = interval.tick() => {
                let ids: Vec<i64> = {
                    let set = in_flight.lock().expect("in_flight lock poisoned");
                    set.iter().copied().collect()
                };
                if ids.is_empty() {
                    continue;
                }
                if let Err(err) = backend.update_heartbeat_batch(&ids).await {
                    warn!(?err, count = ids.len(), "batch heartbeat update failed");
                }
            }
        }
    }
    info!("eddyq heartbeat loop stopped");
}

/// Leader election loop — runs try_elect on a regular cadence. Sets `is_leader`
/// so other loops can gate maintenance work on leadership.
async fn leader_loop<B: Backend>(
    backend: Arc<B>,
    worker_id: Uuid,
    is_leader: Arc<AtomicBool>,
    config: QueueConfig,
    shutdown: CancellationToken,
) {
    if !config.maintenance {
        // Never a candidate: is_leader stays false, so the sweeper, scheduler
        // and cleanup loops idle, and there is nothing to resign on shutdown.
        info!(%worker_id, "eddyq maintenance disabled; not running for leader");
        return;
    }
    info!(%worker_id, "eddyq leader loop started");
    let refresh_interval =
        Duration::from_secs(config.leader_lease_secs / 3).max(Duration::from_secs(5));
    let mut interval = tokio::time::interval(refresh_interval);

    // Subscribe to peer-resignation pings so we can fire an immediate election
    // when the current leader gracefully shuts down. Optional — falls back to
    // tick-driven elections if the backend can't (or won't) provide it.
    let resign_notify = Arc::new(tokio::sync::Notify::new());
    let _resign_listener = backend
        .clone()
        .spawn_leader_resign_listener(resign_notify.clone(), shutdown.clone());

    let try_elect_once = |reason: &'static str, was: &Arc<AtomicBool>| {
        let backend = backend.clone();
        let was = was.clone();
        async move {
            match backend
                .leader_try_elect(worker_id, MAINTENANCE_ROLE, config.leader_lease_secs)
                .await
            {
                Ok(won) => {
                    let prev = was.swap(won, Ordering::Relaxed);
                    if won && !prev {
                        info!(%worker_id, reason, "elected as maintenance leader");
                    } else if !won && prev {
                        warn!(%worker_id, reason, "lost maintenance leadership");
                    }
                }
                Err(err) => {
                    warn!(?err, reason, "leader election failed");
                }
            }
        }
    };

    // Run an immediate election before entering the tick loop so maintenance
    // tasks (sweeper, scheduler, cleanup) can start working right away.
    try_elect_once("initial", &is_leader).await;
    interval.tick().await; // consume the first tick (already ran above)

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            () = resign_notify.notified() => {
                // A peer resigned — if we're not the leader, race for the lease.
                if !is_leader.load(Ordering::Relaxed) {
                    try_elect_once("peer_resigned", &is_leader).await;
                }
            }
            _ = interval.tick() => {
                try_elect_once("tick", &is_leader).await;
            }
        }
    }

    // On shutdown, resign if we were leader so another pod can take over immediately.
    if is_leader.load(Ordering::Relaxed) {
        if let Err(err) = backend.leader_resign(worker_id, MAINTENANCE_ROLE).await {
            warn!(?err, "leader resign failed on shutdown");
        } else {
            info!(%worker_id, "resigned maintenance leadership on shutdown");
        }
    }

    info!("eddyq leader loop stopped");
}

async fn sweeper_loop<B: Backend>(
    backend: Arc<B>,
    config: QueueConfig,
    shutdown: CancellationToken,
    is_leader: Arc<AtomicBool>,
) {
    info!("eddyq sweeper started");
    // `None` means due, so a process that boots into already-drifted counters
    // repairs them on its first sweep rather than five minutes in. Deliberately
    // not `Instant::now() - RECONCILE_INTERVAL`: Instant is CLOCK_MONOTONIC on
    // Linux and starts at zero at boot, so that subtraction panics on a host
    // that came up less than RECONCILE_INTERVAL ago.
    let mut last_reconcile: Option<std::time::Instant> = None;
    let mut interval = tokio::time::interval(config.sweep_interval);
    interval.tick().await; // immediate
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            _ = interval.tick() => {
                if !is_leader.load(Ordering::Relaxed) {
                    continue;
                }
                match backend.sweep_stale(config.stale_after).await {
                    Ok(0) => {}
                    Ok(n) => info!(recovered = n, "sweeper recovered stale jobs"),
                    Err(err) => error!(?err, "sweeper failed"),
                }
                // Runs after the sweep, so counters the sweep just gave back
                // are already reflected and this only sees genuine drift.
                // Warn rather than info: a counter that disagrees with its own
                // jobs is a bug somewhere, and silently repairing it on a timer
                // would hide that.
                if last_reconcile.is_none_or(|t| t.elapsed() >= RECONCILE_INTERVAL) {
                    last_reconcile = Some(std::time::Instant::now());
                    match backend.reconcile_counters().await {
                        Ok((0, 0)) => {}
                        Ok((groups, queues)) => warn!(
                            groups, queues,
                            "reconciled concurrency counters that had drifted above their running jobs"
                        ),
                        Err(err) => error!(?err, "counter reconcile failed"),
                    }
                }
            }
        }
    }
    info!("eddyq sweeper stopped");
}

async fn scheduler_loop<B: Backend>(
    backend: Arc<B>,
    config: QueueConfig,
    shutdown: CancellationToken,
    is_leader: Arc<AtomicBool>,
) {
    info!("eddyq scheduler started");
    let mut interval = tokio::time::interval(config.scheduler_interval);
    interval.tick().await;
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            _ = interval.tick() => {
                if !is_leader.load(Ordering::Relaxed) {
                    continue;
                }
                match backend.schedule_tick().await {
                    Ok(0) => {}
                    Ok(n) => info!(enqueued = n, "scheduler enqueued due jobs"),
                    Err(err) => warn!(?err, "scheduler tick failed"),
                }
            }
        }
    }
    info!("eddyq scheduler stopped");
}

async fn cleanup_loop<B: Backend>(
    backend: Arc<B>,
    config: QueueConfig,
    shutdown: CancellationToken,
    is_leader: Arc<AtomicBool>,
) {
    let retention = crate::fetch::Retention {
        completed_secs: config.completed_retention.map(|d| d.as_secs()),
        failed_secs: config.failed_retention.map(|d| d.as_secs()),
        cancelled_secs: config.cancelled_retention.map(|d| d.as_secs()),
        batch_secs: config.batch_retention.map(|d| d.as_secs()),
        completed_count: config.completed_retention_count,
        failed_count: config.failed_retention_count,
        cancelled_count: config.cancelled_retention_count,
        batch_count: config.batch_retention_count,
    };
    // Short-circuit if nothing is configured — nothing to do.
    if retention.is_disabled() {
        debug!("cleanup disabled (all retentions None)");
        return;
    }
    info!("eddyq cleanup started");
    let mut interval = tokio::time::interval(config.cleanup_interval);
    interval.tick().await;
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            _ = interval.tick() => {
                if !is_leader.load(Ordering::Relaxed) {
                    continue;
                }
                match backend.cleanup(retention).await {
                    Ok((0, 0, 0, 0)) => {}
                    Ok((c, f, x, b)) => info!(
                        completed = c, failed = f, cancelled = x, batches = b,
                        "cleanup deleted old finalized rows"
                    ),
                    Err(err) => warn!(?err, "cleanup failed"),
                }
            }
        }
    }
    info!("eddyq cleanup stopped");
}

fn jitter(base: Duration) -> Duration {
    let nanos = u64::try_from(base.as_nanos().min(u128::from(u64::MAX))).unwrap_or(u64::MAX);
    let tenth = nanos / 10;
    let extra = if tenth == 0 {
        0
    } else {
        rand::thread_rng().gen_range(0..tenth)
    };
    base + Duration::from_nanos(extra.max(10_000_000))
}

fn panic_message(panic: &Box<dyn std::any::Any + Send + 'static>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        (*s).to_owned()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "job panicked".to_owned()
    }
}

fn retry_schedule(
    attempt: i32,
    max_attempts: i32,
    config: &QueueConfig,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if attempt >= max_attempts {
        None
    } else {
        Some(crate::retry::backoff_until(
            attempt,
            config.retry_base,
            config.retry_max,
        ))
    }
}

pub(crate) async fn await_all(handles: RuntimeHandles) {
    if let Some(h) = handles.fetcher {
        let _ = h.await;
    }
    for h in handles.workers {
        let _ = h.await;
    }
    let _ = handles.sweeper.await;
    let _ = handles.scheduler.await;
    let _ = handles.cleanup.await;
    if let Some(h) = handles.listener {
        let _ = h.await;
    }
    let _ = handles.heartbeat.await;
    let _ = handles.leader.await;
}

// JobId import so the `id = job_id` tracing field resolves cleanly.
#[allow(dead_code)]
fn _assert_job_id_type(_: JobId) {}

#[cfg(test)]
mod idle_backoff_tests {
    use super::*;

    /// The point of the escalation is that an idle fleet stops paying for
    /// empty polls. Each of those polls opens a claim transaction, and on
    /// Postgres that transaction locks the queue row, so the cost is borne by
    /// the database rather than the worker.
    #[test]
    fn escalates_from_the_configured_interval_up_to_the_ceiling() {
        let interval = Duration::from_secs(1);
        let ceiling = idle_ceiling(interval);
        assert_eq!(
            ceiling,
            Duration::from_secs(8),
            "8x the configured interval"
        );

        let mut d = interval;
        let steps: Vec<u64> = (0..5)
            .map(|_| {
                d = escalate_idle(d, ceiling);
                d.as_secs()
            })
            .collect();
        assert_eq!(
            steps,
            vec![2, 4, 8, 8, 8],
            "doubles, then holds at the ceiling"
        );
    }

    /// Delayed jobs are the case with no wakeup: nothing publishes when a
    /// `scheduled_at` passes, so the backoff is the worst-case latency for
    /// noticing one. Shortening the interval has to shorten that worst case,
    /// which is why the ceiling is a multiple rather than an absolute.
    #[test]
    fn a_shorter_interval_buys_a_shorter_worst_case() {
        assert_eq!(
            idle_ceiling(Duration::from_millis(250)),
            Duration::from_secs(2)
        );
        assert_eq!(idle_ceiling(Duration::from_secs(1)), Duration::from_secs(8));
    }

    /// ...but a long interval must not push the worst case out indefinitely.
    #[test]
    fn the_absolute_ceiling_still_applies_to_a_long_interval() {
        let ceiling = idle_ceiling(Duration::from_secs(60));
        assert_eq!(ceiling, IDLE_BACKOFF_ABSOLUTE_MAX);
        assert_eq!(
            escalate_idle(Duration::from_secs(60), ceiling),
            IDLE_BACKOFF_ABSOLUTE_MAX,
            "an interval already past the ceiling is clamped, never doubled"
        );
    }
}
