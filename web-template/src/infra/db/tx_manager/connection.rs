//! Repositories see an ordinary `SeaORM` connection. The adapter exposes no raw
//! transaction or stream that could outlive a statement's exclusive lease.
use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DbBackend, DbErr, ExecResult, QueryResult, Statement};

use super::TransactionContext;

#[async_trait]
impl ConnectionTrait for TransactionContext {
    fn get_database_backend(&self) -> DbBackend {
        DbBackend::Postgres
    }

    async fn execute_raw(&self, stmt: Statement) -> Result<ExecResult, DbErr> {
        let lease = self.query()?;
        let result = lease.tx().execute_raw(stmt).await;
        lease.complete(result)
    }

    async fn execute_unprepared(&self, _: &str) -> Result<ExecResult, DbErr> {
        self.query()?.complete(Err(DbErr::Custom(
            "Unprepared SQL is disabled for transactional repositories".into(),
        )))
    }

    async fn query_one_raw(&self, stmt: Statement) -> Result<Option<QueryResult>, DbErr> {
        let lease = self.query()?;
        let result = lease.tx().query_one_raw(stmt).await;
        lease.complete(result)
    }

    async fn query_all_raw(&self, stmt: Statement) -> Result<Vec<QueryResult>, DbErr> {
        let lease = self.query()?;
        let result = lease.tx().query_all_raw(stmt).await;
        lease.complete(result)
    }
}
