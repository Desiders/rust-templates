use sea_orm::DatabaseTransaction;

use crate::{application::user::interfaces::UserRepo, infra::db::repos::user::SeaOrmUserRepo};

pub trait UserRepoFactory: Send + Sync {
    fn create<'a>(&self, tx: &'a DatabaseTransaction) -> Box<dyn UserRepo + 'a>;
}

#[derive(Clone)]
pub struct DefaultUserRepoFactory;

impl UserRepoFactory for DefaultUserRepoFactory {
    fn create<'a>(&self, tx: &'a DatabaseTransaction) -> Box<dyn UserRepo + 'a> {
        Box::new(SeaOrmUserRepo::new(tx))
    }
}
