use std::mem;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, ExecResult,
    QueryResult, Statement, TransactionTrait as _,
};
use tokio::sync::Mutex;

use crate::application::db::{
    errors::{BeginError, CommitError, RollbackError},
    tx_manager::{ActiveTxManager, TxManager},
};

pub struct TransactionContext {
    pool: Arc<DatabaseConnection>,
    // Froodi must be able to release every native handle, even if a manager survives.
    transactions: Mutex<Vec<Transaction>>,
    closed: AtomicBool,
    finishing_root: AtomicBool,
}

struct Transaction {
    tx: DatabaseTransaction,
    dropped: Arc<AtomicBool>,
    failed: bool,
}

impl TransactionContext {
    #[must_use]
    pub const fn new(pool: Arc<DatabaseConnection>) -> Self {
        Self {
            pool,
            transactions: Mutex::const_new(Vec::new()),
            closed: AtomicBool::new(false),
            finishing_root: AtomicBool::new(false),
        }
    }

    fn discard_dropped(&self, transactions: &mut Vec<Transaction>) {
        while transactions.last().is_some_and(|tx| {
            self.closed.load(Ordering::Acquire) || tx.dropped.load(Ordering::Acquire)
        }) {
            transactions.pop();
        }
    }

    fn cleanup(&self) {
        if let Ok(mut transactions) = self.transactions.try_lock() {
            self.discard_dropped(&mut transactions);
        }
    }

    async fn with_session<T>(
        &self,
        operation: impl AsyncFnOnce(&mut Vec<Transaction>) -> Result<T, DbErr>,
    ) -> Result<T, DbErr> {
        let mut guard = self
            .transactions
            .try_lock()
            .map_err(|_| DbErr::Custom("Transaction has another operation in flight".into()))?;
        if self.closed.load(Ordering::Acquire) {
            guard.clear();
            return Err(DbErr::Custom("Request already closed".into()));
        }
        self.discard_dropped(&mut guard);
        // Cancellation drops the native handles before unlocking the context.
        let mut transactions = mem::take(&mut *guard);
        let result = operation(&mut transactions).await;
        let dropped = transactions.last().map(|t| t.dropped.clone());
        *guard = transactions;
        // Drop and finalization cannot wait for this lock. Check again after release.
        drop(guard);
        if let Some(dropped) = dropped
            && (self.closed.load(Ordering::Acquire) || dropped.load(Ordering::Acquire))
        {
            self.cleanup();
            return Err(DbErr::Custom("Transaction was closed".into()));
        }
        result
    }

    async fn with_transaction<T>(
        &self,
        query: impl AsyncFnOnce(&DatabaseTransaction) -> Result<T, DbErr>,
    ) -> Result<T, DbErr> {
        self.with_session(async |transactions| {
            let current = transactions
                .last_mut()
                .ok_or_else(|| DbErr::Custom("No active transaction".into()))?;
            if current.failed {
                return Err(DbErr::Custom("Transaction must roll back".into()));
            }
            let result = query(&current.tx).await;
            current.failed = result.is_err();
            result
        })
        .await
    }

    async fn begin(
        self: &Arc<Self>,
        parent: Option<&SeaOrmActiveTxManager>,
    ) -> Result<Box<dyn ActiveTxManager>, BeginError> {
        self.with_session(async |transactions| {
            let tx = match (parent, transactions.last()) {
                (None, None) => {
                    self.finishing_root.store(false, Ordering::Release);
                    self.pool.begin().await?
                }
                (None, Some(_)) => return Err(DbErr::Custom("Transaction already active".into())),
                (Some(parent), Some(current)) if parent.owns(current) => {
                    if current.failed {
                        return Err(DbErr::Custom("Transaction must roll back".into()));
                    }
                    current
                        .tx
                        .begin()
                        .await
                        .inspect_err(|_| transactions.clear())?
                }
                _ => return Err(DbErr::Custom("Transaction is no longer active".into())),
            };
            let dropped = Arc::new(AtomicBool::new(false));
            transactions.push(Transaction {
                tx,
                dropped: dropped.clone(),
                failed: false,
            });
            Ok(Box::new(SeaOrmActiveTxManager {
                context: self.clone(),
                dropped,
            }) as Box<dyn ActiveTxManager>)
        })
        .await
        .map_err(Into::into)
    }

    pub async fn finalize(&self) -> Result<(), DbErr> {
        self.closed.store(true, Ordering::Release);
        let Ok(mut guard) = self.transactions.try_lock() else {
            // The outer commit or rollback already owns the connection.
            if self.finishing_root.load(Ordering::Acquire) {
                return Ok(());
            }
            return Err(DbErr::Custom("Transaction still in use".into()));
        };
        let mut transactions = mem::take(&mut *guard);
        while let Some(current) = transactions.pop() {
            current.tx.rollback().await?;
        }
        Ok(())
    }
}

#[async_trait]
impl ConnectionTrait for TransactionContext {
    fn get_database_backend(&self) -> DbBackend {
        self.pool.get_database_backend()
    }

    async fn execute_raw(&self, stmt: Statement) -> Result<ExecResult, DbErr> {
        self.with_transaction(async |tx| tx.execute_raw(stmt).await)
            .await
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        self.with_transaction(async |tx| tx.execute_unprepared(sql).await)
            .await
    }

    async fn query_one_raw(&self, stmt: Statement) -> Result<Option<QueryResult>, DbErr> {
        self.with_transaction(async |tx| tx.query_one_raw(stmt).await)
            .await
    }

    async fn query_all_raw(&self, stmt: Statement) -> Result<Vec<QueryResult>, DbErr> {
        self.with_transaction(async |tx| tx.query_all_raw(stmt).await)
            .await
    }
}

pub struct SeaOrmTxManager {
    context: Arc<TransactionContext>,
}

impl SeaOrmTxManager {
    #[must_use]
    pub const fn new(context: Arc<TransactionContext>) -> Self {
        Self { context }
    }
}

pub struct SeaOrmActiveTxManager {
    context: Arc<TransactionContext>,
    dropped: Arc<AtomicBool>,
}

#[async_trait]
impl TxManager for SeaOrmTxManager {
    async fn begin(&self) -> Result<Box<dyn ActiveTxManager>, BeginError> {
        self.context.begin(None).await
    }
}

impl SeaOrmActiveTxManager {
    fn owns(&self, tx: &Transaction) -> bool {
        Arc::ptr_eq(&self.dropped, &tx.dropped)
    }

    async fn finish(&self, commit: bool) -> Result<(), DbErr> {
        self.context
            .with_session(async |transactions| {
                let current = transactions
                    .pop_if(|t| self.owns(t))
                    .ok_or_else(|| DbErr::Custom("Transaction is no longer active".into()))?;
                let failed = current.failed;
                let finish = async move {
                    if commit && !failed {
                        current.tx.commit().await
                    } else {
                        current.tx.rollback().await
                    }
                };
                if transactions.is_empty() {
                    self.context.finishing_root.store(true, Ordering::Release);
                    finish.await?;
                } else {
                    // SQLx can enqueue a second rollback if cancellation interrupts
                    // a savepoint release. Let SeaORM finish before dropping the parents.
                    let parents = mem::take(transactions);
                    *transactions = tokio::spawn(async move {
                        finish.await?;
                        Ok::<_, DbErr>(parents)
                    })
                    .await
                    .map_err(|err| DbErr::Custom(err.to_string()))??;
                }
                if commit && failed {
                    return Err(DbErr::Custom(
                        "Transaction rolled back after a failed query".into(),
                    ));
                }
                Ok(())
            })
            .await
    }
}

#[async_trait]
impl ActiveTxManager for SeaOrmActiveTxManager {
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError> {
        self.context.begin(Some(self)).await
    }

    async fn commit(self: Box<Self>) -> Result<(), CommitError> {
        self.finish(true).await?;
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> Result<(), RollbackError> {
        self.finish(false).await?;
        Ok(())
    }
}

impl Drop for SeaOrmActiveTxManager {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
        self.context.cleanup();
    }
}
