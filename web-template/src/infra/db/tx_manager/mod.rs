use async_trait::async_trait;
use sea_orm::{DatabaseConnection, DatabaseTransaction, TransactionTrait as _};
use std::sync::Arc;

use crate::application::{
    db::{
        errors::{BeginError, CommitError, RollbackError},
        tx_manager::{ActiveTxManager, TxManager},
    },
    user::interfaces::UserRepo,
};

pub type UserRepoFactory<Conn> = fn(&Conn) -> Box<dyn UserRepo + '_>;

pub struct SeaOrmTxManager {
    pool: Arc<DatabaseConnection>,
    user_repo_factory: UserRepoFactory<DatabaseTransaction>,
}

impl SeaOrmTxManager {
    pub const fn new(
        pool: Arc<DatabaseConnection>,
        user_repo_factory: UserRepoFactory<DatabaseTransaction>,
    ) -> Self {
        Self {
            pool,
            user_repo_factory,
        }
    }
}

pub struct SeaOrmActiveTxManager {
    transaction: DatabaseTransaction,
    user_repo_factory: UserRepoFactory<DatabaseTransaction>,
}

#[async_trait]
impl TxManager for SeaOrmTxManager {
    async fn begin(&self) -> Result<Box<dyn ActiveTxManager>, BeginError> {
        let transaction = self.pool.begin().await?;
        Ok(Box::new(SeaOrmActiveTxManager {
            transaction,
            user_repo_factory: self.user_repo_factory,
        }))
    }
}

#[async_trait]
impl ActiveTxManager for SeaOrmActiveTxManager {
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError> {
        let transaction = self.transaction.begin().await?;
        Ok(Box::new(Self {
            transaction,
            user_repo_factory: self.user_repo_factory,
        }))
    }

    async fn commit(self: Box<Self>) -> Result<(), CommitError> {
        self.transaction.commit().await?;
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> Result<(), RollbackError> {
        self.transaction.rollback().await?;
        Ok(())
    }

    fn user_repo(&self) -> Box<dyn UserRepo + '_> {
        (self.user_repo_factory)(&self.transaction)
    }
}
