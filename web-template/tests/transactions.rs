//! Each database test gets one dedicated physical connection. Observing the
//! temp table again also proves the connection was returned and is usable.
use std::{
    env,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Waker},
    time::Duration,
};

use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, DbErr, Statement,
    TransactionTrait as _,
};
use tokio::time::timeout;
use web_template::{
    application::db::tx_manager::TxManager as _,
    infra::db::tx_manager::{SeaOrmTxManager, TransactionContext},
};

fn sql(text: &str) -> Statement {
    Statement::from_string(DbBackend::Postgres, text.to_owned())
}

async fn insert(conn: &impl ConnectionTrait, value: i32) -> Result<(), DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        "INSERT INTO tx_probe VALUES ($1)",
        [value.into()],
    );
    conn.execute_raw(stmt).await.map(|_| ())
}

struct Fixture {
    pool: Arc<DatabaseConnection>,
    ctx: Arc<TransactionContext>,
    manager: SeaOrmTxManager,
}

impl Fixture {
    async fn new() -> Self {
        let mut opts = ConnectOptions::new(env::var("TEST_DATABASE_URL").unwrap());
        opts.max_connections(1)
            .min_connections(1)
            .acquire_timeout(Duration::from_secs(3));
        let pool = Arc::new(Database::connect(opts).await.unwrap());
        pool.execute_unprepared("CREATE TEMP TABLE tx_probe (i integer PRIMARY KEY)")
            .await
            .unwrap();
        let ctx = Arc::new(TransactionContext::new());
        let manager = SeaOrmTxManager::new(pool.clone(), ctx.clone());
        Self { pool, ctx, manager }
    }

    async fn rows(&self) -> Vec<i32> {
        self.pool
            .query_all_raw(sql("SELECT i FROM tx_probe ORDER BY i"))
            .await
            .unwrap()
            .iter()
            .map(|row| row.try_get("", "i").unwrap())
            .collect()
    }
}

// Stop at the first suspension point. The competing call runs without first
// allowing the pending operation to finish, independently of server latency.
fn start<F: Future + ?Sized>(future: Pin<&mut F>) {
    assert!(
        future
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

#[tokio::test]
async fn unused_context_cannot_execute_sql_or_autobegin() {
    let ctx = TransactionContext::new();
    assert!(insert(&ctx, 1).await.is_err());
    ctx.finalize().await.unwrap();
    ctx.finalize().await.unwrap();
    assert!(ctx.query_one_raw(sql("SELECT 1")).await.is_err());
    assert!(ctx.execute_unprepared("SELECT 1").await.is_err());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn one_outer_transaction_per_scope() {
    let f = Fixture::new().await;
    let (a, b) = tokio::join!(f.manager.begin(), f.manager.begin());
    assert!(a.is_ok() ^ b.is_ok());
    let tx = a.or(b).unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    assert_eq!(
        f.ctx
            .query_all_raw(sql("SELECT * FROM tx_probe"))
            .await
            .unwrap()
            .len(),
        1
    );
    tx.commit().await.unwrap();
    assert!(insert(&*f.ctx, 2).await.is_err());
    assert!(f.manager.begin().await.is_err());
    f.ctx.finalize().await.unwrap();
    assert_eq!(f.rows().await, [1]);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn live_context_cannot_keep_a_dropped_transaction_open() {
    let f = Fixture::new().await;
    let tx = f.manager.begin().await.unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    drop(tx);
    assert!(insert(&*f.ctx, 2).await.is_err());
    assert_eq!(f.rows().await, Vec::<i32>::new());
    f.ctx.finalize().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn swallowed_sql_error_blocks_more_writes_and_commit() {
    let f = Fixture::new().await;
    let tx = f.manager.begin().await.unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    assert!(insert(&*f.ctx, 1).await.is_err());
    assert!(insert(&*f.ctx, 2).await.is_err());
    assert!(tx.commit().await.is_err());
    assert_eq!(f.rows().await, Vec::<i32>::new());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn savepoints_restore_the_parent_on_rollback_error_and_drop() {
    let f = Fixture::new().await;
    let mut tx = f.manager.begin().await.unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    let mut child = tx.begin_nested().await.unwrap();
    insert(&*f.ctx, 2).await.unwrap();
    let grandchild = child.begin_nested().await.unwrap();
    insert(&*f.ctx, 3).await.unwrap();
    grandchild.commit().await.unwrap();
    child.rollback().await.unwrap();
    let child = tx.begin_nested().await.unwrap();
    insert(&*f.ctx, 4).await.unwrap();
    drop(child);
    let child = tx.begin_nested().await.unwrap();
    assert!(insert(&*f.ctx, 1).await.is_err());
    assert!(child.commit().await.is_err());
    insert(&*f.ctx, 5).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(f.rows().await, [1, 5]);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn released_savepoint_is_still_covered_by_outer_rollback() {
    let f = Fixture::new().await;
    let mut tx = f.manager.begin().await.unwrap();
    let child = tx.begin_nested().await.unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    child.commit().await.unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(f.rows().await, Vec::<i32>::new());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn a_delayed_future_uses_the_level_where_it_is_polled() {
    let f = Fixture::new().await;
    let mut tx = f.manager.begin().await.unwrap();
    let child = tx.begin_nested().await.unwrap();
    let delayed = insert(&*f.ctx, 1);
    child.rollback().await.unwrap();
    delayed.await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(f.rows().await, [1]);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn concurrent_sql_fails_without_waiting_and_does_not_cancel_the_first_call() {
    let f = Fixture::new().await;
    let mut tx = f.manager.begin().await.unwrap();
    let mut first = Box::pin(insert(&*f.ctx, 1));
    start(first.as_mut());
    let second = timeout(Duration::from_secs(1), insert(&*f.ctx, 2))
        .await
        .unwrap();
    assert!(second.unwrap_err().to_string().contains("in flight"));
    assert!(tx.begin_nested().await.is_err());
    first.await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(f.rows().await, [1]);
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn terminating_during_sql_revokes_the_running_operation() {
    for mode in ["drop", "commit", "rollback", "finalize"] {
        let f = Fixture::new().await;
        let tx = f.manager.begin().await.unwrap();
        insert(&*f.ctx, 1).await.unwrap();
        let mut pending = Box::pin(insert(&*f.ctx, 2));
        start(pending.as_mut());
        match mode {
            "drop" => drop(tx),
            "commit" => assert!(tx.commit().await.is_err()),
            "rollback" => assert!(tx.rollback().await.is_err()),
            _ => {
                assert!(f.ctx.finalize().await.is_err());
                assert!(tx.commit().await.is_err());
            }
        }
        assert!(insert(&*f.ctx, 3).await.is_err());
        assert!(pending.await.is_err());
        assert!(f.rows().await.is_empty(), "{mode}");
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn cancelling_sql_discards_the_entire_stack() {
    let f = Fixture::new().await;
    let mut tx = f.manager.begin().await.unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    let child = tx.begin_nested().await.unwrap();
    let mut query = f.ctx.query_one_raw(sql("SELECT pg_sleep(0.05)"));
    start(query.as_mut());
    drop(query);
    assert!(child.commit().await.is_err());
    assert!(tx.commit().await.is_err());
    assert_eq!(f.rows().await, Vec::<i32>::new());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn cancelling_or_finalizing_while_waiting_for_pool_seals_the_context() {
    for cancel in [true, false] {
        let f = Fixture::new().await;
        let blocker = f.pool.begin().await.unwrap();
        let mut begin = f.manager.begin();
        start(begin.as_mut());
        assert!(insert(&*f.ctx, 1).await.is_err());
        if cancel {
            drop(begin);
            blocker.rollback().await.unwrap();
        } else {
            assert!(f.ctx.finalize().await.is_err());
            blocker.rollback().await.unwrap();
            assert!(begin.await.is_err());
        }
        assert!(f.manager.begin().await.is_err());
        assert_eq!(f.rows().await, Vec::<i32>::new());
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn finalizer_rolls_back_all_levels_even_with_live_handles() {
    let f = Fixture::new().await;
    let mut tx = f.manager.begin().await.unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    let child = tx.begin_nested().await.unwrap();
    insert(&*f.ctx, 2).await.unwrap();
    f.ctx.finalize().await.unwrap();
    f.ctx.finalize().await.unwrap();
    assert!(child.commit().await.is_err());
    assert!(tx.commit().await.is_err());
    assert_eq!(f.rows().await, Vec::<i32>::new());
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn finalizer_does_not_hide_a_confirmed_commit() {
    let f = Fixture::new().await;
    let tx = f.manager.begin().await.unwrap();
    insert(&*f.ctx, 1).await.unwrap();
    let mut commit = tx.commit();
    start(commit.as_mut());
    f.ctx.finalize().await.unwrap();
    assert!(insert(&*f.ctx, 2).await.is_err());
    commit.await.unwrap();
    assert_eq!(f.rows().await, [1]);
}

#[tokio::test]
async fn failed_begin_does_not_allow_a_stale_manager_to_rebind() {
    let ctx = Arc::new(TransactionContext::new());
    let manager = SeaOrmTxManager::new(Arc::new(DatabaseConnection::default()), ctx.clone());
    assert!(manager.begin().await.is_err());
    let Err(err) = manager.begin().await else {
        panic!("unexpected second transaction")
    };
    assert!(err.to_string().contains("already used"));
    assert!(insert(&*ctx, 1).await.is_err());
    ctx.finalize().await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn cancelling_an_insert_already_running_on_postgres_prevents_commit() {
    let f = Fixture::new().await;
    let observer = Database::connect(env::var("TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let tx = f.manager.begin().await.unwrap();
    let pid: i32 = f
        .ctx
        .query_one_raw(sql("SELECT pg_backend_pid() AS pid"))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "pid")
        .unwrap();

    // Observe the server before cancelling. Polling a future once alone
    // would not prove the INSERT had reached PostgreSQL.
    let wait_for_server = async {
        loop {
            let check = Statement::from_sql_and_values(
                DbBackend::Postgres,
                "SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND state = 'active' AND wait_event = 'PgSleep'",
                [pid.into()],
            );
            if observer.query_one_raw(check).await.unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        r = f.ctx.execute_raw(sql("INSERT INTO tx_probe SELECT 1 FROM pg_sleep(0.5)")) =>
            panic!("INSERT finished before cancellation: {r:?}"),
        seen = timeout(Duration::from_secs(2), wait_for_server) => seen.unwrap(),
    }
    assert!(tx.commit().await.is_err());
    assert_eq!(f.rows().await, Vec::<i32>::new());
}
