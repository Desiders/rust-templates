use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, ExecResult,
    QueryResult, Statement, TransactionTrait as _,
};

use crate::application::db::{
    errors::{BeginError, CommitError, RollbackError},
    tx_manager::{ActiveTxManager, TxManager},
};

enum State {
    Fresh,
    Active(Vec<DatabaseTransaction>),
    Failed(Vec<DatabaseTransaction>),
    Busy,
    Closed,
}

pub struct TransactionContext {
    pool: Arc<DatabaseConnection>,
    state: Mutex<State>,
}

impl TransactionContext {
    #[must_use]
    pub const fn new(pool: Arc<DatabaseConnection>) -> Self {
        Self {
            pool,
            state: Mutex::new(State::Fresh),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // The future owns the transactions during I/O. Cancelling it drops them.
    fn take(&self) -> Result<Vec<DatabaseTransaction>, DbErr> {
        let mut state = self.state();
        match &mut *state {
            State::Active(stack) => {
                let stack = std::mem::take(stack);
                *state = State::Busy;
                Ok(stack)
            }
            State::Failed(_) => Err(DbErr::Custom("Transaction must roll back".into())),
            State::Busy => Err(DbErr::Custom(
                "Transaction has another operation in flight".into(),
            )),
            _ => Err(DbErr::Custom("No active transaction".into())),
        }
    }

    fn restore(&self, next: State) -> Result<(), DbErr> {
        let mut state = self.state();
        if !matches!(*state, State::Busy) {
            return Err(DbErr::Custom("Transaction was closed".into()));
        }
        *state = next;
        Ok(())
    }

    async fn with_transaction<T>(
        &self,
        query: impl AsyncFnOnce(&DatabaseTransaction) -> Result<T, DbErr>,
    ) -> Result<T, DbErr> {
        let stack = self.take()?;
        let tx = stack.last().expect("active transaction");
        let result = query(tx).await;
        self.restore(if result.is_ok() {
            State::Active(stack)
        } else {
            State::Failed(stack)
        })?;
        result
    }

    pub async fn finalize(&self) -> Result<(), DbErr> {
        let previous = std::mem::replace(&mut *self.state(), State::Closed);
        match previous {
            State::Active(mut stack) | State::Failed(mut stack) => {
                while let Some(tx) = stack.pop() {
                    tx.rollback().await?;
                }
                Ok(())
            }
            State::Busy => Err(DbErr::Custom("Transaction still in use".into())),
            _ => Ok(()),
        }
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
        {
            let mut state = self.context.state();
            if !matches!(*state, State::Fresh) {
                return Err(BeginError::new(
                    "This request already used its transaction".into(),
                ));
            }
            *state = State::Busy;
        }
        let active = SeaOrmActiveTxManager {
            context: self.context.clone(),
            depth: 1,
            finished: false,
        };
        let tx = self.context.pool.begin().await?;
        self.context.restore(State::Active(vec![tx]))?;
        Ok(Box::new(active))
    }
}

impl SeaOrmActiveTxManager {
    async fn finish(&mut self, commit: bool) -> Result<(), DbErr> {
        let (mut stack, failed) = {
            let mut state = self.context.state();
            let previous = std::mem::replace(&mut *state, State::Closed);
            let failed = matches!(previous, State::Failed(_));
            let (State::Active(stack) | State::Failed(stack)) = previous else {
                return Err(DbErr::Custom("No available transaction".into()));
            };
            if stack.len() != self.depth {
                return Err(DbErr::Custom("Unfinished savepoint".into()));
            }
            if self.depth > 1 {
                *state = State::Busy;
            }
            (stack, failed)
        };
        let tx = stack.pop().expect("active transaction");
        if commit && !failed {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        if !stack.is_empty() {
            self.context.restore(State::Active(stack))?;
        }
        self.finished = true;
        if commit && failed {
            return Err(DbErr::Custom(
                "Transaction rolled back after a failed query".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl ActiveTxManager for SeaOrmActiveTxManager {
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError> {
        let mut stack = self.context.take()?;
        let tx = stack.last().expect("active transaction").begin().await?;
        stack.push(tx);
        self.context.restore(State::Active(stack))?;
        Ok(Box::new(Self {
            context: self.context.clone(),
            depth: self.depth + 1,
            finished: false,
        }))
    }

    async fn commit(mut self: Box<Self>) -> Result<(), CommitError> {
        self.finish(true).await?;
        Ok(())
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), RollbackError> {
        self.finish(false).await?;
        Ok(())
    }
}

impl Drop for SeaOrmActiveTxManager {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut state = self.context.state();
        let previous = std::mem::replace(&mut *state, State::Closed);
        if let State::Active(mut stack) | State::Failed(mut stack) = previous {
            drop(stack.pop());
            if self.depth > 1 && stack.len() == self.depth - 1 {
                *state = State::Active(stack);
            }
        }
    }
}
