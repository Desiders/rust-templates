use std::{sync::Arc, time::Duration};

use froodi::{DefaultScope::App, async_impl::Container, instance, registry};
use sea_orm::{ConnectOptions, ConnectionTrait as _, Database, DatabaseConnection};
use tokio::time::timeout;
use uuid::Uuid;
use web_template::{
    application::{
        common::interactor::Interactor as _,
        db::tx_manager::TxManager,
        user::{
            dtos::CreateUser,
            interactors::AddUser,
            interfaces::{UserReader, UserRepo},
        },
    },
    di::{interactors, transactions},
    domain::{
        common::errors::ErrKind,
        user::{entities::User, errors::CreateUserError},
    },
    infra::db::{readers::user::SeaOrmUserReader, tx_manager::TransactionContext},
};

// Replace only the pool. Use the same providers and finalizer as the HTTP API.
fn app(pool: DatabaseConnection) -> Container {
    Container::new(registry! {
        provide(App, instance(pool)),
        extend_fragment(transactions!(), interactors!()),
    })
}

#[tokio::test]
async fn request_scoping_and_validation_work_without_a_database() -> anyhow::Result<()> {
    let app = app(DatabaseConnection::default());
    let first = app.clone().enter_build()?;
    let second = app.clone().enter_build()?;

    let context = first.get::<TransactionContext>().await?;
    assert!(Arc::ptr_eq(&context, &first.get().await?));
    assert!(!Arc::ptr_eq(&context, &second.get().await?));
    let users = first.get::<Box<dyn UserRepo>>().await?;
    assert!(Arc::ptr_eq(&users, &first.get().await?));
    assert!(!Arc::ptr_eq(&users, &second.get().await?));
    let reader = first.get::<Box<dyn UserReader>>().await?;
    assert!(Arc::ptr_eq(&reader, &second.get().await?));

    let add = first.get_transient::<AddUser>().await?;
    let invalid = CreateUser {
        id: Uuid::now_v7(),
        username: Some("!".into()),
    };
    assert!(matches!(
        add.execute(invalid).await,
        Err(ErrKind::Expected(CreateUserError::InvalidUsername(_)))
    ));

    first.close().await;
    second.close().await;
    app.close().await;
    Ok(())
}

async fn postgres_app() -> anyhow::Result<Container> {
    // One connection keeps the temporary table local to this test. A leaked
    // transaction would prevent the next request or reader from acquiring it.
    let mut options = ConnectOptions::new(std::env::var("TEST_DATABASE_URL")?);
    options
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(3));
    let pool = Database::connect(options).await?;
    pool.execute_unprepared(
        "CREATE TEMP TABLE users (
            id uuid PRIMARY KEY, username text UNIQUE,
            created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL
        )",
    )
    .await?;
    Ok(app(pool))
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn closing_a_request_rolls_back_even_when_the_handle_is_retained() -> anyhow::Result<()> {
    let app = postgres_app().await?;
    let request = app.clone().enter_build()?;
    let users = request.get::<Box<dyn UserRepo>>().await?;
    let manager = request.get::<Box<dyn TxManager>>().await?;
    let reader = app.get::<Box<dyn UserReader>>().await?;
    let id = Uuid::now_v7();

    assert!(users.add(User::new(id, None)).await.is_err());
    let tx = manager.begin().await?;
    assert_eq!(users.add(User::new(id, None)).await?.id, id);
    timeout(Duration::from_secs(3), request.close()).await?;

    // The finalizer must release the connection before we drop the handle.
    assert!(matches!(
        reader.get_by_id(id).await,
        Err(ErrKind::Expected(_))
    ));
    assert!(users.add(User::new(id, None)).await.is_err());
    assert!(tx.commit().await.is_err());
    assert!(manager.begin().await.is_err());

    // Closing a request also revokes a manager that never started a transaction.
    let unused = app.clone().enter_build()?;
    let manager = unused.get::<Box<dyn TxManager>>().await?;
    unused.close().await;
    assert!(manager.begin().await.is_err());

    app.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn dropping_a_handle_releases_the_connection_before_scope_close() -> anyhow::Result<()> {
    let app = postgres_app().await?;
    let first = app.clone().enter_build()?;
    let users = first.get::<Box<dyn UserRepo>>().await?;
    let tx = first.get::<Box<dyn TxManager>>().await?.begin().await?;
    let id = Uuid::now_v7();
    users.add(User::new(id, None)).await?;
    drop(tx);

    let second = app.clone().enter_build()?;
    let add = second.get_transient::<AddUser>().await?;
    add.execute(CreateUser { id, username: None }).await?;
    second.close().await;

    let reader = app.get::<Box<dyn UserReader>>().await?;
    assert_eq!(reader.get_by_id(id).await?.id, id);
    assert!(users.delete_by_id(id).await.is_err());
    first.close().await;
    app.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn pooled_reader_needs_another_connection_while_a_write_is_open() -> anyhow::Result<()> {
    let app = postgres_app().await?;
    let request = app.clone().enter_build()?;
    let users = request.get::<Box<dyn UserRepo>>().await?;
    let reader = request.get::<Box<dyn UserReader>>().await?;
    let tx = request.get::<Box<dyn TxManager>>().await?.begin().await?;
    let id = Uuid::now_v7();
    users.add(User::new(id, None)).await?;

    // A transaction-bound reader can reuse the very same implementation.
    let inside = SeaOrmUserReader::new(request.get::<TransactionContext>().await?);
    assert_eq!(inside.get_by_id(id).await?.id, id);

    // A caller waiting indefinitely here could never reach COMMIT.
    assert!(
        timeout(Duration::from_millis(75), reader.get_by_id(id))
            .await
            .is_err()
    );
    tx.commit().await?;
    assert_eq!(reader.get_by_id(id).await?.id, id);
    request.close().await;
    app.close().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires isolated PostgreSQL via TEST_DATABASE_URL"]
async fn aborted_handler_rolls_back_before_froodi_finalization() -> anyhow::Result<()> {
    let app = postgres_app().await?;
    let request = app.clone().enter_build()?;
    let users = request.get::<Box<dyn UserRepo>>().await?;
    let manager = request.get::<Box<dyn TxManager>>().await?;
    let id = Uuid::now_v7();
    let (written, ready) = tokio::sync::oneshot::channel();

    let handler = tokio::spawn(async move {
        let _tx = manager.begin().await.unwrap();
        users.add(User::new(id, None)).await.unwrap();
        written.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    timeout(Duration::from_secs(3), ready).await??;
    handler.abort();
    assert!(matches!(handler.await, Err(err) if err.is_cancelled()));

    let reader = app.get::<Box<dyn UserReader>>().await?;
    assert!(matches!(
        reader.get_by_id(id).await,
        Err(ErrKind::Expected(_))
    ));
    request.close().await;
    app.close().await;
    Ok(())
}
