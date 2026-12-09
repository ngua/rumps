# Client Spec

## Purpose

Defines the RUMPS client library (`rumps-server` client feature): connection lifecycle, authentication provider trait, CPS and RAII transaction styles, remote data operations, convenience reads, local variable access, and error handling.

## Requirements

### Requirement: Client builder and connection
`Client` SHALL be constructed via `ClientBuilder`. `ClientBuilder::connect()` sends `session.start` to the server and stores the returned session token. The `X-Session-Id` header SHALL be attached to every subsequent request automatically.

```rust
let client = Client::builder()
    .url("http://localhost:7700")
    .auth(auth::Method::Bearer("my-token".into()))
    .timeout(Duration::from_secs(30))
    .connect()
    .await?;
```

`Client::connect(url)` SHALL be a shorthand for `Client::builder().url(url).connect().await`.

#### Scenario: Successful connection
- **WHEN** `ClientBuilder::connect()` is called with a valid URL
- **THEN** the client sends `{"op": "session.start"}` to `POST /rpc`, stores the session token from the response, and returns `Ok(Client)`

#### Scenario: Connection with bearer auth
- **WHEN** `ClientBuilder::auth(auth::Method::Bearer(token))` is set
- **THEN** all requests include the `Authorization: Bearer <token>` header

#### Scenario: Connection with no auth
- **WHEN** `ClientBuilder::auth(auth::Method::None)` is set, or `.auth()` is not called
- **THEN** no authentication headers are attached to requests

#### Scenario: Connection with custom auth
- **WHEN** `ClientBuilder::auth(provider)` is called with a user-supplied `auth::Provider` impl
- **THEN** every outgoing request is passed through `provider.apply()` before sending, allowing the provider to attach arbitrary headers or other request modifications matching the server's custom auth scheme

#### Scenario: Server unreachable
- **WHEN** `ClientBuilder::connect()` is called but the server is unreachable
- **THEN** the client returns `Err` with a connection error

### Requirement: `auth::Provider` trait (client-side)
The `auth` module SHALL define a `Provider` trait, gated behind `#[cfg(feature = "client")]`. This is the client-side dual of `auth::Validator`: the validator checks incoming requests on the server, the provider decorates outgoing requests on the client.

```rust
#[cfg(feature = "client")]
pub trait Provider: Send + Sync + 'static {
    fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder;
}
```

`ClientBuilder::auth(v: impl Into<Arc<dyn auth::Provider>>)` accepts both `auth::Method` (via `From<auth::Method> for Arc<dyn auth::Provider>`: `Method::None` is a no-op, `Method::Bearer(token)` attaches `Authorization: Bearer <token>`) and custom providers (via `From<T: auth::Provider> for Arc<dyn auth::Provider>`) through a single method. The default when `.auth()` is not called is `Method::None`.

#### Scenario: Custom Provider for JWT
- **WHEN** a user implements `auth::Provider` to attach a JWT from a token source
- **THEN** every request the client sends passes through that implementation, and the server's corresponding custom `auth::Validator` validates the JWT

#### Scenario: Custom Provider for mTLS headers
- **WHEN** a user implements `auth::Provider` that attaches client certificate metadata headers
- **THEN** those headers are present on every outgoing request

### Requirement: Client close and Drop
`Client::close()` SHALL send `session.end` to the server and consume the `Client`. If a `Client` is dropped without calling `.close()`, the `Drop` impl SHALL spawn a background `tokio::spawn` task to send `session.end` as best-effort cleanup. The server's session reaper handles the case where this fails.

#### Scenario: Explicit close
- **WHEN** `client.close().await` is called
- **THEN** the client sends `{"op": "session.end"}` with the session's `X-Session-Id` header and returns `Result<()>`

#### Scenario: Drop without close
- **WHEN** a `Client` is dropped without calling `.close()`
- **THEN** a background task sends `session.end`; failure is silent (server reaper handles cleanup)

### Requirement: CPS-style transactions
`Client::transaction()` SHALL accept an async closure receiving `&Txn`, mirroring `Database::transaction()`. The client sends `txn.start` before the closure, `txn.commit` on `Ok`, and `txn.rollback` on `Err`.

```rust
let val = client.transaction(|txn| async move {
    txn.set("PATIENT", &key![123, "NAME"], value!("Alice")).await?;
    let v = txn.get("PATIENT", &key![123, "NAME"]).await?;
    Ok(v)
}).await?;
```

#### Scenario: Commit on success
- **WHEN** the closure returns `Ok(T)`
- **THEN** the client sends `txn.commit` and returns `Ok(T)`

#### Scenario: Rollback on error
- **WHEN** the closure returns `Err(E)`
- **THEN** the client sends `txn.rollback` and returns `Err(E)`

#### Scenario: Rollback on panic
- **WHEN** the closure panics
- **THEN** the client sends `txn.rollback` before propagating the panic

### Requirement: Transaction builder
`Client::build_txn()` SHALL return a `TxnBuilder` supporting `.timeout(ms)` and `.isolation(level)`. `TxnBuilder` offers both CPS (`.begin(|txn| async { ... })`) and RAII (`.start().await`) entry points.

```rust
let val = client.build_txn()
    .timeout(5000)
    .isolation("snapshot")
    .begin(|txn| async move {
        txn.set("COUNTER", &key!["hits"], value!(1)).await?;
        Ok(())
    }).await?;
```

#### Scenario: Builder with timeout
- **WHEN** `.timeout(5000)` is set on the builder
- **THEN** the `txn.start` request includes `"timeout-ms": 5000`

#### Scenario: Builder with isolation
- **WHEN** `.isolation("snapshot")` is set
- **THEN** the `txn.start` request includes `"isolation": "snapshot"`

### Requirement: RAII-style transactions
`Client::txn()` and `TxnBuilder::start()` SHALL return a `Txn` directly. The caller commits or rolls back explicitly. If the `Txn` is dropped without `.commit()` or `.rollback()`, the `Drop` impl SHALL spawn a background `txn.rollback`.

```rust
let txn = client.txn().await?;
txn.set("PATIENT", &key![1, "NAME"], value!("Bob")).await?;
txn.commit().await?;
```

#### Scenario: Explicit commit
- **WHEN** `txn.commit().await` is called
- **THEN** the client sends `txn.commit` and consumes the `Txn` by move; no `Drop` cleanup runs

#### Scenario: Explicit rollback
- **WHEN** `txn.rollback().await` is called
- **THEN** the client sends `txn.rollback` and consumes the `Txn` by move; no `Drop` cleanup runs

#### Scenario: Drop without commit or rollback
- **WHEN** a `Txn` is dropped without `.commit()` or `.rollback()`
- **THEN** a background task sends `txn.rollback`; failure is silent (server reaper handles cleanup)

### Requirement: Txn operations
`Txn` SHALL expose methods mirroring `Transaction` for all `global.*` ops. Each method sends the corresponding RPC with the stored transaction token.

| Method                               | RPC Op               | Return Type                              |
|--------------------------------------|----------------------|------------------------------------------|
| `get(name, key)`                     | `global.get`         | `Result<Option<Value>>`                  |
| `set(name, key, value)`              | `global.set`         | `Result<()>`                             |
| `increment(name, key, amount)`       | `global.increment`   | `Result<Value>`                          |
| `kill(name, key)`                    | `global.kill`        | `Result<()>`                             |
| `data(name, key)`                    | `global.data`        | `Result<DataStatus>`                     |
| `order(name, prefix, after)`         | `global.order`       | `Result<Option<Subscript>>`              |
| `query(name, after)`                 | `global.query`       | `Result<Option<Key>>`                    |
| `collect(name, scan, limit)`         | `global.collect`     | `Result<Entries>`                        |

The `name` parameter SHALL be `&str` (the global name without `^` prefix; the client is always in the global namespace for transaction ops).

#### Scenario: get existing key
- **WHEN** `txn.get("PATIENT", &key![123, "NAME"]).await` is called
- **THEN** the client sends `{"op": "global.get", "txn": "<token>", "name": "PATIENT", "key": [123, "NAME"]}` and returns `Ok(Some(value!("Alice")))`

#### Scenario: get missing key
- **WHEN** `txn.get("PATIENT", &key![999]).await` is called for a nonexistent key
- **THEN** the client returns `Ok(None)`

#### Scenario: set
- **WHEN** `txn.set("PATIENT", &key![123, "AGE"], value!(30)).await` is called
- **THEN** the client sends the corresponding `global.set` RPC and returns `Ok(())`

### Requirement: Collect streaming
`Txn::collect()`, `Client::collect()` and `Locals::collect()` SHALL take a `scan: impl Into<Scan>` and a `limit: Option<u64>`, and SHALL return `Entries`, a boxed `futures::Stream` of `Result<(Key, Option<Value>)>`. The stream parses the NDJSON response body line-by-line. The scan's bounds and direction, and the limit when present, SHALL be forwarded to the RPC.

#### Scenario: Stream all entries
- **WHEN** `txn.collect("PATIENT", Scan::default(), None).await?` is called
- **THEN** the client sends `{"op": "global.collect", "txn": "<token>", "name": "PATIENT"}` and returns a stream yielding each NDJSON line as a parsed `(Key, Option<Value>)` tuple

#### Scenario: Stream with scan bounds
- **WHEN** `txn.collect("LOG", scan, Some(100)).await?` is called with a `Scan` specifying bounds and direction
- **THEN** the RPC includes `start`, `end`, `dir`, and/or `limit` fields as appropriate

#### Scenario: Partial consumption
- **WHEN** the caller drops the stream before it is fully consumed
- **THEN** the underlying HTTP connection is closed; no resource leak occurs

### Requirement: Convenience reads on Client
`Client` SHALL expose convenience read methods that mirror `Database`'s read API. Each method sends the corresponding `global.*` RPC without a `"txn"` field; the server reads via an implicit snapshot. No ephemeral transaction management is needed.

| Method                               | RPC Op               | Return Type                              |
|--------------------------------------|----------------------|------------------------------------------|
| `get(name, key)`                     | `global.get`         | `Result<Option<Value>>`                  |
| `data(name, key)`                    | `global.data`        | `Result<DataStatus>`                     |
| `order(name, prefix, after)`         | `global.order`       | `Result<Option<Subscript>>`              |
| `query(name, after)`                 | `global.query`       | `Result<Option<Key>>`                    |
| `collect(name, scan, limit)`         | `global.collect`     | `Result<Entries>`                        |
| `list_globals()`                     | `global.list`        | `Result<Vec<String>>`                    |

#### Scenario: Convenience get
- **WHEN** `client.get("PATIENT", &key![123, "NAME"]).await` is called
- **THEN** the client sends `{"op": "global.get", "name": "PATIENT", "key": [123, "NAME"]}` (no `"txn"` field) and returns the value

#### Scenario: Convenience collect
- **WHEN** `client.collect("PATIENT", Scan::default(), None).await?` is called
- **THEN** the client sends `{"op": "global.collect", "name": "PATIENT"}` (no `"txn"` field) and returns a stream of NDJSON-parsed entries

#### Scenario: list_globals
- **WHEN** `client.list_globals().await` is called
- **THEN** the client sends `{"op": "global.list"}` and returns `Vec<String>`

### Requirement: Local operations
`Client::locals()` SHALL return a `Locals` handle for the session's local variables. `Locals` SHALL expose the same operations as `Txn`, with the same method names, signatures and return types, and each method SHALL send the corresponding `local.*` RPC op without a `"txn"` field. Creating a `Locals` handle SHALL be cheap, so `client.locals()` can be called for every operation.

| Method                               | RPC Op               | Return Type                              |
|--------------------------------------|----------------------|------------------------------------------|
| `get(name, key)`                     | `local.get`          | `Result<Option<Value>>`                  |
| `set(name, key, value)`              | `local.set`          | `Result<()>`                             |
| `increment(name, key, amount)`       | `local.increment`    | `Result<Value>`                          |
| `kill(name, key)`                    | `local.kill`         | `Result<()>`                             |
| `data(name, key)`                    | `local.data`         | `Result<DataStatus>`                     |
| `order(name, prefix, after)`         | `local.order`        | `Result<Option<Subscript>>`              |
| `query(name, after)`                 | `local.query`        | `Result<Option<Key>>`                    |
| `collect(name, scan, limit)`         | `local.collect`      | `Result<Entries>`                        |

#### Scenario: set and get round-trip
- **WHEN** `client.locals().set("TEMP", &key!["x"], value!(42)).await` is followed by `client.locals().get("TEMP", &key!["x"]).await`
- **THEN** the client sends `local.set` and then `local.get`, and the get returns `Ok(Some(value!(42)))`

### Requirement: Error types
The client SHALL define an error type (`client::Error`) that covers: HTTP transport errors (from `reqwest`), server-returned error responses (the `{"error": "..."}` JSON body with HTTP status code), and deserialization failures. The error type SHALL be convertible from `reqwest::Error` and provide access to the HTTP status code and error message when the server returned a structured error.

#### Scenario: Server error response
- **WHEN** the server returns `409` with `{"error": "transaction busy"}`
- **THEN** the client returns `Err(client::Error)` where `err.status() == Some(409)` and `err.message() == "transaction busy"`

#### Scenario: Transport error
- **WHEN** the connection is reset mid-request
- **THEN** the client returns `Err(client::Error)` wrapping the `reqwest` transport error
