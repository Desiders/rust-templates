use tracing::{error, info, instrument};

use std::convert::Infallible;
use std::sync::Arc;

use crate::{
    application::{
        common::{entities::Pagination, interactor::Interactor},
        db::tx_manager::TxManager,
        user::{
            dtos::CreateUser,
            interfaces::{UserReader, UserRepo},
        },
    },
    domain::{
        common::errors::ErrKind,
        user::{
            entities::User,
            errors::{CreateUserError, UserByIdNotFound, UserByUsernameNotFound},
        },
    },
};
use uuid::Uuid;

pub struct AddUser {
    tx_manager: Arc<Box<dyn TxManager>>,
    users: Arc<Box<dyn UserRepo>>,
}

pub struct GetUserById {
    reader: Arc<Box<dyn UserReader>>,
}

pub struct GetUserByUsername {
    reader: Arc<Box<dyn UserReader>>,
}

pub struct GetUsers {
    reader: Arc<Box<dyn UserReader>>,
}

pub struct DeleteUserById {
    tx_manager: Arc<Box<dyn TxManager>>,
    users: Arc<Box<dyn UserRepo>>,
}

impl AddUser {
    #[must_use]
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>, users: Arc<Box<dyn UserRepo>>) -> Self {
        Self { tx_manager, users }
    }
}

impl GetUserById {
    #[must_use]
    pub const fn new(reader: Arc<Box<dyn UserReader>>) -> Self {
        Self { reader }
    }
}

impl GetUserByUsername {
    #[must_use]
    pub const fn new(reader: Arc<Box<dyn UserReader>>) -> Self {
        Self { reader }
    }
}

impl GetUsers {
    #[must_use]
    pub const fn new(reader: Arc<Box<dyn UserReader>>) -> Self {
        Self { reader }
    }
}

impl DeleteUserById {
    #[must_use]
    pub const fn new(tx_manager: Arc<Box<dyn TxManager>>, users: Arc<Box<dyn UserRepo>>) -> Self {
        Self { tx_manager, users }
    }
}

pub struct GetUsersInput {
    pub pagination: Pagination,
}

impl Interactor<CreateUser> for AddUser {
    type Output = User;
    type Err = ErrKind<CreateUserError>;

    #[instrument(skip_all)]
    async fn execute(self, input: CreateUser) -> Result<Self::Output, Self::Err> {
        if let Some(username) = &input.username {
            User::validate_username(username).map_err(|err| ErrKind::Expected(err.into()))?;
        }
        let user = User::new(input.id, input.username);
        let tx = self.tx_manager.begin().await?;

        let user = match self.users.add(user).await {
            Ok(user) => user,
            Err(err) => {
                if let Err(rollback) = tx.rollback().await {
                    error!(%rollback, "Failed to roll back user creation");
                }
                return Err(err.map_expected(Into::into));
            }
        };

        tx.commit().await?;
        info!(%user.id, "User saved");

        Ok(user)
    }
}

impl Interactor<Uuid> for GetUserById {
    type Output = User;
    type Err = ErrKind<UserByIdNotFound>;

    #[instrument(skip_all)]
    async fn execute(self, id: Uuid) -> Result<Self::Output, Self::Err> {
        let user = self.reader.get_by_id(id).await?;
        info!(%user.id, "User received");

        Ok(user)
    }
}

impl Interactor<String> for GetUserByUsername {
    type Output = User;
    type Err = ErrKind<UserByUsernameNotFound>;

    #[instrument(skip_all)]
    async fn execute(self, username: String) -> Result<Self::Output, Self::Err> {
        let user = self.reader.get_by_username(username).await?;
        info!(%user.id, "User received");

        Ok(user)
    }
}

impl Interactor<GetUsersInput> for GetUsers {
    type Output = Vec<User>;
    type Err = ErrKind<Infallible>;

    #[instrument(skip_all)]
    async fn execute(
        self,
        GetUsersInput { pagination }: GetUsersInput,
    ) -> Result<Self::Output, Self::Err> {
        let users = self.reader.get_all(pagination).await?;
        info!(count = %users.len(), "Users received");

        Ok(users)
    }
}

impl Interactor<Uuid> for DeleteUserById {
    type Output = ();
    type Err = ErrKind<UserByIdNotFound>;

    #[instrument(skip_all)]
    async fn execute(self, id: Uuid) -> Result<Self::Output, Self::Err> {
        let tx = self.tx_manager.begin().await?;

        if let Err(err) = self.users.delete_by_id(id).await {
            if let Err(rollback) = tx.rollback().await {
                error!(%rollback, "Failed to roll back user deletion");
            }
            return Err(err);
        }

        tx.commit().await?;
        info!(%id, "User deleted");

        Ok(())
    }
}
