//! Interactors define transaction boundaries. Injected repositories use the
//! current transaction in the request, while readers query the pool directly.

use async_trait::async_trait;

use super::errors::{BeginError, CommitError, RollbackError};

/// Starts the outer transaction for this request.
#[async_trait]
pub trait TxManager: Send + Sync {
    async fn begin(&self) -> Result<Box<dyn ActiveTxManager>, BeginError>;
}

/// Owns the right to commit or roll back the current transaction or savepoint.
#[async_trait]
pub trait ActiveTxManager: Send {
    /// Starts a nested transaction at a savepoint and exclusively borrows the parent.
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError>;

    async fn commit(self: Box<Self>) -> Result<(), CommitError>;
    async fn rollback(self: Box<Self>) -> Result<(), RollbackError>;
}
