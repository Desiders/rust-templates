use async_trait::async_trait;
use sea_orm::{ConnectionTrait, EntityTrait as _};
use std::ops::Deref;

use crate::{
    application::user::interfaces::UserReader,
    domain::{
        common::errors::ErrKind,
        user::{entities::User, errors::UserByTgIdNotFound},
    },
    infra::db::models::users,
};

pub struct SeaOrmUserReader<Conn> {
    conn: Conn,
}

impl<Conn> SeaOrmUserReader<Conn> {
    pub const fn new(conn: Conn) -> Self {
        Self { conn }
    }
}

#[async_trait]
impl<Conn> UserReader for SeaOrmUserReader<Conn>
where
    Conn: Deref + Send + Sync,
    Conn::Target: ConnectionTrait + Sized,
{
    async fn get_by_tg_id(&self, tg_id: i64) -> Result<User, ErrKind<UserByTgIdNotFound>> {
        use users::Entity;

        match Entity::find_by_id(tg_id).one(&*self.conn).await {
            Ok(Some(user)) => Ok(user.into()),
            Ok(None) => Err(ErrKind::Expected(UserByTgIdNotFound { tg_id })),
            Err(err) => Err(ErrKind::Unexpected(err.into())),
        }
    }
}
