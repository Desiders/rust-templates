use std::sync::Arc;
use tracing::{info, instrument};

use crate::{
    application::{common::Interactor, db::tx_manager::TxManager, user::interfaces::UserReader},
    domain::{
        common::errors::ErrKind,
        user::{
            entities::User,
            errors::{UserAlreadyExists, UserByTgIdNotFound},
        },
    },
};

pub struct SaveUser {
    tx_manager: Arc<Box<dyn TxManager>>,
}

pub struct GetCurrentUser {
    user_reader: Arc<Box<dyn UserReader>>,
}

impl SaveUser {
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>) -> Self {
        Self { tx_manager }
    }
}

impl GetCurrentUser {
    pub const fn new(user_reader: Arc<Box<dyn UserReader>>) -> Self {
        Self { user_reader }
    }
}

impl Interactor<User> for &SaveUser {
    type Output = User;
    type Err = ErrKind<UserAlreadyExists>;

    #[instrument(skip_all)]
    async fn execute(self, user: User) -> Result<Self::Output, Self::Err> {
        let tx_manager = self.tx_manager.begin().await?;
        let user = User::new(user.tg_id, user.username);

        let user = match {
            let repo = tx_manager.user_repo();
            repo.upsert(user).await
        } {
            Ok(user) => user,
            Err(err) => {
                tx_manager.rollback().await?;
                return Err(err);
            }
        };

        tx_manager.commit().await?;
        info!(tg_id = user.tg_id, "User upserted");

        Ok(user)
    }
}

impl Interactor<i64> for &GetCurrentUser {
    type Output = User;
    type Err = ErrKind<UserByTgIdNotFound>;

    #[instrument(skip_all)]
    async fn execute(self, tg_id: i64) -> Result<Self::Output, Self::Err> {
        let user = self.user_reader.get_by_tg_id(tg_id).await?;
        info!(tg_id = user.tg_id, "Current user received");

        Ok(user)
    }
}
