//! A process claims only what its idle workers can start. These cover what that must
//! not break: slots always come back, other processes get the work a busy one left,
//! concurrency holds, every job runs once, and shutdown loses nothing. Require a running
//! Postgres at `DATABASE_URL`, like integration.rs.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use eddyq_core::{
    Job, JobContext, JobResult, Queue, QueueConfig, ShutdownMode, Worker, async_trait,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

fn config(worker_concurrency: usize) -> QueueConfig {
    QueueConfig {
        fetch_poll_interval: Duration::from_millis(50),
        fetch_cooldown: Duration::from_millis(10),
        fetch_batch_size: 10,
        worker_concurrency,
        heartbeat_interval: Duration::from_millis(100),
        sweep_interval: Duration::from_millis(200),
        // Short enough that a job waiting behind others would look dead if nothing
        // heartbeated it, long enough for a loaded test machine.
        stale_after: Duration::from_secs(2),
        retry_base: Duration::from_millis(20),
        retry_max: Duration::from_millis(100),
        scheduler_interval: Duration::from_millis(100),
        poll_only: false,
        ..Default::default()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Probe {
    n: u64,
    ms: u64,
}

impl Job for Probe {
    const KIND: &'static str = "probe";
    fn max_attempts(&self) -> i32 {
        3
    }
}

/// What every process's workers saw, shared across processes in one test.
#[derive(Default)]
struct Seen {
    runs: Mutex<HashMap<u64, usize>>,
}

#[derive(Clone)]
struct ProbeWorker {
    seen: Arc<Seen>,
    running: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

impl ProbeWorker {
    fn new(seen: &Arc<Seen>) -> Self {
        Self {
            seen: seen.clone(),
            running: Arc::default(),
            peak: Arc::default(),
        }
    }
}

#[async_trait]
impl Worker<Probe> for ProbeWorker {
    async fn perform(&self, job: Probe, _ctx: JobContext) -> JobResult {
        *self.seen.runs.lock().unwrap().entry(job.n).or_default() += 1;
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(job.ms)).await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn states(pool: &PgPool) -> HashMap<String, i64> {
    sqlx::query_as::<_, (String, i64)>("SELECT state, COUNT(*) FROM eddyq_jobs GROUP BY state")
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

async fn stalled_total(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(SUM(stalled_count), 0)::bigint FROM eddyq_jobs")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn wait_all_finished(pool: &PgPool, within: Duration) {
    tokio::time::timeout(within, async {
        loop {
            let s = states(pool).await;
            if s.get("pending").copied().unwrap_or(0) == 0
                && s.get("running").copied().unwrap_or(0) == 0
                && s.get("scheduled").copied().unwrap_or(0) == 0
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("jobs should finish");
}

#[derive(Debug, Serialize, Deserialize)]
struct Failing {
    how: String,
}

impl Job for Failing {
    const KIND: &'static str = "failing";
    fn max_attempts(&self) -> i32 {
        1
    }
}

struct FailingWorker;

#[async_trait]
impl Worker<Failing> for FailingWorker {
    async fn perform(&self, job: Failing, _ctx: JobContext) -> JobResult {
        match job.how.as_str() {
            "panic" => panic!("explicit panic"),
            "error" => Err(anyhow::anyhow!("explicit failure")),
            _ => {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            }
        }
    }
}

/// With one worker, a leaked slot would stop the process claiming for good. Every way a
/// job can end has to hand the slot back.
#[sqlx::test(migrations = "./migrations")]
async fn a_slot_comes_back_however_a_job_ends(pool: PgPool) {
    let seen = Arc::new(Seen::default());
    let queue = Queue::builder(pool.clone())
        .register::<Failing, _>(FailingWorker)
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(QueueConfig {
            default_job_timeout: Some(Duration::from_millis(200)),
            ..config(1)
        })
        .build();

    for how in ["panic", "error", "hang"] {
        for _ in 0..3 {
            queue.enqueue(&Failing { how: how.into() }).await.unwrap();
        }
    }
    for n in 0..5 {
        queue.enqueue(&Probe { n, ms: 1 }).await.unwrap();
    }
    queue.start().unwrap();

    wait_all_finished(&pool, Duration::from_secs(20)).await;
    queue.shutdown().await.unwrap();

    let s = states(&pool).await;
    assert_eq!(s.get("failed").copied(), Some(9), "{s:?}");
    assert_eq!(s.get("completed").copied(), Some(5), "{s:?}");
    assert_eq!(seen.runs.lock().unwrap().len(), 5);
}

/// The point of claiming only for idle workers: what a busy process has not started is
/// still there for another process.
#[sqlx::test(migrations = "./migrations")]
async fn another_process_takes_what_a_busy_one_left(pool: PgPool) {
    let seen = Arc::new(Seen::default());
    let busy = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(config(1))
        .build();

    busy.enqueue(&Probe { n: 0, ms: 3000 }).await.unwrap();
    for n in 1..=4 {
        busy.enqueue(&Probe { n, ms: 10 }).await.unwrap();
    }
    busy.start().unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(seen.runs.lock().unwrap().len(), 1, "only one job started");

    let other = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(config(1))
        .build();
    other.start().unwrap();

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if seen.runs.lock().unwrap().len() == 5 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the idle process should run the waiting jobs while the first still works");
    assert!(started.elapsed() < Duration::from_secs(2));

    wait_all_finished(&pool, Duration::from_secs(10)).await;
    other.shutdown().await.unwrap();
    busy.shutdown().await.unwrap();
    assert!(seen.runs.lock().unwrap().values().all(|runs| *runs == 1));
    assert_eq!(stalled_total(&pool).await, 0);
}

/// Mixed short and long jobs across two processes, including jobs longer than
/// `stale_after`: nothing runs twice, nothing looks dead, and neither process goes over
/// its concurrency, by its own count and by the rows it holds in the database.
#[sqlx::test(migrations = "./migrations")]
async fn mixed_load_runs_each_job_once_within_concurrency(pool: PgPool) {
    const JOBS: u64 = 300;
    let seen = Arc::new(Seen::default());
    let first = ProbeWorker::new(&seen);
    let second = ProbeWorker::new(&seen);
    let queue_a = Queue::builder(pool.clone())
        .register::<Probe, _>(first.clone())
        .config(config(4))
        .build();
    let queue_b = Queue::builder(pool.clone())
        .register::<Probe, _>(second.clone())
        .config(config(2))
        .build();

    let mut state = 7u64;
    for n in 0..JOBS {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let ms = match (state >> 33) % 100 {
            0..=69 => (state >> 40) % 10,
            70..=97 => 20 + (state >> 40) % 80,
            _ => 2_500,
        };
        queue_a.enqueue(&Probe { n, ms }).await.unwrap();
    }

    queue_a.start().unwrap();
    queue_b.start().unwrap();

    let peak_rows = Arc::new(AtomicUsize::new(0));
    let peak_rows_writer = peak_rows.clone();
    let sampler_pool = pool.clone();
    let row_sampler = tokio::spawn(async move {
        loop {
            let running: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM eddyq_jobs WHERE state = 'running'")
                    .fetch_one(&sampler_pool)
                    .await
                    .unwrap();
            peak_rows_writer.fetch_max(running as usize, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    wait_all_finished(&pool, Duration::from_secs(60)).await;
    row_sampler.abort();
    queue_a.shutdown().await.unwrap();
    queue_b.shutdown().await.unwrap();

    let runs = seen.runs.lock().unwrap().clone();
    assert_eq!(runs.len() as u64, JOBS, "every job ran");
    let repeated: Vec<_> = runs.iter().filter(|(_, count)| **count != 1).collect();
    assert!(
        repeated.is_empty(),
        "jobs that ran more than once: {repeated:?}"
    );
    assert_eq!(
        stalled_total(&pool).await,
        0,
        "no job was recovered as stalled"
    );

    assert!(first.peak.load(Ordering::SeqCst) <= 4);
    assert!(second.peak.load(Ordering::SeqCst) <= 2);
    assert!(
        peak_rows.load(Ordering::SeqCst) <= 6,
        "running rows reached {}, over the 6 workers that exist",
        peak_rows.load(Ordering::SeqCst)
    );
    assert_eq!(
        states(&pool).await.get("completed").copied(),
        Some(JOBS as i64)
    );
}

/// A graceful stop under load leaves nothing stuck: what it had not started goes to the
/// next process, and nothing runs twice.
#[sqlx::test(migrations = "./migrations")]
async fn drain_under_load_loses_nothing(pool: PgPool) {
    const JOBS: u64 = 40;
    let seen = Arc::new(Seen::default());
    let first = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(config(3))
        .build();
    for n in 0..JOBS {
        first.enqueue(&Probe { n, ms: 100 }).await.unwrap();
    }
    first.start().unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    first.shutdown().await.unwrap();

    let next = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(config(3))
        .build();
    next.start().unwrap();
    wait_all_finished(&pool, Duration::from_secs(30)).await;
    next.shutdown().await.unwrap();

    let runs = seen.runs.lock().unwrap().clone();
    assert_eq!(runs.len() as u64, JOBS);
    assert!(runs.values().all(|count| *count == 1), "{runs:?}");
    assert_eq!(
        states(&pool).await.get("completed").copied(),
        Some(JOBS as i64)
    );
}

/// A forced stop may repeat what it interrupted, which is its contract, but must not lose
/// anything or leave a row running.
#[sqlx::test(migrations = "./migrations")]
async fn force_under_load_loses_nothing(pool: PgPool) {
    const JOBS: u64 = 40;
    let seen = Arc::new(Seen::default());
    let first = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(config(3))
        .build();
    for n in 0..JOBS {
        first.enqueue(&Probe { n, ms: 100 }).await.unwrap();
    }
    first.start().unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    first.shutdown_with(ShutdownMode::Force).await.unwrap();

    assert_eq!(
        states(&pool).await.get("running").copied().unwrap_or(0),
        0,
        "force returns everything it held"
    );

    let next = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(config(3))
        .build();
    next.start().unwrap();
    wait_all_finished(&pool, Duration::from_secs(30)).await;
    next.shutdown().await.unwrap();

    assert_eq!(seen.runs.lock().unwrap().len() as u64, JOBS);
    assert_eq!(
        states(&pool).await.get("completed").copied(),
        Some(JOBS as i64)
    );
}

/// A small worker pool with a large fetch batch must still claim only what it can start.
#[sqlx::test(migrations = "./migrations")]
async fn a_large_batch_size_does_not_over_claim(pool: PgPool) {
    let seen = Arc::new(Seen::default());
    let worker = ProbeWorker::new(&seen);
    let queue = Queue::builder(pool.clone())
        .register::<Probe, _>(worker.clone())
        .config(QueueConfig {
            fetch_batch_size: 100,
            ..config(2)
        })
        .build();
    for n in 0..20 {
        queue.enqueue(&Probe { n, ms: 400 }).await.unwrap();
    }
    queue.start().unwrap();
    // Wait for the condition, not a fixed time: on a loaded machine the first
    // claim can take longer than any fixed sleep.
    let running = || async { states(&pool).await.get("running").copied().unwrap_or(0) };
    tokio::time::timeout(Duration::from_secs(10), async {
        while running().await < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both workers should start a job");
    // Then never more claimed than the two workers can run, across at least one
    // round of jobs finishing and the fetcher claiming again.
    let until = tokio::time::Instant::now() + Duration::from_millis(1_000);
    while tokio::time::Instant::now() < until {
        let now = running().await;
        assert!(now <= 2, "{now} jobs claimed by 2 workers");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(worker.peak.load(Ordering::SeqCst) <= 2);
    assert!(
        seen.runs.lock().unwrap().len() > 2,
        "the fetcher kept claiming"
    );
    queue.shutdown_with(ShutdownMode::Force).await.unwrap();
}

async fn stalls_by_id(pool: &PgPool) -> HashMap<i64, (String, i32, i32)> {
    sqlx::query_as::<_, (i64, String, i32, i32)>(
        "SELECT id, state, stalled_count, attempt FROM eddyq_jobs",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(id, state, stalled, attempt)| (id, (state, stalled, attempt)))
    .collect()
}

/// A job claimed but never started goes back without a stall: a stop it never
/// ran in must not fail a job that already stalled once. Deterministic, at the
/// backend: claim, then release.
#[sqlx::test(migrations = "./migrations")]
async fn an_unstarted_job_goes_back_without_a_stall(pool: PgPool) {
    use eddyq_core::fetch::{claim_batch, reclaim_in_flight, release_unstarted};

    let q = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&Arc::default()))
        .build();
    for n in 0..3 {
        q.enqueue(&Probe { n, ms: 0 }).await.unwrap();
    }
    // Every job already stalled once and has no stall budget left.
    sqlx::query("UPDATE eddyq_jobs SET stalled_count = 1, max_stalled_count = 1")
        .execute(&pool)
        .await
        .unwrap();

    let kinds = vec!["probe".to_string()];
    let queues = vec!["default".to_string()];
    // Enqueue stamps the due time from this clock, so a row can be a moment
    // ahead of the database's; claim until all three are taken.
    let worker_id = uuid::Uuid::new_v4();
    let mut ids: Vec<i64> = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while ids.len() < 3 {
            let claimed = claim_batch(&pool, worker_id, 10, &kinds, &queues)
                .await
                .unwrap();
            ids.extend(claimed.iter().map(|j| j.id));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("all three are claimed");
    ids.sort_unstable();

    assert_eq!(release_unstarted(&pool, &ids[..2]).await.unwrap(), 2);
    // Releasing twice is a no-op: only running rows move.
    assert_eq!(release_unstarted(&pool, &ids[..2]).await.unwrap(), 0);
    // A job that ran is reclaimed with a stall, which exhausts its budget.
    assert_eq!(reclaim_in_flight(&pool, &ids[2..]).await.unwrap(), 1);

    let rows = stalls_by_id(&pool).await;
    for id in &ids[..2] {
        assert_eq!(rows[id], ("pending".to_string(), 1, 0), "job {id}");
    }
    assert_eq!(rows[&ids[2]].0, "failed");
    assert_eq!(rows[&ids[2]].1, 2);
    let running: i32 =
        sqlx::query_scalar("SELECT COALESCE(SUM(running_count), 0)::int FROM eddyq_queues")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(running, 0, "the queue's running count comes back");

    // The released jobs still run.
    q.start().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while states(&pool).await.get("completed").copied().unwrap_or(0) < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("released jobs complete");
    q.shutdown().await.unwrap();
}

/// Deploy-style drains under load, each stopping with jobs claimed but not yet
/// taken by a worker: no drain counts a stall, so jobs that already stalled once
/// (no budget left) are never failed, and none is left running.
#[sqlx::test(migrations = "./migrations")]
async fn drains_never_count_a_stall(pool: PgPool) {
    const JOBS: u64 = 300;
    let seen = Arc::new(Seen::default());
    let setup = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .build();
    for n in 0..JOBS {
        setup.enqueue(&Probe { n, ms: n % 3 }).await.unwrap();
    }
    sqlx::query("UPDATE eddyq_jobs SET stalled_count = 1, max_stalled_count = 1")
        .execute(&pool)
        .await
        .unwrap();

    for round in 0..40u64 {
        let q = Queue::builder(pool.clone())
            .register::<Probe, _>(ProbeWorker::new(&seen))
            .config(config(8))
            .build();
        q.start().unwrap();
        tokio::time::sleep(Duration::from_millis(15 + round % 7 * 5)).await;
        q.shutdown().await.unwrap();
        let s = states(&pool).await;
        assert_eq!(s.get("running").copied().unwrap_or(0), 0, "round {round}");
        assert_eq!(s.get("failed").copied().unwrap_or(0), 0, "round {round}");
        if s.get("pending").copied().unwrap_or(0) == 0 {
            break;
        }
    }
    let last = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .config(config(8))
        .build();
    last.start().unwrap();
    wait_all_finished(&pool, Duration::from_secs(30)).await;
    last.shutdown().await.unwrap();

    assert_eq!(
        stalled_total(&pool).await,
        JOBS as i64,
        "no stall was counted"
    );
    let runs = seen.runs.lock().unwrap().clone();
    assert_eq!(runs.len() as u64, JOBS);
    assert!(
        runs.values().all(|count| *count == 1),
        "drain repeats nothing"
    );
}

/// A forced stop counts a stall only for jobs a worker actually started.
#[sqlx::test(migrations = "./migrations")]
async fn force_counts_a_stall_only_for_started_jobs(pool: PgPool) {
    const JOBS: u64 = 200;
    let seen = Arc::new(Seen::default());
    let setup = Queue::builder(pool.clone())
        .register::<Probe, _>(ProbeWorker::new(&seen))
        .build();
    for n in 0..JOBS {
        setup.enqueue(&Probe { n, ms: 20 }).await.unwrap();
    }
    // Budget for every round below, so a stall is visible rather than failing the job.
    sqlx::query("UPDATE eddyq_jobs SET max_stalled_count = 100")
        .execute(&pool)
        .await
        .unwrap();

    let n_of: HashMap<i64, i64> =
        sqlx::query_as::<_, (i64, i64)>("SELECT id, (payload->>'n')::bigint FROM eddyq_jobs")
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .collect();

    for round in 0..10u64 {
        let before = stalls_by_id(&pool).await;
        let runs_before = seen.runs.lock().unwrap().clone();
        let q = Queue::builder(pool.clone())
            .register::<Probe, _>(ProbeWorker::new(&seen))
            .config(config(8))
            .build();
        q.start().unwrap();
        tokio::time::sleep(Duration::from_millis(30 + round * 7)).await;
        q.shutdown_with(ShutdownMode::Force).await.unwrap();

        let after = stalls_by_id(&pool).await;
        let runs_after = seen.runs.lock().unwrap().clone();
        assert_eq!(
            states(&pool).await.get("running").copied().unwrap_or(0),
            0,
            "round {round}"
        );
        for (id, (state, stalled, _)) in &after {
            let was = before[id].1;
            if *stalled > was {
                assert_eq!(state, "pending", "round {round}, job {id}");
                let n = u64::try_from(n_of[id]).unwrap();
                let ran = runs_after.get(&n).copied().unwrap_or(0)
                    > runs_before.get(&n).copied().unwrap_or(0);
                assert!(ran, "round {round}: job {id} stalled but never started");
            }
        }
        if after.values().all(|(s, _, _)| s == "completed") {
            break;
        }
    }
}
