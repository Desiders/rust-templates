use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, ExecResult,
    QueryResult, Statement, TransactionTrait as _,
};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::application::db::{
    errors::{BeginError, CommitError, RollbackError},
    tx_manager::{ActiveTxManager, TxManager},
};

pub struct TransactionContext {
    pool: Arc<DatabaseConnection>,
    operation: Semaphore,
    transaction: Mutex<Option<Transaction>>,
}

#[derive(Default)]
struct Transaction {
    connection: Option<DatabaseTransaction>,
    rollback_to: Option<usize>,
    failed: bool,
}

impl Transaction {
    fn take(&mut self) -> Result<DatabaseTransaction, DbErr> {
        self.connection
            .take()
            .ok_or_else(|| DbErr::Custom("Transaction is in use or was cancelled".into()))
    }
}

impl TransactionContext {
    #[must_use]
    pub const fn new(pool: Arc<DatabaseConnection>) -> Self {
        Self {
            pool,
            operation: Semaphore::const_new(1),
            transaction: Mutex::new(None),
        }
    }

    fn transaction(&self) -> MutexGuard<'_, Option<Transaction>> {
        self.transaction
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn acquire(&self) -> Result<SemaphorePermit<'_>, DbErr> {
        self.operation
            .try_acquire()
            .map_err(|_| DbErr::Custom("Transaction closed or another operation in flight".into()))
    }

    async fn with_transaction<T>(
        &self,
        query: impl AsyncFnOnce(&DatabaseTransaction) -> Result<T, DbErr>,
    ) -> Result<T, DbErr> {
        let _operation = self.acquire()?;
        // Cancellation drops the connection instead of allowing a later commit.
        let (tx, rollback_to) = {
            let mut slot = self.transaction();
            let current = slot
                .as_mut()
                .ok_or_else(|| DbErr::Custom("No active transaction".into()))?;
            if current.failed && current.rollback_to.is_none() {
                return Err(DbErr::Custom("Transaction must roll back".into()));
            }
            (current.take()?, current.rollback_to.take())
        };
        if let Some(depth) = rollback_to {
            SeaOrmActiveTxManager::rollback_to(&tx, depth).await?;
        }
        let result = query(&tx).await;
        self.restore(tx, result.is_err())?;
        result
    }

    fn restore(&self, tx: DatabaseTransaction, failed: bool) -> Result<(), DbErr> {
        let mut slot = self.transaction();
        let current = slot
            .as_mut()
            .ok_or_else(|| DbErr::Custom("Transaction was closed".into()))?;
        current.connection = Some(tx);
        current.failed = failed;
        Ok(())
    }

    pub async fn finalize(&self) -> Result<(), DbErr> {
        self.operation.close();
        let current = self.transaction().take();
        if let Some(mut current) = current {
            current.take()?.rollback().await?;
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
    depth: usize,
    finished: bool,
}

#[async_trait]
impl TxManager for SeaOrmTxManager {
    async fn begin(&self) -> Result<Box<dyn ActiveTxManager>, BeginError> {
        let _operation = self.context.acquire()?;
        {
            let mut slot = self.context.transaction();
            if slot.is_some() {
                return Err(BeginError::new("Transaction already active".into()));
            }
            if self.context.operation.is_closed() {
                return Err(BeginError::new("Request already closed".into()));
            }
            *slot = Some(Transaction::default());
        }
        let active = SeaOrmActiveTxManager {
            context: self.context.clone(),
            depth: 0,
            finished: false,
        };
        let tx = self.context.pool.begin().await?;
        self.context.restore(tx, false)?;
        Ok(Box::new(active))
    }
}

impl SeaOrmActiveTxManager {
    // PostgreSQL keeps the savepoints on the single connection owned by this request.
    async fn rollback_to(tx: &DatabaseTransaction, depth: usize) -> Result<(), DbErr> {
        tx.execute_unprepared(&format!(
            "ROLLBACK TO SAVEPOINT nested_{depth}; RELEASE SAVEPOINT nested_{depth}"
        ))
        .await?;
        Ok(())
    }

    async fn finish_root(&mut self, commit: bool) -> Result<(), DbErr> {
        let _operation = self.context.acquire()?;
        self.finished = true;
        let mut current = self
            .context
            .transaction()
            .take()
            .ok_or_else(|| DbErr::Custom("No active transaction".into()))?;
        let tx = current.take()?;
        if !commit {
            return tx.rollback().await;
        }
        if let Some(depth) = current.rollback_to {
            Self::rollback_to(&tx, depth).await?;
        } else if current.failed {
            tx.rollback().await?;
            return Err(DbErr::Custom(
                "Transaction rolled back after a failed query".into(),
            ));
        }
        tx.commit().await
    }
}

#[async_trait]
impl ActiveTxManager for SeaOrmActiveTxManager {
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError> {
        let depth = self.depth + 1;
        self.context
            .execute_unprepared(&format!("SAVEPOINT nested_{depth}"))
            .await?;
        Ok(Box::new(Self {
            context: self.context.clone(),
            depth,
            finished: false,
        }))
    }

    async fn commit(mut self: Box<Self>) -> Result<(), CommitError> {
        if self.depth == 0 {
            self.finish_root(true).await?;
        } else {
            self.context
                .execute_unprepared(&format!("RELEASE SAVEPOINT nested_{}", self.depth))
                .await?;
            self.finished = true;
        }
        Ok(())
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), RollbackError> {
        if self.depth == 0 {
            self.finish_root(false).await?;
        } else {
            let _operation = self.context.acquire()?;
            let tx = {
                let mut slot = self.context.transaction();
                let current = slot
                    .as_mut()
                    .ok_or_else(|| RollbackError::new("No active transaction".into()))?;
                current.rollback_to = None;
                current.take()?
            };
            Self::rollback_to(&tx, self.depth).await?;
            self.context.restore(tx, false)?;
            self.finished = true;
        }
        Ok(())
    }
}

impl Drop for SeaOrmActiveTxManager {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut slot = self.context.transaction();
        if self.depth == 0 {
            *slot = None;
        } else if let Some(tx) = slot.as_mut() {
            // Drop cannot await. Resolve the savepoint before the next statement or commit.
            tx.rollback_to = Some(self.depth);
        }
    }
}
