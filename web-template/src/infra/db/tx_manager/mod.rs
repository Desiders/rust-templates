pub mod factories;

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
use factories::UserRepoFactory;

pub struct SeaOrmTxManager {
    pool: Arc<DatabaseConnection>,
    user_repo_factory: Arc<Box<dyn UserRepoFactory>>,
}

impl SeaOrmTxManager {
    pub const fn new(
        pool: Arc<DatabaseConnection>,
        user_repo_factory: Arc<Box<dyn UserRepoFactory>>,
    ) -> Self {
        Self {
            pool,
            user_repo_factory,
        }
    }
}

pub struct SeaOrmActiveTxManager {
    transaction: DatabaseTransaction,
    user_repo_factory: Arc<Box<dyn UserRepoFactory>>,
}

#[async_trait]
impl TxManager for SeaOrmTxManager {
    async fn begin(&self) -> Result<Box<dyn ActiveTxManager>, BeginError> {
        let transaction = self.pool.begin().await?;
        Ok(Box::new(SeaOrmActiveTxManager {
            transaction,
            user_repo_factory: self.user_repo_factory.clone(),
        }))
    }
}

#[async_trait]
impl ActiveTxManager for SeaOrmActiveTxManager {
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError> {
        let transaction = self.transaction.begin().await?;
        Ok(Box::new(Self {
            transaction,
            user_repo_factory: self.user_repo_factory.clone(),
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
        self.user_repo_factory.create(&self.transaction)
    }
}
