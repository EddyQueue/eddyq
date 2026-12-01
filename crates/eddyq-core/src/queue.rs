use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::{
    backend::{Backend, CleanState, PgBackend},
    enqueue::{EnqueueOptions, EnqueueResult},
    error::{Error, Result},
    job::Job,
    runtime::{self, RuntimeHandles},
    worker::{Worker, WorkerRegistry},
};

#[derive(Debug, Clone)]
pub struct QueueConfig {
    pub fetch_poll_interval: Duration,
    pub fetch_cooldown: Duration,
    pub fetch_batch_size: usize,
    pub worker_concurrency: usize,
    pub heartbeat_interval: Duration,
    pub sweep_interval: Duration,
    pub stale_after: Duration,
    pub retry_base: Duration,
    pub retry_max: Duration,
    pub scheduler_interval: Duration,
    /// How often the cleanup task runs.
    pub cleanup_interval: Duration,
    /// Delete completed jobs older than this. `None` = keep forever.
    /// Default: 24h.
    pub completed_retention: Option<Duration>,
    /// Delete failed jobs older than this. `None` = keep forever.
    /// Default: 7 days.
    pub failed_retention: Option<Duration>,
    /// Delete cancelled jobs older than this. `None` = keep forever.
    /// Default: 7 days.
    pub cancelled_retention: Option<Duration>,
    /// Delete finalized batch rows (`eddyq_batches`) older than this. `None`
    /// keeps them forever (table grows unbounded for batch-heavy workloads).
    /// Default: 7 days.
    pub batch_retention: Option<Duration>,
    /// Keep at most this many completed jobs. `None` = no count cap.
    /// Independent of `completed_retention` (age): on each cleanup tick a row
    /// is deleted if it exceeds *either* the age window *or* the count cap
    /// (OR semantics). Useful as a hard memory bound on Redis,
    /// where 24h of completed-job retention can be tens of GB at high
    /// throughput. Default: `None`.
    pub completed_retention_count: Option<i64>,
    /// Keep at most this many failed jobs. See `completed_retention_count`.
    /// Default: `None`.
    pub failed_retention_count: Option<i64>,
    /// Keep at most this many cancelled jobs. See `completed_retention_count`.
    /// Default: `None`.
    pub cancelled_retention_count: Option<i64>,
    /// Keep at most this many finalized batch rows. See
    /// `completed_retention_count`. Default: `None`.
    pub batch_retention_count: Option<i64>,
    /// When `true`, do not spawn a LISTEN/NOTIFY listener. Use this when connected
    /// through PgBouncer in transaction-pooling mode (LISTEN is incompatible).
    pub poll_only: bool,
    /// Leader election lease duration in seconds. The elected leader refreshes
    /// its lease every `leader_lease_secs / 3` seconds. Default: 30.
    pub leader_lease_secs: u64,
    /// When `false`, this process never runs for the maintenance leader role, so
    /// it never runs the stale sweep, the cron scheduler or retention cleanup.
    /// It still fetches, runs and heartbeats its own jobs. Use it for a
    /// consumer that should leave maintenance to another fleet (for example a
    /// worker in another language serving one queue). Default: `true`.
    pub maintenance: bool,
    /// Backstop timeout for a handler on a queue that sets none of its own.
    /// A queue's `default_timeout_ms` still wins where it is set. Default: 6h.
    ///
    /// The default exists because unbounded is the wrong failure mode for a
    /// queue. A handler that never returns — an HTTP call with no deadline is
    /// the usual way — holds its concurrency slot forever. Nothing recovers it:
    /// the heartbeat keeps reporting healthy, because the process really is
    /// alive, so `sweep_stale` is blind to it by construction. One such handler
    /// per slot silently stops a lane for good. That is not hypothetical; it
    /// cost a production deployment two days of stale data before anyone
    /// noticed, and the only reason it was possible is that the default here
    /// used to be "wait forever".
    ///
    /// Six hours rather than something tight: orchestration jobs that fan out
    /// large backfills legitimately run for hours, and a backstop that trips on
    /// healthy work is worse than none. It is meant to catch the wedge, not to
    /// police runtime. Set a per-queue `default_timeout_ms` for anything that
    /// wants a real deadline, and `None` here to opt back out entirely.
    pub default_job_timeout: Option<Duration>,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            fetch_poll_interval: Duration::from_secs(1),
            fetch_cooldown: Duration::from_millis(100),
            fetch_batch_size: 10,
            worker_concurrency: 10,
            heartbeat_interval: Duration::from_secs(15),
            sweep_interval: Duration::from_secs(30),
            stale_after: Duration::from_secs(60),
            retry_base: Duration::from_secs(1),
            retry_max: Duration::from_secs(300),
            scheduler_interval: Duration::from_secs(5),
            cleanup_interval: Duration::from_secs(300), // 5 min
            completed_retention: Some(Duration::from_secs(24 * 60 * 60)), // 24h
            failed_retention: Some(Duration::from_secs(7 * 24 * 60 * 60)), // 7d
            cancelled_retention: Some(Duration::from_secs(7 * 24 * 60 * 60)), // 7d
            batch_retention: Some(Duration::from_secs(7 * 24 * 60 * 60)), // 7d
            completed_retention_count: None,
            failed_retention_count: None,
            cancelled_retention_count: None,
            batch_retention_count: None,
            poll_only: false,
            leader_lease_secs: 30,
            maintenance: true,
            default_job_timeout: Some(Duration::from_secs(6 * 60 * 60)), // 6h
        }
    }
}

pub struct QueueBuilder<B: Backend = PgBackend> {
    backend: B,
    registry: WorkerRegistry,
    config: QueueConfig,
    line: String,
    queues: Vec<String>,
}

impl QueueBuilder<PgBackend> {
    /// Build a Postgres-backed queue. Equivalent to
    /// `QueueBuilder::with_backend(PgBackend::new(pool))` — kept as the
    /// primary constructor since Postgres is the default backend.
    pub fn new(pool: PgPool) -> Self {
        Self::with_backend(PgBackend::new(pool))
    }

    /// Delete jobs this consumer completes instead of keeping `completed`
    /// rows; see [`PgBackend::delete_on_complete`]. Default `false`.
    pub fn delete_on_complete(mut self, enabled: bool) -> Self {
        self.backend = self.backend.delete_on_complete(enabled);
        self
    }
}

impl<B: Backend> QueueBuilder<B> {
    /// Build a queue around any `Backend` impl. Use this for non-default
    /// backends (e.g. `RedisBackend`) or when you've constructed a
    /// `PgBackend` explicitly.
    pub fn with_backend(backend: B) -> Self {
        Self {
            backend,
            registry: WorkerRegistry::new(),
            config: QueueConfig::default(),
            line: crate::migrate::DEFAULT_LINE.to_owned(),
            queues: vec![crate::job::DEFAULT_QUEUE.to_owned()],
        }
    }

    /// Subscribe this queue's workers to specific named queues. Default is
    /// `["default"]`. Use named queues to split worker pools — e.g., one
    /// process on `["urgent"]` and another on `["default", "low"]`.
    pub fn subscribe_to<I, S>(mut self, queues: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.queues = queues.into_iter().map(Into::into).collect();
        if self.queues.is_empty() {
            self.queues.push(crate::job::DEFAULT_QUEUE.to_owned());
        }
        self
    }

    /// Name the migration line this queue uses. Default is `"main"`. Use
    /// distinct lines when you want multiple logical eddyq instances to track
    /// their migration histories separately. Lines do not isolate tables —
    /// for that, use separate Postgres schemas or databases.
    pub fn line(mut self, name: impl Into<String>) -> Self {
        self.line = name.into();
        self
    }

    pub fn register<J, W>(mut self, worker: W) -> Self
    where
        J: Job,
        W: Worker<J> + 'static,
    {
        self.registry.register::<J, W>(worker);
        self
    }

    /// Register a handler keyed by string `kind` (no `Job` trait required).
    /// Used by language bindings where the handler is a foreign function.
    pub fn register_dyn<F, Fut>(mut self, kind: impl Into<String>, f: F) -> Self
    where
        F: Fn(serde_json::Value, crate::job::JobContext) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::JobResult<serde_json::Value>>
            + Send
            + 'static,
    {
        self.registry.register_dyn(kind, f);
        self
    }

    pub fn config(mut self, config: QueueConfig) -> Self {
        self.config = config;
        self
    }

    pub fn worker_concurrency(mut self, n: usize) -> Self {
        self.config.worker_concurrency = n.max(1);
        self
    }

    pub fn fetch_poll_interval(mut self, d: Duration) -> Self {
        self.config.fetch_poll_interval = d;
        self
    }

    pub fn poll_only(mut self, yes: bool) -> Self {
        self.config.poll_only = yes;
        self
    }

    pub fn stale_after(mut self, d: Duration) -> Self {
        self.config.stale_after = d;
        self
    }

    /// Backstop timeout for handlers on queues that set none of their own.
    /// `None` restores the pre-0.2 behaviour of waiting forever.
    pub fn default_job_timeout(mut self, d: Option<Duration>) -> Self {
        self.config.default_job_timeout = d;
        self
    }

    pub fn heartbeat_interval(mut self, d: Duration) -> Self {
        self.config.heartbeat_interval = d;
        self
    }

    pub fn sweep_interval(mut self, d: Duration) -> Self {
        self.config.sweep_interval = d;
        self
    }

    pub fn cleanup_interval(mut self, d: Duration) -> Self {
        self.config.cleanup_interval = d;
        self
    }

    /// How often the leader scheduler loop fires due schedules + promotes
    /// delayed jobs. Default 5s. Lower values make interval schedules
    /// (`{ every: ms }` on Redis) more responsive.
    pub fn scheduler_interval(mut self, d: Duration) -> Self {
        self.config.scheduler_interval = d;
        self
    }

    /// Retention for completed jobs. `None` keeps them forever.
    pub fn completed_retention(mut self, d: Option<Duration>) -> Self {
        self.config.completed_retention = d;
        self
    }

    /// Retention for failed jobs. `None` keeps them forever.
    pub fn failed_retention(mut self, d: Option<Duration>) -> Self {
        self.config.failed_retention = d;
        self
    }

    /// Retention for cancelled jobs. `None` keeps them forever.
    pub fn cancelled_retention(mut self, d: Option<Duration>) -> Self {
        self.config.cancelled_retention = d;
        self
    }

    /// Retention for finalized batch rows. `None` keeps them forever — the
    /// `eddyq_batches` table grows unbounded for batch-heavy workloads.
    pub fn batch_retention(mut self, d: Option<Duration>) -> Self {
        self.config.batch_retention = d;
        self
    }

    /// Count cap for completed jobs — keep at most N newest. Combined with
    /// `completed_retention` (age) using OR semantics: a row is reaped if it
    /// exceeds either bound. `None` disables the count cap.
    pub fn completed_retention_count(mut self, n: Option<i64>) -> Self {
        self.config.completed_retention_count = n;
        self
    }

    /// Count cap for failed jobs. See `completed_retention_count`.
    pub fn failed_retention_count(mut self, n: Option<i64>) -> Self {
        self.config.failed_retention_count = n;
        self
    }

    /// Count cap for cancelled jobs. See `completed_retention_count`.
    pub fn cancelled_retention_count(mut self, n: Option<i64>) -> Self {
        self.config.cancelled_retention_count = n;
        self
    }

    /// Count cap for finalized batch rows. See `completed_retention_count`.
    pub fn batch_retention_count(mut self, n: Option<i64>) -> Self {
        self.config.batch_retention_count = n;
        self
    }

    pub fn leader_lease_secs(mut self, s: u64) -> Self {
        self.config.leader_lease_secs = s;
        self
    }

    /// See [`QueueConfig::maintenance`].
    pub fn maintenance(mut self, enabled: bool) -> Self {
        self.config.maintenance = enabled;
        self
    }

    pub fn build(self) -> Queue<B> {
        Queue {
            backend: Arc::new(self.backend),
            registry: Arc::new(self.registry),
            config: self.config,
            line: self.line,
            queues: self.queues,
            state: std::sync::Mutex::new(QueueState::Idle),
        }
    }
}

enum QueueState {
    Idle,
    Running {
        shutdown: CancellationToken,
        handles: RuntimeHandles,
    },
}

pub struct Queue<B: Backend = PgBackend> {
    backend: Arc<B>,
    registry: Arc<WorkerRegistry>,
    config: QueueConfig,
    line: String,
    queues: Vec<String>,
    state: std::sync::Mutex<QueueState>,
}

impl Queue<PgBackend> {
    /// Build a Postgres-backed queue from a `PgPool`. Preserves the original
    /// API; equivalent to `Queue::with_backend(PgBackend::new(pool))`.
    pub fn builder(pool: PgPool) -> QueueBuilder<PgBackend> {
        QueueBuilder::<PgBackend>::new(pool)
    }

    /// Direct access to the Postgres pool. Postgres-only. Used by the
    /// `hello.rs` example and by callers that want to issue raw SQL
    /// alongside their queue work.
    pub fn pool(&self) -> &PgPool {
        self.backend.pool()
    }

    // ---- Postgres-only inherent methods ----------------------------------

    /// Apply all pending schema migrations for this queue's line.
    pub async fn migrate(&self) -> Result<crate::migrate::MigrateReport> {
        self.backend.migrate_up(&self.line).await
    }

    pub async fn migrate_down(&self, max_steps: usize) -> Result<crate::migrate::MigrateReport> {
        self.backend.migrate_down(&self.line, max_steps).await
    }

    pub async fn migration_status(&self) -> Result<Vec<crate::migrate::MigrationStatus>> {
        self.backend.migration_status(&self.line).await
    }

    /// Enqueue a job inside the caller's transaction. The job row is only
    /// visible to workers if the user's transaction commits. On rollback the
    /// job — and any follow-on NOTIFY — are discarded. **Postgres only.**
    pub async fn enqueue_in_tx<J: Job>(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        job: &J,
    ) -> Result<EnqueueResult> {
        self.backend
            .enqueue_in_tx(tx, job, EnqueueOptions::default())
            .await
    }

    pub async fn enqueue_in_tx_with<J: Job>(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        job: &J,
        opts: EnqueueOptions,
    ) -> Result<EnqueueResult> {
        self.backend.enqueue_in_tx(tx, job, opts).await
    }

    /// Transactional bulk enqueue. All or nothing — rolls back with the user's tx.
    /// **Postgres only.**
    pub async fn enqueue_many_in_tx<J: Job>(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        jobs: &[J],
    ) -> Result<crate::enqueue::BulkEnqueueResult> {
        self.backend.enqueue_many_in_tx(tx, jobs).await
    }
}

impl<B: Backend> Queue<B> {
    /// The migration line this queue was built for (default: `"main"`).
    pub fn line(&self) -> &str {
        &self.line
    }

    /// Underlying backend (e.g. for capability inspection or backend-specific
    /// admin calls).
    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    /// Backend capability flags — what this queue can/can't do at runtime.
    pub fn caps(&self) -> crate::backend::BackendCaps {
        self.backend.caps()
    }

    pub async fn enqueue<J: Job>(&self, job: &J) -> Result<EnqueueResult> {
        let req = build_dyn_enqueue(job, EnqueueOptions::default())?;
        self.backend.enqueue(req).await
    }

    pub async fn enqueue_with<J: Job>(
        &self,
        job: &J,
        opts: EnqueueOptions,
    ) -> Result<EnqueueResult> {
        let req = build_dyn_enqueue(job, opts)?;
        self.backend.enqueue(req).await
    }

    /// Bulk-enqueue N jobs of the same kind in a single round-trip. Much
    /// faster than calling `enqueue` in a loop for large batches. Returns an
    /// aggregate count (inserted + skipped-via-unique-conflict); for per-row
    /// results, use `enqueue` in a loop.
    pub async fn enqueue_many<J: Job>(
        &self,
        jobs: &[J],
    ) -> Result<crate::enqueue::BulkEnqueueResult> {
        let mut reqs = Vec::with_capacity(jobs.len());
        for j in jobs {
            reqs.push(build_dyn_enqueue(j, EnqueueOptions::default())?);
        }
        self.backend.enqueue_many(reqs).await
    }

    /// Cancel a pending job by id. Returns `true` if cancelled, `false` if
    /// the job doesn't exist or is already running / finalized. Can't cancel
    /// a running job — the handler must cooperate for that.
    pub async fn cancel(&self, id: crate::job::JobId) -> Result<bool> {
        self.backend.cancel(id).await
    }

    /// Register or update a recurring schedule. Jobs will be auto-enqueued when
    /// each cron occurrence is due. Skip-missed semantics: one enqueue per tick,
    /// regardless of how many runs were missed while the scheduler was down.
    pub async fn add_schedule<J: Job>(&self, name: &str, cron_expr: &str, job: &J) -> Result<()> {
        let payload = serde_json::to_value(job)?;
        self.backend
            .upsert_schedule_raw(
                name,
                cron_expr,
                J::KIND,
                payload,
                job.priority(),
                job.max_attempts(),
                job.queue(),
            )
            .await
    }

    /// Register or update an interval-driven schedule (`{ every: ms }`).
    /// Fires every `interval_ms` from the moment the previous fire landed.
    /// Skip-missed semantics match `add_schedule`: a delayed leader doesn't
    /// catch up.
    pub async fn add_interval_schedule<J: Job>(
        &self,
        name: &str,
        interval: Duration,
        job: &J,
    ) -> Result<()> {
        let payload = serde_json::to_value(job)?;
        let interval_ms = i64::try_from(interval.as_millis())
            .map_err(|_| Error::InvalidArgument("interval too large".into()))?;
        self.backend
            .upsert_interval_schedule_raw(
                name,
                interval_ms,
                J::KIND,
                payload,
                job.priority(),
                job.max_attempts(),
                job.queue(),
            )
            .await
    }

    pub async fn remove_schedule(&self, name: &str) -> Result<bool> {
        self.backend.remove_schedule(name).await
    }

    pub async fn set_schedule_enabled(&self, name: &str, enabled: bool) -> Result<bool> {
        self.backend.set_schedule_enabled(name, enabled).await
    }

    pub async fn list_schedules(&self) -> Result<Vec<crate::schedule::Schedule>> {
        self.backend.list_schedules().await
    }

    /// Reconcile DB schedules against a code-declared list. Each entry is
    /// upserted; any DB schedule not in the list is deleted. Idempotent.
    pub async fn sync_schedules(
        &self,
        declared: &[crate::schedule::ScheduleDeclaration],
    ) -> Result<crate::schedule::SyncReport> {
        self.backend.sync_schedules(declared).await
    }

    /// Set the concurrency cap for a group. Jobs with `group_key(key)` will not
    /// run more than `max` at a time.
    pub async fn set_group_concurrency(&self, key: &str, max: i32) -> Result<()> {
        self.backend.group_set_concurrency(key, max).await
    }

    pub async fn pause_group(&self, key: &str) -> Result<()> {
        self.backend.group_set_paused(key, true).await
    }

    pub async fn resume_group(&self, key: &str) -> Result<()> {
        self.backend.group_set_paused(key, false).await
    }

    pub async fn get_group(&self, key: &str) -> Result<Option<crate::group::Group>> {
        self.backend.group_get(key).await
    }

    pub async fn list_groups(&self) -> Result<Vec<crate::group::Group>> {
        self.backend.group_list().await
    }

    /// Set a throughput rate limit: at most `count` jobs may *start* per `period`
    /// for this group. Independent of `max_concurrency` — both constraints apply.
    /// Useful for external-API rate limits (e.g. 1000 req/min for OpenAI).
    pub async fn set_group_rate(&self, key: &str, count: u32, period: Duration) -> Result<()> {
        self.backend.group_set_rate(key, count, period).await
    }

    pub async fn clear_group_rate(&self, key: &str) -> Result<()> {
        self.backend.group_clear_rate(key).await
    }

    // --- Pattern-based group rules -----------------------------------------

    /// Register a default-values rule for a group-key glob pattern. Any group
    /// whose key matches this pattern will be auto-configured with these
    /// defaults on its first `enqueue()`, unless you've already explicitly
    /// called `set_group_concurrency` / `set_group_rate` for that specific key.
    ///
    /// Patterns use `*` (any chars) and `?` (one char).
    pub async fn set_group_rule(&self, pattern: &str, rule: crate::group::GroupRule) -> Result<()> {
        self.backend.group_set_rule(pattern, rule).await
    }

    pub async fn remove_group_rule(&self, pattern: &str) -> Result<bool> {
        self.backend.group_remove_rule(pattern).await
    }

    pub async fn list_group_rules(&self) -> Result<Vec<crate::group::StoredRule>> {
        self.backend.group_list_rules().await
    }

    // --- Named-queue cross-process concurrency -----------------------------

    /// Cap the total concurrency of a named queue *across all worker
    /// processes*. Unlike `worker_concurrency` (which is per-process), this
    /// is a global cap enforced via a shared counter.
    pub async fn set_queue_concurrency(&self, name: &str, max: i32) -> Result<()> {
        self.backend.queue_set_concurrency(name, max).await
    }

    pub async fn pause_queue(&self, name: &str) -> Result<()> {
        self.backend.queue_set_paused(name, true).await
    }

    pub async fn resume_queue(&self, name: &str) -> Result<()> {
        self.backend.queue_set_paused(name, false).await
    }

    pub async fn get_queue(&self, name: &str) -> Result<Option<crate::named_queue::NamedQueue>> {
        self.backend.queue_get(name).await
    }

    pub async fn list_named_queues(&self) -> Result<Vec<crate::named_queue::NamedQueue>> {
        self.backend.queue_list().await
    }

    // --- Stats / read-only queries ----------------------------------------

    /// One-shot snapshot of job counts grouped by (queue, state). Single round
    /// trip — suitable as the landing query for a dashboard.
    pub async fn get_stats(&self) -> Result<crate::stats::JobStats> {
        self.backend.get_stats().await
    }

    /// Paginated job listing with optional filters. Ordered newest-first.
    pub async fn list_jobs(
        &self,
        filter: crate::stats::ListJobsFilter,
        pagination: crate::stats::Pagination,
    ) -> Result<crate::stats::JobList> {
        self.backend.list_jobs(filter, pagination).await
    }

    /// Set a default per-job timeout for jobs in this queue. Handlers that
    /// don't return within the duration are aborted and the job is marked
    /// failed (with retry if under `max_attempts`). Pass `None` to clear.
    pub async fn set_queue_timeout(&self, name: &str, timeout: Option<Duration>) -> Result<()> {
        self.backend.queue_set_timeout(name, timeout).await
    }

    /// Ad-hoc retention sweep. Deletes up to `limit`
    /// finalized jobs in `state` that are older than `grace`. Useful for
    /// one-shot pruning from admin tools or scripts; routine retention
    /// should go through the configured cleanup tick instead.
    pub async fn clean(&self, grace: Duration, limit: u32, state: CleanState) -> Result<u64> {
        self.backend.clean(grace, limit, state).await
    }

    pub fn start(&self) -> Result<()> {
        let mut state = self.state.lock().expect("queue state lock poisoned");
        if matches!(*state, QueueState::Running { .. }) {
            return Err(Error::AlreadyRunning);
        }

        let shutdown = CancellationToken::new();
        let handles = runtime::start(
            self.backend.clone(),
            self.registry.clone(),
            self.config.clone(),
            self.queues.clone(),
            shutdown.clone(),
        );

        info!(
            kinds = ?self.registry.kinds(),
            queues = ?self.queues,
            concurrency = self.config.worker_concurrency,
            backend = self.backend.caps().name,
            "eddyq queue started"
        );

        *state = QueueState::Running { shutdown, handles };
        Ok(())
    }

    /// Graceful shutdown: stop claiming new jobs, fire `AbortSignal` to
    /// in-flight handlers, await runtime tasks. Equivalent to
    /// `shutdown_with(ShutdownMode::Drain)`. Kept for back-compat.
    pub async fn shutdown(&self) -> Result<()> {
        self.shutdown_with(ShutdownMode::Drain).await
    }

    /// Drain with a hard ceiling: wait up to `grace` for in-flight handlers to
    /// finish, then escalate to force-reclaim (abort runtime tasks + return
    /// rows to `pending` via stalled-recovery). Returns within `grace`,
    /// regardless of handler hygiene.
    ///
    /// Use this instead of `shutdown_with(Drain)` when you need a bounded
    /// shutdown — typically on SIGTERM with a fixed k8s `terminationGracePeriod`.
    /// `Drain` itself remains unbounded for callers that want to wait indefinitely.
    pub async fn shutdown_drain_bounded(&self, grace: Duration) -> Result<DrainOutcome> {
        let (shutdown, handles) = {
            let mut state = self.state.lock().expect("queue state lock poisoned");
            match std::mem::replace(&mut *state, QueueState::Idle) {
                QueueState::Idle => return Err(Error::NotRunning),
                QueueState::Running { shutdown, handles } => (shutdown, handles),
            }
        };
        shutdown.cancel();
        let started = tokio::time::Instant::now();
        let mut handles = handles;
        // No claim may land after the snapshot below.
        handles.stop_fetcher(grace.min(FETCHER_STOP_LIMIT)).await;
        let grace = grace.saturating_sub(started.elapsed());
        let in_flight = handles.in_flight.clone();
        let started_jobs = handles.started.clone();

        // Keep the abort handles BEFORE awaiting. Dropping a JoinHandle does
        // NOT abort the underlying task; the AbortHandles are the only way to
        // actually stop the runtime once `await_all` is dropped on timeout.
        let abort_handles = handles.abort_handle_list();

        match tokio::time::timeout(grace, runtime::await_all(handles)).await {
            Ok(()) => {
                // Every worker finished its job, so what is left never started.
                let (_, leftover) = split_in_flight(&in_flight, &started_jobs);
                self.release(&leftover, "drain").await;
                info!(
                    returned = leftover.len(),
                    "eddyq queue stopped (drain, clean)"
                );
                Ok(DrainOutcome::Clean)
            }
            Err(_) => {
                for h in abort_handles {
                    h.abort();
                }
                // Jobs no worker took go back without a stall; only the ones
                // that ran count one.
                let (started, unstarted) = split_in_flight(&in_flight, &started_jobs);
                let released = self.release(&unstarted, "drain escalation").await;
                let reclaimed = match self.backend.reclaim_in_flight(&started).await {
                    Ok(n) => n,
                    Err(e) => {
                        warn!(?e, "reclaim_in_flight failed during drain escalation");
                        0
                    }
                };
                warn!(
                    grace_ms = grace.as_millis() as u64,
                    started = started.len(),
                    reclaimed,
                    released,
                    "drain timed out, escalated to force"
                );
                Ok(DrainOutcome::Escalated { reclaimed })
            }
        }
    }

    /// Returns claimed jobs no worker started to the queue without counting
    /// a stall (best effort: what is left is recovered by the stale sweep).
    async fn release(&self, ids: &[crate::JobId], how: &str) -> u64 {
        if ids.is_empty() {
            return 0;
        }
        match self.backend.release_unstarted(ids).await {
            Ok(n) => n,
            Err(e) => {
                warn!(
                    ?e,
                    how, "returning unstarted jobs failed; the stale sweep recovers them"
                );
                0
            }
        }
    }

    /// Stop the runtime in one of three modes — see [`ShutdownMode`] for the
    /// tradeoffs. The state transitions to `Idle` regardless of mode (you
    /// cannot resume a stopped Queue; build a new one).
    pub async fn shutdown_with(&self, mode: ShutdownMode) -> Result<()> {
        let (shutdown, handles) = {
            let mut state = self.state.lock().expect("queue state lock poisoned");
            match std::mem::replace(&mut *state, QueueState::Idle) {
                QueueState::Idle => return Err(Error::NotRunning),
                QueueState::Running { shutdown, handles } => (shutdown, handles),
            }
        };

        // Always fire the cancellation token first — runtime tasks (fetcher,
        // workers, sweeper, etc.) all check this and exit on next loop iter.
        // Handlers that captured the AbortSignal also see this fire.
        shutdown.cancel();
        let mut handles = handles;
        if !matches!(mode, ShutdownMode::Abandon) {
            // No claim may land after the jobs to return are collected: a claim
            // already sent to the database completes and is recorded first.
            handles.stop_fetcher(FETCHER_STOP_LIMIT).await;
        }

        match mode {
            ShutdownMode::Drain => {
                let in_flight = handles.in_flight.clone();
                let started = handles.started.clone();
                crate::runtime::await_all(handles).await;
                // Every worker finished its job, so what is left was claimed
                // but never started: back to the queue now, without a stall,
                // rather than waiting for the stale sweep.
                let (_, leftover) = split_in_flight(&in_flight, &started);
                self.release(&leftover, "drain").await;
                info!(returned = leftover.len(), "eddyq queue stopped (drain)");
            }
            ShutdownMode::Force => {
                handles.abort_all();
                // The fetcher has stopped, so every claimed job is in
                // `in_flight` until its row is finalized. Jobs no worker took
                // go back without a stall; only the ones that ran count one.
                // Both calls touch only rows still `running`, so a job a worker
                // finalizes meanwhile is skipped.
                let (ids, unstarted) = split_in_flight(&handles.in_flight, &handles.started);
                let released = self.release(&unstarted, "force").await;
                let reclaimed = match self.backend.reclaim_in_flight(&ids).await {
                    Ok(n) => n,
                    Err(e) => {
                        // Best-effort. We've already aborted the runtime; if
                        // reclaim fails the heartbeat sweep on another pod
                        // will recover the rows after `stale_after`. Log and
                        // move on — don't fail the shutdown.
                        tracing::warn!(?e, "reclaim_in_flight failed during force shutdown");
                        0
                    }
                };
                drop(handles);
                info!(
                    started = ids.len(),
                    reclaimed, released, "eddyq queue stopped (force)"
                );
            }
            ShutdownMode::Abandon => {
                handles.abort_all();
                drop(handles);
                info!("eddyq queue stopped (abandon)");
            }
        }

        Ok(())
    }
}

/// Build a `DynEnqueue` from a typed `Job` + options. Centralizes the
/// trait-default lookup logic so both `enqueue` and `enqueue_with` share it.
fn build_dyn_enqueue<J: Job>(job: &J, opts: EnqueueOptions) -> Result<crate::enqueue::DynEnqueue> {
    let payload = serde_json::to_value(job)?;
    let mut req = crate::enqueue::DynEnqueue::new(J::KIND, payload);
    req.max_attempts = opts.max_attempts.unwrap_or_else(|| job.max_attempts());
    req.max_stalled_count = opts
        .max_stalled_count
        .unwrap_or_else(|| job.max_stalled_count());
    req.priority = opts.priority.unwrap_or_else(|| job.priority());
    req.scheduled_at = opts.scheduled_at;
    req.unique_key = opts.unique_key.or_else(|| job.unique_key());
    req.group_key = opts.group_key.or_else(|| job.group_key());
    req.tags = opts.tags.unwrap_or_else(|| job.tags());
    req.metadata = opts
        .metadata
        .or_else(|| job.metadata())
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
    req.queue = opts.queue.unwrap_or_else(|| job.queue().to_owned());
    req.remove_on_complete = opts.remove_on_complete;
    req.remove_on_fail = opts.remove_on_fail;
    Ok(req)
}

/// How `Queue::shutdown_with` releases an in-flight worker pool. The right
/// choice depends on what's about to happen to the process:
///
/// * `Drain` — graceful. Stop claiming new jobs, fire `AbortSignal` to
///   in-flight handlers, then wait for them. Use for routine deploys.
///
/// * `Force` — fast. Stop claiming, fire `AbortSignal`, abort runtime
///   tasks, then **proactively reclaim** rows this pod claimed (set
///   `running` → `pending`, attempt++) so other pods can pick them up
///   immediately. Use when the pod is about to be killed.
///
/// * `Abandon` — last-resort. Drop the runtime without reclaiming. Rows
///   stay in `running` until another pod's heartbeat sweep finds them
///   stale (one `stale_after` cycle later). Use only on panic exits where
///   you don't trust the pool/connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownMode {
    Drain,
    Force,
    Abandon,
}

/// How long a stop waits for the fetcher to finish a claim already sent to
/// the database before aborting it.
const FETCHER_STOP_LIMIT: Duration = Duration::from_secs(10);

/// The claimed jobs left in the channel once the workers have stopped.
/// Splits this process's claimed jobs into (started by a worker, never started).
fn split_in_flight(
    in_flight: &crate::runtime::InFlightJobs,
    started: &crate::runtime::InFlightJobs,
) -> (Vec<crate::JobId>, Vec<crate::JobId>) {
    let claimed = in_flight.lock().expect("in_flight lock poisoned");
    let started = started.lock().expect("started lock poisoned");
    claimed.iter().copied().partition(|id| started.contains(id))
}

/// Result of a bounded-drain shutdown ([`Queue::shutdown_drain_bounded`]).
/// Reports whether the runtime drained cleanly inside the grace window or
/// whether the call escalated to a force reclaim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    /// All runtime tasks finished within the grace window. Only jobs claimed
    /// but never started were returned to the queue.
    Clean,
    /// Drain hit the grace ceiling. Runtime tasks were aborted and `reclaimed`
    /// rows were force-returned to `pending` (or `failed` if their stall budget
    /// was exhausted).
    Escalated { reclaimed: u64 },
}
