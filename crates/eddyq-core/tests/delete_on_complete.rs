//! `QueueBuilder::delete_on_complete(true)`: a consumer that deletes the jobs it
//! completes instead of keeping `completed` rows, with the same bookkeeping as a
//! normal completion. Requires a running Postgres at `DATABASE_URL`, like
//! integration.rs.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use eddyq_core::{
    EnqueueOptions, Job, JobContext, JobResult, Queue, QueueConfig, Worker, async_trait,
    batch::{BatchOptions, enqueue_batch},
    enqueue::DynEnqueue,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

fn config() -> QueueConfig {
    QueueConfig {
        fetch_poll_interval: Duration::from_millis(50),
        fetch_cooldown: Duration::from_millis(10),
        worker_concurrency: 4,
        heartbeat_interval: Duration::from_millis(100),
        sweep_interval: Duration::from_millis(500),
        stale_after: Duration::from_secs(10),
        retry_base: Duration::from_millis(20),
        retry_max: Duration::from_millis(100),
        scheduler_interval: Duration::from_millis(100),
        // No retention cleanup: every row left is one the completion kept.
        completed_retention: None,
        failed_retention: None,
        cancelled_retention: None,
        batch_retention: None,
        poll_only: false,
        ..Default::default()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Order {
    n: u64,
    fail: bool,
}

impl Job for Order {
    const KIND: &'static str = "order";
    fn max_attempts(&self) -> i32 {
        1
    }
}

#[derive(Clone, Default)]
struct OrderWorker {
    done: Arc<AtomicUsize>,
}

#[async_trait]
impl Worker<Order> for OrderWorker {
    async fn perform(&self, job: Order, _ctx: JobContext) -> JobResult {
        if job.fail {
            anyhow::bail!("order {} refused", job.n);
        }
        self.done.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn wait_until_settled(pool: &PgPool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let live = count(
                pool,
                "SELECT COUNT(*) FROM eddyq_jobs WHERE state IN ('pending', 'running', 'scheduled')",
            )
            .await;
            if live == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("jobs should settle");
}

/// Completed jobs leave no row, every group and queue slot comes back, and a
/// failed job is still kept for inspection.
#[sqlx::test(migrations = "./migrations")]
async fn completed_jobs_leave_no_row_and_give_their_slots_back(pool: PgPool) {
    let worker = OrderWorker::default();
    let queue = Queue::builder(pool.clone())
        .register::<Order, _>(worker.clone())
        .config(config())
        .subscribe_to(["orders".to_string()])
        .delete_on_complete(true)
        .build();

    for n in 0..6u64 {
        queue
            .enqueue_with(
                &Order { n, fail: n == 5 },
                EnqueueOptions {
                    queue: Some("orders".into()),
                    group_key: Some(format!("shop:{}", n % 2)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    queue.start().unwrap();
    wait_until_settled(&pool).await;
    queue.shutdown().await.unwrap();

    assert_eq!(worker.done.load(Ordering::SeqCst), 5);
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM eddyq_jobs WHERE state = 'completed'"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM eddyq_jobs WHERE state = 'failed'"
        )
        .await,
        1,
        "a failed job is kept"
    );
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM eddyq_jobs").await, 1);
    assert_eq!(
        count(
            &pool,
            "SELECT COALESCE(SUM(running_count), 0)::bigint FROM eddyq_groups"
        )
        .await,
        0,
        "group slots returned"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT COALESCE(SUM(running_count), 0)::bigint FROM eddyq_queues"
        )
        .await,
        0,
        "queue slots returned"
    );
}

/// Without the setting, completion keeps the row as before.
#[sqlx::test(migrations = "./migrations")]
async fn completion_keeps_the_row_by_default(pool: PgPool) {
    let worker = OrderWorker::default();
    let queue = Queue::builder(pool.clone())
        .register::<Order, _>(worker.clone())
        .config(config())
        .build();
    queue.enqueue(&Order { n: 1, fail: false }).await.unwrap();
    queue.start().unwrap();
    wait_until_settled(&pool).await;
    queue.shutdown().await.unwrap();

    assert_eq!(
        count(
            &pool,
            "SELECT COUNT(*) FROM eddyq_jobs WHERE state = 'completed'"
        )
        .await,
        1
    );
}

/// A deleted completion still settles its batch, and the batch's callback
/// fires once every item is done.
#[sqlx::test(migrations = "./migrations")]
async fn a_deleted_completion_still_settles_its_batch(pool: PgPool) {
    let worker = OrderWorker::default();
    let queue = Queue::builder(pool.clone())
        .register::<Order, _>(worker.clone())
        .config(config())
        .delete_on_complete(true)
        .build();

    let items = (0..3u64)
        .map(|n| DynEnqueue::new("order", serde_json::json!({ "n": n, "fail": false })))
        .collect::<Vec<_>>();
    let batch = enqueue_batch(
        &pool,
        items,
        BatchOptions {
            on_complete: Some(DynEnqueue::new(
                "order",
                serde_json::json!({ "n": 99, "fail": false }),
            )),
            metadata: serde_json::Value::Null,
        },
    )
    .await
    .unwrap();

    queue.start().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while worker.done.load(Ordering::SeqCst) < 4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("items and callback should run");
    wait_until_settled(&pool).await;
    queue.shutdown().await.unwrap();

    let (state, completed): (String, i32) =
        sqlx::query_as("SELECT state, completed FROM eddyq_batches WHERE id = $1")
            .bind(batch.batch_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "complete");
    assert_eq!(completed, 3);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM eddyq_jobs").await, 0);
}
