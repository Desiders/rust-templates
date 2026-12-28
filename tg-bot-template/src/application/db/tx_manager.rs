//! Transaction manager abstraction used by application interactors.
//!
//! `TxManager` starts transactions. Query interactors receive readers directly.
//!
//! `ActiveTxManager` owns one active transaction. Repositories are created from
//! this active object, so their lifetime is tied to the transaction owner instead
//! of to the injected manager. This keeps transaction use explicit without
//! requiring a mutable "dummy transaction" or shared mutable state in DI.

use async_trait::async_trait;

use super::errors::{BeginError, CommitError, RollbackError};
use crate::application::user::interfaces::UserRepo;

/// Starts transactions for write operations.
#[async_trait]
pub trait TxManager: Send + Sync {
    async fn begin(&self) -> Result<Box<dyn ActiveTxManager>, BeginError>;
}

/// Owns an active transaction and creates repositories scoped to it.
#[async_trait]
pub trait ActiveTxManager: Send {
    /// Starts a nested transaction at a savepoint and exclusively borrows the parent.
    async fn begin_nested(&mut self) -> Result<Box<dyn ActiveTxManager + '_>, BeginError>;

    async fn commit(self: Box<Self>) -> Result<(), CommitError>;
    async fn rollback(self: Box<Self>) -> Result<(), RollbackError>;

    fn user_repo(&self) -> Box<dyn UserRepo + '_>;
}
