use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::{ActiveValue::Set, EntityTrait as _, SqlErr};
use uuid::Uuid;

use crate::{
    application::user::interfaces::UserRepo,
    domain::{
        common::errors::ErrKind,
        user::{
            entities::User,
            errors::{UserAlreadyExists, UserByIdNotFound},
        },
    },
    infra::db::{models::users, tx_manager::TransactionContext},
};

pub struct SeaOrmUserRepo {
    conn: Arc<TransactionContext>,
}

impl SeaOrmUserRepo {
    #[must_use]
    pub const fn new(conn: Arc<TransactionContext>) -> Self {
        Self { conn }
    }
}

#[async_trait]
impl UserRepo for SeaOrmUserRepo {
    async fn add(
        &self,
        User {
            id,
            username,
            created_at,
            updated_at,
        }: User,
    ) -> Result<User, ErrKind<UserAlreadyExists>> {
        use users::{ActiveModel, Entity};

        let model = ActiveModel {
            id: Set(id),
            username: Set(username.clone()),
            created_at: Set(created_at),
            updated_at: Set(updated_at),
        };

        self.conn
            .run(async |conn| Entity::insert(model).exec_with_returning(conn).await)
            .await
            .map(Into::into)
            .map_err(|err| match err.sql_err() {
                Some(SqlErr::UniqueConstraintViolation(_)) => {
                    ErrKind::Expected(UserAlreadyExists { id, username })
                }
                _ => ErrKind::Unexpected(err.into()),
            })
    }

    async fn delete_by_id(&self, id: Uuid) -> Result<(), ErrKind<UserByIdNotFound>> {
        use users::Entity;

        match self
            .conn
            .run(async |conn| Entity::delete_by_id(id).exec(conn).await)
            .await
        {
            Ok(result) if result.rows_affected == 0 => {
                Err(ErrKind::Expected(UserByIdNotFound { id }))
            }
            Ok(_) => Ok(()),
            Err(err) => Err(ErrKind::Unexpected(err.into())),
        }
    }
}
