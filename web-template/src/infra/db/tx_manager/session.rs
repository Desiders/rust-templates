//! No lock guard crosses an await. A lease moves the stack out for one
//! operation. Concurrent access fails immediately, including reentrant access.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sea_orm::{DatabaseTransaction, DbErr, TransactionTrait as _};

pub(super) fn closed() -> DbErr {
    DbErr::Custom("No active transaction in this request".into())
}

fn busy() -> DbErr {
    DbErr::Custom("Transaction has another operation in flight".into())
}

fn failed() -> DbErr {
    DbErr::Custom("SQL failed, this transaction level must roll back".into())
}

struct Frame {
    tx: DatabaseTransaction,
    failed: bool,
}

#[derive(Default)]
struct Stack(Vec<Frame>);

impl Drop for Stack {
    fn drop(&mut self) {
        // SeaORM savepoints share a connection. Roll back innermost first.
        while self.0.pop().is_some() {}
    }
}

enum State {
    Opening,
    Ready(Stack),
    Busy,
    Closed,
}

pub(super) enum Finish {
    Commit,
    Rollback,
}

#[derive(Clone, Copy)]
enum Access {
    Statement,
    Finish,
}

pub(super) struct Session(Mutex<State>);

impl Session {
    pub(super) fn opening() -> Arc<Self> {
        Arc::new(Self(Mutex::new(State::Opening)))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn activate(&self, tx: DatabaseTransaction) -> Result<(), DbErr> {
        let mut state = self.lock();
        if !matches!(*state, State::Opening) {
            return Err(closed());
        }
        *state = State::Ready(Stack(vec![Frame { tx, failed: false }]));
        Ok(())
    }

    fn acquire(self: &Arc<Self>, access: Access) -> Result<Lease, DbErr> {
        let mut state = self.lock();
        match &*state {
            State::Closed | State::Opening => return Err(closed()),
            State::Busy => {
                // A consumed handle cannot be retried. Revoke the running lease.
                if matches!(access, Access::Finish) {
                    *state = State::Closed;
                }
                return Err(busy());
            }
            State::Ready(stack)
                if matches!(access, Access::Statement)
                    && stack.0.last().is_some_and(|f| f.failed) =>
            {
                return Err(failed());
            }
            State::Ready(_) => {}
        }
        let State::Ready(stack) = std::mem::replace(&mut *state, State::Busy) else {
            unreachable!()
        };
        Ok(Lease {
            owner: self.clone(),
            stack,
            armed: true,
        })
    }

    pub(super) fn query(self: &Arc<Self>) -> Result<Lease, DbErr> {
        self.acquire(Access::Statement)
    }

    pub(super) async fn savepoint(self: &Arc<Self>, depth: usize) -> Result<(), DbErr> {
        let mut lease = self.acquire(Access::Statement)?;
        lease.check_depth(depth)?;
        let tx = lease.tx().begin().await?;
        lease.stack.0.push(Frame { tx, failed: false });
        lease.publish()
    }

    pub(super) async fn finish(
        self: &Arc<Self>,
        depth: usize,
        action: Finish,
    ) -> Result<(), DbErr> {
        let mut lease = self.acquire(Access::Finish)?;
        let frame = lease.pop(depth)?;

        // Close access before sending a root COMMIT. A concurrent finalizer
        // must never turn a confirmed commit into a spurious failure.
        let parent = if depth == 1 {
            lease.publish()?;
            None
        } else {
            Some(lease)
        };
        let commit = matches!(action, Finish::Commit);
        if commit && !frame.failed {
            frame.tx.commit().await?;
        } else {
            frame.tx.rollback().await?;
        }
        if let Some(lease) = parent {
            lease.publish()?;
        }
        if commit && frame.failed {
            return Err(failed());
        }
        Ok(())
    }

    pub(super) fn abandon(self: &Arc<Self>, depth: usize) {
        if let Ok(mut lease) = self.acquire(Access::Finish)
            && let Ok(frame) = lease.pop(depth)
        {
            // Enqueue the rollback before the parent becomes accessible.
            drop(frame);
            let _ = lease.publish();
        }
    }

    pub(super) async fn finalize(&self) -> Result<(), DbErr> {
        let state = std::mem::replace(&mut *self.lock(), State::Closed);
        match state {
            State::Ready(mut stack) => {
                while let Some(frame) = stack.0.pop() {
                    frame.tx.rollback().await?;
                }
                Ok(())
            }
            State::Closed => Ok(()),
            State::Opening | State::Busy => Err(busy()),
        }
    }
}

/// Dropping a future in the middle of any driver operation leaves its
/// outcome uncertain. Discard the whole stack instead of enabling COMMIT.
pub(super) struct Lease {
    owner: Arc<Session>,
    stack: Stack,
    armed: bool,
}

impl Lease {
    fn check_depth(&self, depth: usize) -> Result<(), DbErr> {
        if depth != self.stack.0.len() {
            return Err(DbErr::Custom("Out-of-order savepoint".into()));
        }
        Ok(())
    }

    fn pop(&mut self, depth: usize) -> Result<Frame, DbErr> {
        self.check_depth(depth)?;
        self.stack.0.pop().ok_or_else(closed)
    }

    pub(super) fn tx(&self) -> &DatabaseTransaction {
        &self.stack.0.last().expect("ready stack has a root").tx
    }

    pub(super) fn complete<T>(mut self, result: Result<T, DbErr>) -> Result<T, DbErr> {
        if result.is_err() {
            self.stack
                .0
                .last_mut()
                .expect("ready stack has a root")
                .failed = true;
        }
        let published = self.publish();
        let value = result?;
        published?;
        Ok(value)
    }

    fn publish(mut self) -> Result<(), DbErr> {
        let mut state = self.owner.lock();
        if !matches!(*state, State::Busy) {
            return Err(closed());
        }
        *state = if self.stack.0.is_empty() {
            State::Closed
        } else {
            State::Ready(std::mem::take(&mut self.stack))
        };
        self.armed = false;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.armed {
            *self.owner.lock() = State::Closed;
        }
    }
}
