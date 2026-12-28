# Web template

A Rust REST API template with Axum, Froodi, PostgreSQL, and OpenAPI documentation.

## Run locally

Requires Rust, Docker, and `just`. Run these commands from `web-template/`.

Copy the configuration:

```sh
cp .env.template .env
cp configs/dev.template.toml configs/dev.toml
```

Set matching database credentials in both files. Start PostgreSQL, apply
migrations, and run the API:

```sh
just docker-dev-up
just docker-migrate up
just run-dev
```

The default address is `http://127.0.0.1:3001`.

## API

- `/api/v1/users` — example user endpoints.
- `/docs` — interactive API documentation.
- `/api-docs/openapi.json` — OpenAPI schema.
- `/ping` and `/status` — health checks.

## OpenAPI schema

Regenerate `openapi.yaml` after changing the API:

```sh
just openapi
```

Check that the schema is up to date:

```sh
just openapi-check
```

## Transactions

A command receives its repositories and a `TxManager` directly from Froodi.
Only the command calls `begin()`. Resolving a repository opens no connection.

```rust
let mut tx = self.tx_manager.begin().await?;
self.users.add(user).await?;

let child = tx.begin_nested().await?;
self.users.delete_by_id(id).await?;
child.rollback().await?; // undo the delete, keep the insert

tx.commit().await?;
```

The example shows the transaction boundary. In the actual interactors,
domain errors are mapped to the command error and explicit rollback is awaited.
If rollback fails, the command logs that failure and preserves the original
error. Dropping an unfinished handle queues rollback via SeaORM.

### Wiring a repository

In `src/di.rs`, register one provider per interface in the request scope.
For example, the user repository uses the shared connection adapter.

```rust
provide(|Inject(context): Inject<TransactionContext>| async move {
    Ok(boxed!(SeaOrmUserRepo::new(context); UserRepo))
}),
```

Inject the interface only into commands that need it. Replace the concrete
provider to swap implementations. Keep writes on the same connection adapter
when they must commit together. The implementation is generic over
`ConnectionTrait`. Domain traits and the transaction manager have no repository
list or SeaORM type parameters.

The application-scoped `UserReader` uses the pool. Calling it while holding a
write transaction requires a second connection and cannot see uncommitted
writes. For read-your-writes, bind `SeaOrmUserReader::new(context)` to a
separate request-scoped interface or expose that read on the write repository.

### Lifetime and concurrency

- One request context permits one outer begin attempt, including failures and
  cancellation. Use a fresh scope for another independent unit of work.
- Await each repository operation in order. A competing statement gets an
  immediate error. Commit, rollback, drop or scope close during a statement
  revokes the transaction. An in-flight statement still needs to finish or be
  dropped. No application mutex guard is held during database I/O.
- Nested handles borrow their parent. A statement uses the active savepoint
  when it starts executing. Await all work before leaving that level. Never
  detach a task carrying a handle or repository.
- A driver error marks the current level as failed. Committing it rolls that
  level back and returns an error. Cancelling an admitted SQL future discards
  the whole transaction. Losing the response to an already sent COMMIT leaves
  the outcome uncertain. Check the operation ID before retrying.
- The request finalizer rolls back any idle, unfinished stack. An interrupted
  handler may skip finalization. Handle drop and operation cancellation also
  revoke access, even while the container retains the repository.
- This adapter targets PostgreSQL and supports ordinary SeaORM statements.
  Streaming and unprepared SQL are unavailable. Keep transaction control out
  of raw statements. The adapter does not parse SQL.

### Tests

Run the offline checks or include the PostgreSQL tests with an isolated
`TEST_DATABASE_URL`. Each database test creates its own temporary table.
The observer test requires access to the same user's `pg_stat_activity`.

```sh
cargo test --locked -p web_template
# Set TEST_DATABASE_URL to a disposable PostgreSQL database first.
cargo test --locked -p web_template -- --include-ignored --test-threads=4
```
