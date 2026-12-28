//! One explicit unit of work per request. Only the handle and an admitted
//! operation keep the underlying transaction alive. Froodi caches a weak link.
mod connection;
mod session;

use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use sea_orm::{DatabaseConnection, DbErr, TransactionTrait as _};

use crate::application::db::{
    errors::{BeginError, CommitError, RollbackError},
    tx_manager::{ActiveTxManager, TxManager},
};
use session::{Finish, Lease, Session};

/// Shared by the request's repositories. This has no pool and cannot issue BEGIN.
#[derive(Default)]
pub struct TransactionContext {
    session: OnceLock<Weak<Session>>,
}

impl TransactionContext {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            session: OnceLock::new(),
        }
    }

    /// Revoke access even if the scope closes during BEGIN or a query.
    /// An in-flight query discards its transaction on return. A root finish
    /// already sent to the driver owns its outcome. This call cannot confirm
    /// that outcome or wait for a rollback already queued by Drop.
    ///
    /// # Errors
    /// Returns an error on a racing open/query or a failed explicit rollback.
    pub async fn finalize(&self) -> Result<(), DbErr> {
        if let Some(owner) = self.session.get_or_init(Weak::new).upgrade() {
            owner.finalize().await?;
        }
        Ok(())
    }

    fn query(&self) -> Result<Lease, DbErr> {
        let session = self
            .session
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(session::closed)?;
        session.query()
    }
}

pub struct SeaOrmTxManager {
    pool: Arc<DatabaseConnection>,
    context: Arc<TransactionContext>,
}

impl SeaOrmTxManager {
    #[must_use]
    pub const fn new(pool: Arc<DatabaseConnection>, context: Arc<TransactionContext>) -> Self {
        Self { pool, context }
    }
}

#[async_trait]
impl TxManager for SeaOrmTxManager {
    async fn begin(&self) -> Result<Box<dyn ActiveTxManager>, BeginError> {
        let owner = Session::opening();
        // Reserve before awaiting pool acquisition. Never rebind a stale context.
        self.context
            .session
            .set(Arc::downgrade(&owner))
            .map_err(|_| BeginError::new("This request already used its transaction".into()))?;
        let tx = self.pool.begin().await?;
        owner.activate(tx)?;
        Ok(Box::new(SeaOrmActiveTxManager {
            owner: Some(owner),
            depth: 1,
        }))
    }
}

/// Nested handles borrow their parent via the public trait. The depth also
/// detects an out-of-order finish if a nested handle has been forgotten.
pub struct SeaOrmActiveTxManager {
    owner: Option<Arc<Session>>,
    depth: usize,
}

#[async_trait]
impl ActiveTxManager for SeaOrmActiveTxManager {
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError> {
        let owner = self.owner.as_ref().ok_or_else(session::closed)?;
        owner.savepoint(self.depth).await?;
        Ok(Box::new(Self {
            owner: Some(owner.clone()),
            depth: self.depth + 1,
        }))
    }

    async fn commit(mut self: Box<Self>) -> Result<(), CommitError> {
        let owner = self.owner.take().ok_or_else(session::closed)?;
        owner.finish(self.depth, Finish::Commit).await?;
        Ok(())
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), RollbackError> {
        let owner = self.owner.take().ok_or_else(session::closed)?;
        owner.finish(self.depth, Finish::Rollback).await?;
        Ok(())
    }
}

impl Drop for SeaOrmActiveTxManager {
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            owner.abandon(self.depth);
        }
    }
}
