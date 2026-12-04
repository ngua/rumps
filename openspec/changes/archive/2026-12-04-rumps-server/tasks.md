## 1. Crate Scaffolding

- [x] 1.1 Create `crates/rumps-server/` with `Cargo.toml` depending on `rumps-storage`, `rumps-types`, `axum`, `tokio`, `serde`, `serde_json`, `uuid`, `tower`, `tower-http`, `toml`, `dashmap`, `tracing`, `tracing-subscriber`
- [x] 1.2 Add workspace dependencies for new crates (`axum`, `uuid`, `tower`, `tower-http`, `toml`, `dashmap`, `clap`) in root `Cargo.toml`
- [x] 1.3 Create `src/lib.rs` (server builder, public API) and `src/main.rs` (CLI binary with clap)
- [x] 1.4 Implement TOML config loading (`config::Config` struct with `config::Server`, `config::Database`, `config::Session`, `config::Transaction`, `config::Auth` sections)

## 2. Wire Encoding Types

- [x] 2.1 Implement `wire::Subscript` newtype with custom `Deserialize`: JSON primitive inference + `$`-prefixed tag parsing; `Serialize` with tags for `Char`/`Json` and bare JSON for others
- [x] 2.2 Implement `wire::Value` newtype with custom `Deserialize`: JSON primitive inference + `$`-prefixed tag parsing; `Serialize` with tags for `Char`/`Json` and bare JSON for others
- [x] 2.3 Implement `wire::Key` as `Vec<wire::Subscript>` with `From`/`Into` conversions to `Key`
- [x] 2.4 Implement `wire::Increment` with inference (JSON int -> `Increment::Integer`, JSON float -> `Increment::Double`) and tag support
- [x] 2.5 Implement `wire::DataStatus` serialization (numeric `$DATA` codes: `0`, `1`, `10`, `11`)
- [x] 2.6 Unit tests for all wire type round-trips: inference, explicit tags, edge cases (`$char` validation, `$json` nesting, tag type mismatches: `{"$bool": 42}`, `{"$str": 42}`, `{"$char": ""}`, negative float increment deser)

## 3. RPC Protocol and Dispatch

- [x] 3.1 Create `src/rpc.rs`; define `rpc::Request` as a `#[serde(tag = "op")]` enum where each variant carries its own typed fields (e.g. `GlobalGet { txn: Uuid, name: String, key: wire::Key }`). Serde handles both op dispatch and field extraction in one deserialization step; unknown ops fail at deserialization with a `400`.
- [x] 3.2 Implement `Request::dispatch` method: takes `self` (by value, so fields can be moved into handlers without cloning), takes shared state, returns `Result<response::Response>`, matches on `self`, and dispatches to per-op handlers (initially stubs returning `todo!()`; filled in as handlers land in sections 4-7)
- [x] 3.3 Create `src/response.rs`; define per-op response structs (`response::Value`, `response::Ok`, `response::Session`, `response::Txn`, `response::Increment`, `response::Data`, `response::Order`, `response::Query`, `response::ListGlobals`) with `Serialize`; unified `response::Response` enum with `IntoResponse` impl; `response::NdjsonStream` for NDJSON streaming; `Request::dispatch` returns `Result<response::Response>` (no Axum types in dispatch logic)
- [x] 3.4 Create `src/router.rs` and wire up Axum router: `POST /rpc` -> Axum handler that deserializes body into `rpc::Request` and calls `Request::dispatch`, `GET /health`, `GET /status`

## 4. Session Management

- [x] 4.1 Create `src/session.rs` and implement `Session` struct (external UUID, internal `u64` ID, last activity timestamp, owned transaction set, `HashSet<SmolStr>` of used local names)
- [x] 4.2 Implement `session::Manager` with `DashMap<Id<Session>, Session>`, `AtomicU64` counter, shared `Database::in_memory()` for locals, `create()`, `get()`, `destroy()` methods. `destroy()` rolls back owned transactions and calls `kill(&Name::local(name), &key![internal_id])` for each used local name.
- [x] 4.3 Implement session reaper: background `tokio::spawn` task that periodically scans for idle sessions and destroys them via `session::Manager::destroy()`
- [x] 4.4 Implement `Session` Axum extractor (`impl FromRequestParts`) that reads and validates the `X-Session-Id` header and injects the session into the handler. Only `session.start` does not require a session and omits this extractor from their handler signature. Every other op goes through the session gate, including `session.end`.
- [x] 4.5 Implement `session.start` and `session.end` op handlers
- [x] 4.6 Add phantom-typed `Id<T>` newtype in `lib.rs` (wraps `Uuid` with `PhantomData<T>`; derives/impls `Serialize`, `Deserialize`, `Display`, `Hash`, `Eq`, `Clone`, `Copy`). Use `Id<Session>` for session tokens and `Id<Txn>` for transaction tokens (where `Session` and `Txn` are the existing marker types). Refactor all bare `Uuid` usages in `session.rs`, `rpc.rs`, and `response.rs` to the appropriate `Id<_>` type.

## 5. Transaction Management

- [x] 5.1 Create `src/transaction.rs`; define `transaction::Entry` struct (`session: Id<Session>`, `txn: Arc<Transaction>`, `last_use: Instant`); implement `transaction::Store` with `DashMap<Id<Txn>, Entry>` (txn token -> entry). `Store::get` clones the `Arc` and drops the shard guard before returning, so callers never hold a `DashMap` lock across `.await`.
- [x] 5.2 Implement `txn.start` handler: build transaction from `Database`, optional isolation/timeout, store in `transaction::Store`
- [x] 5.3 Implement `txn.commit` handler: remove the entry from the `DashMap`, then `Arc::try_unwrap` to extract the owned `Transaction` for `.commit()`. Returns `409 TxnBusy` if a concurrent op holds an `Arc` clone.
- [x] 5.4 Implement `txn.rollback` handler: same pattern as commit; `Arc::try_unwrap` then `.rollback()`, `409 TxnBusy` on contention.
- [x] 5.5 Implement transaction token validation: lookup in store, verify session ownership, update last-use timestamp
- [x] 5.6 Implement transaction reaper: background task that rolls back idle transactions

## 6. Shared Handler Logic and Operation Handlers

Global and local ops differ only in how the "database context" is obtained: global ops look up a `Transaction` by token, local ops use the session's in-memory `Database`. To avoid duplicating every handler, define a trait abstracting over both:

```rust
trait Context {
    async fn get(&self, name: &Name, key: &Key) -> Result<Option<Value>>;
    async fn set(&self, name: &Name, key: &Key, val: Value) -> Result<()>;
    async fn increment(&self, name: &Name, key: &Key, amt: Increment) -> Result<Value>;
    async fn kill(&self, name: &Name, key: &Key) -> Result<()>;
    async fn data(&self, name: &Name, key: &Key) -> Result<DataStatus>;
    async fn order(&self, name: &Name, key: &Key, after: Option<&Subscript>) -> Result<Option<Subscript>>;
    async fn query(&self, name: &Name, after: Option<&Key>) -> Result<Option<Key>>;
}
```

Implement for both `&Transaction` and session-scoped `&Database`. Each op handler is generic over `Context`; the `rpc::Request` match arm resolves which context to use and calls the shared handler.

- [x] 6.1 Create `src/handler.rs`; define `handler::Context` trait with the methods above
- [x] 6.2 Implement `handler::Context` for `Transaction` (delegates to `Transaction::get`, etc.)
- [x] 6.3 Implement `handler::Context` for session-local context: wraps the shared in-memory `Database` and the session's internal `u64` ID. Prepends the session ID to keys on the way in, strips it on the way out. Tracks used local names in the session's `HashSet<SmolStr>` on write ops.
- [x] 6.4 Implement shared `get` handler: deserialize `wire::Key`, call `Context::get`, serialize response
- [x] 6.5 Implement shared `set` handler: deserialize `wire::Key` + `wire::Value`, call `Context::set`
- [x] 6.6 Implement shared `increment` handler: deserialize `wire::Key` + `wire::Increment`, call `Context::increment`, serialize new value
- [x] 6.7 Implement shared `kill` handler: deserialize `wire::Key`, call `Context::kill`
- [x] 6.8 Implement shared `data` handler: deserialize `wire::Key`, call `Context::data`, serialize `wire::DataStatus`
- [x] 6.9 Implement shared `order` handler: deserialize `wire::Key` (prefix) + optional `wire::Subscript` (after), call `Context::order`, serialize response
- [x] 6.10 Implement shared `query` handler: deserialize optional `wire::Key` (after), call `Context::query`, serialize response
- [x] 6.11 Implement `global.list`: call `Database::list_globals`, serialize response. This op does not use `Context`.

## 7. Global/Local Dispatch Wiring

- [x] 7.1 Wire `global.*` variants in the `rpc::Request` match to resolve the `Transaction` from the `txn` token and call the shared handler with the transaction as `handler::Context`
- [x] 7.2 Wire `local.*` variants in the `rpc::Request` match to resolve the session's local `Database` and call the shared handler with it as `handler::Context`

## 7.5. Optional Transaction on Read-Only Global Ops

Read-only `global.*` ops (`get`, `data`, `order`, `query`, `collect`) currently require a `txn` field. This diverges from the native Rust API where `Database::get`, etc. read via implicit snapshots without a transaction. Retrofit the server to accept `txn` as optional on these ops.

- [x] 7.5.1 Implement `handler::Context` for `Database` (read methods delegate to `Database::get`, etc.; write methods return an error). This allows `Handler` to be used with either `Transaction` or `Database` as the context.
- [x] 7.5.2 Change `txn` from `Id<Txn>` to `Option<Id<Txn>>` on `GlobalGet`, `GlobalData`, `GlobalOrder`, `GlobalQuery`, `GlobalCollect` in `rpc::Request`. Write ops (`GlobalSet`, `GlobalIncrement`, `GlobalKill`) keep `txn: Id<Txn>`.
- [x] 7.5.3 Update dispatch for read-only global ops: when `txn` is `Some`, resolve the transaction and use it as `Context`; when `None`, use `&state.db` as `Context`.
- [x] 7.5.4 Update tests: the `deser_global_get_missing_txn_rejected` test becomes a success case; add tests for txn-less reads dispatching to `Database` and txn-ful reads dispatching to `Transaction`.

## 8. NDJSON Streaming (collect)

- [x] 8.1 Implement `Scan` construction from wire fields using `rumps-types` types: `start`/`end` -> `Bounds::new(...)` with `Bound::Included`/`Bound::Excluded`/`Bound::Unbounded`; `dir` -> `Dir::Forward`/`Dir::Reverse` (see wire-encoding `Dir` spec); combine into `Scan::new(bounds, dir)`. Default to `Bounds::full()` and `Dir::Forward`.
- [x] 8.2 Implement `global.collect`: build `Scan`, call `Transaction::collect` (which returns `Stream<Item = Result<(Key, Option<Value>)>>`). Map stream items to `(wire::Key, Option<wire::Value>)` using `.map_ok(...)`, serialize each to a JSON line, and return via `Body::from_stream()`.
- [x] 8.3 Implement `local.collect`: same as above but on the shared in-memory `Database`. Prepend session internal ID to scan bounds, strip the session ID prefix from keys in the NDJSON output.
- [x] 8.4 Implement `limit` support: wrap stream in `.take(limit)` when present
- [x] 8.5 Integration test: stream multiple entries, verify NDJSON format and ordering

## 9. Authentication

- [x] 9.1 Implement `Auth` Axum extractor (`impl FromRequestParts`): reads `Authorization: Bearer <token>` from the request, compares to the configured token, and produces a typed `Auth` value on success or returns `401` on failure. In `--no-auth` mode, the extractor always succeeds with a default `Auth` context.
- [x] 9.2 Add `Auth` extractor to the `rpc` and `status` handler signatures. `health` omits it, naturally bypassing auth with no special logic.
- [x] 9.3 Refuse to start without auth config and without `--no-auth`; print loud warning to stderr when `--no-auth`

## 10. Error Handling

- [x] 10.1 Implement `StorageError` -> HTTP status code mapping (per server-errors spec) in the unified `error::Error` type
- [x] 10.2 Implement `IntoResponse` for `error::Error`, producing `{"error": "..."}` JSON bodies with appropriate HTTP status codes
- [x] 10.3 Wire up error handling in all op handlers: convert `rumps_types::Error` to `error::Error`. All fallible functions use the crate's `Result` alias (`use error::Result`); use `result::Result` when `std`'s `Result` is needed.
- [x] 10.4 Handle request validation errors (missing fields, bad JSON, unknown ops) as `400`

## 11. Admin Endpoints

- [x] 11.1 Implement `GET /health` returning `{"ok": true}`
- [x] 11.2 Implement `GET /status` (requires `Auth`) returning JSON with: `session-count`, `transaction-count`, and `DatabaseStats` fields: `root-count`, `active-txns`, `dirty` (write/flush counts; persistent DBs only), `storage` (page count, file size; persistent DBs only), `in-memory`. B-tree stats (`btree`) are only populated with the `rumps-storage` `debug` feature (adds write-lock overhead; not for production); B-tree stats are empty when the feature is off (we cannot detect this, so `btree` is included in the response regardless).

## 12. Integration Tests

- [x] 12.1 End-to-end test: session lifecycle (start, use, end)
- [x] 12.2 End-to-end test: transaction lifecycle (start, global ops, commit/rollback)
- [x] 12.3 End-to-end test: local ops across sessions (isolation check)
- [x] 12.4 End-to-end test: wire encoding round-trips (all type variants including tags)
- [x] 12.5 End-to-end test: NDJSON streaming with bounded scans
- [x] 12.6 End-to-end test: error responses (missing txn, expired session, write conflict)
- [x] 12.7 End-to-end test: auth (valid token, invalid token, missing token, `--no-auth`)
- [x] 12.8 End-to-end test: NDJSON streaming disconnection/partial read (client disconnects mid-stream; verify server does not leak resources)

## 13. Observability

- [x] 13.1 Add `tracing` dependency; set up `tracing-subscriber` in `main.rs` with structured JSON logging
- [x] 13.2 Instrument `rpc` with a `tracing::Span` per request containing: op name, session ID, transaction ID (when present), and a generated request ID
- [x] 13.3 Add `tracing` spans to session and transaction lifecycle events (create, destroy, reap, commit, rollback)

## 14. Graceful Shutdown

- [x] 14.1 Implement graceful shutdown on `SIGTERM`/`SIGINT`: stop accepting new connections, drain in-flight requests using `axum::serve`'s `with_graceful_shutdown`
- [x] 14.2 On shutdown, roll back all active transactions and destroy all sessions
- [x] 14.3 Ensure the WAL is flushed and the database is closed cleanly before process exit

## 15. Request Safety

- [x] 15.1 Add `tower-http` `RequestBodyLimit` layer to cap request body size (default 1 MB, configurable). This prevents unbounded memory allocation from oversized request bodies.

## 15b. Auth Refactor

Replace the hardcoded bearer-or-nothing auth with pluggable validation. The current `Auth` extractor has auth-scheme logic baked in and `AppState` carries a `no_auth: bool` (boolean blindness). After this section, `Auth` delegates to an `Arc<dyn auth::Validator>` and the server builder accepts arbitrary auth schemes.

- [x] 15b.1 Define `auth::Validator` trait (`fn validate(&self, parts: &Parts) -> Result<()>`) and `auth::Method` enum (`None`, `Bearer(String)`) in `src/auth.rs`. Implement `Validator` for a `NoopValidator` struct (always succeeds) and a `BearerValidator(String)` struct (checks `Authorization: Bearer <token>` header). Both structs are `pub(crate)`.
- [x] 15b.2 Implement `From<auth::Method> for Arc<dyn auth::Validator>`: `Method::None` -> `Arc::new(NoopValidator)`, `Method::Bearer(token)` -> `Arc::new(BearerValidator(token))`. Add `Validator::custom(v: impl Validator) -> Arc<dyn Validator>` associated function (with `Self: Sized` bound) so custom validators can convert without a blanket `From` (blocked by orphan rules on `Arc`).
- [x] 15b.3 Add a single `Server::auth(v: impl Into<Arc<dyn auth::Validator>>)` builder method that stores the validator. Remove `Server::no_auth()` and the `no_auth: bool` from both `Server` and `AppState`. Replace `AppState::no_auth` with `validator: Arc<dyn auth::Validator>`. Usage: `server.auth(auth::Method::None)`, `server.auth(auth::Method::Bearer("tok".into()))`, `server.auth(auth::Validator::custom(my_validator))`.
- [x] 15b.4 Define `auth::BearerSource` enum with variants `UnsafeLiteral(String)`, `Env(String)`, `File(PathBuf)`. Implement `BearerSource::resolve(&self) -> Result<String>`: `UnsafeLiteral(s)` returns `s` directly, `Env(var)` reads `std::env::var(var)`, `File(path)` reads the file and trims whitespace. Errors (missing env var, unreadable file) produce descriptive `Error` variants. Replace `Method::Bearer(String)` with `Method::Bearer(BearerSource)`. Replace `From<auth::Method> for Arc<dyn Validator>` with `TryFrom`, calling `BearerSource::resolve()` for the `Bearer` variant. Update `config::Auth::Bearer` to accept `token: Option<String>`, `token_env: Option<String>`, `token_file: Option<PathBuf>`. Add `Config::resolve(&self) -> Result<auth::BearerSource>` that validates exactly one source is present and constructs the corresponding variant; zero or more than one is an error. Update `main.rs` to call `Config::resolve()` and pass the result to `Method::Bearer(source)`.
- [x] 15b.5 Refactor `Auth::from_request_parts` to delegate entirely to `state.validator.validate(parts)`. Remove all scheme-specific logic and the `no_auth` / `config.auth` branching from the extractor.
- [x] 15b.6 Update `Server::run()`: replace the `no_auth` / `config.auth.is_none()` startup check with a check that `self.validator` is set (i.e. `.auth()` was called). Keep the stderr warning when the validator is `NoopValidator` (i.e. `Method::None`). To detect this, add a `fn is_noop(&self) -> bool` method to `auth::Validator` with a default impl returning `false`; `NoopValidator` overrides it to return `true`.
- [x] 15b.7 Update `main.rs`: read config and CLI flags, construct `auth::Method::None` (if `--no-auth`) or `auth::Method::Bearer(source)` (from resolved `config.auth`), pass to `Server::auth()`. The startup-failure path (no `--no-auth` and no `[auth]` config) moves here.
- [x] 15b.8 Update auth tests to use `Server::auth(auth::Method::...)` instead of `Server::no_auth()`. Add a test for a custom `auth::Validator` impl passed via `auth::Validator::custom()` to `Server::auth()`. Add tests for `BearerSource` resolution: `Env` with set/unset var, `File` with valid/missing path, `UnsafeLiteral`.

## 16. Client Module (`rumps_server::client`)

- [x] 16.1 Add `reqwest` (with `json`, `stream` features) and `futures` as optional workspace/crate dependencies behind a `client` feature flag; gate `src/client.rs` module with `#[cfg(feature = "client")]`. Define `auth::Provider` trait (`fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder`) in `src/auth.rs`, gated behind `#[cfg(feature = "client")]`. Implement `From<auth::Method> for Arc<dyn auth::Provider>`: `Method::None` -> a provider that is a no-op, `Method::Bearer(token)` -> a provider that attaches `Authorization: Bearer <token>`. Add `Provider::custom(v: impl Provider) -> Arc<dyn Provider>` associated function (same pattern as `Validator::custom`; blanket `From` blocked by orphan rules on `Arc`). Create `Client` struct (holds `reqwest::Client`, base URL, session token, `Arc<dyn auth::Provider>`; not `Clone`) and `pub(crate)` RPC helper method that applies the provider and attaches `X-Session-Id`, sends `POST /rpc`, and deserializes the response (or maps error bodies to `client::Error`)
- [x] 16.2 Define `client::Error` enum covering transport errors (`reqwest::Error`), server errors (HTTP status + `{"error": "..."}` body), and deserialization failures. Implement `From<reqwest::Error>`, `std::error::Error`, and accessors `.status()` / `.message()`. Define `client::Result<T>` alias.
- [x] 16.3 Implement `ClientBuilder` with `.url()`, `.auth(v: impl Into<Arc<dyn auth::Provider>>)`, `.timeout(duration)`, `.connect().await` (sends `session.start`, stores token). Accepts `auth::Method` (via `From`) or a custom `auth::Provider` (via `Provider::custom()`). Default is `Method::None` when `.auth()` is not called. Implement `Client::connect(url)` shorthand.
- [x] 16.4 Implement `Client::close()` (sends `session.end`, consumes `Client`). Implement `Drop` for `Client`: if not explicitly closed, `tokio::spawn` a fire-and-forget `session.end` request.
- [x] 16.5 Extract `RpcHandle` struct (holds `reqwest::Client`, base URL, session token, `Arc<dyn Provider>`; `#[derive(Clone)]`) with `rpc`, `handle`, and `spawn` methods. Refactor `Client` to wrap `inner: RpcHandle`. Implement `RemoteTxn` struct (holds cloned `RpcHandle` + transaction token; not `Clone`). Implement `RemoteTxn::commit(self)` and `RemoteTxn::rollback(self)` (both consume `self` by move; send `txn.commit` / `txn.rollback`). Implement `Drop`: if neither commit nor rollback consumed the value, `spawn` a `txn.rollback`.
- [x] 16.6 Implement `Client::transaction()` (CPS-style): sends `txn.start`, constructs `RemoteTxn`, passes `&RemoteTxn` to the closure, commits on `Ok`, rolls back on `Err` or panic.
- [x] 16.7 Implement `TxnBuilder` with `.timeout(ms)`, `.isolation(level)`. Implement `.begin(|txn| async { ... })` (CPS) and `.start().await` (RAII, returns `RemoteTxn`). Wire `Client::build_txn()` and `Client::txn()`.
- [x] 16.8 Implement `RemoteTxn` data operations: `.get()`, `.set()`, `.kill()`, `.increment()`, `.data()`, `.order()`, `.query()`. Each sends the corresponding `global.*` RPC with the stored transaction token and deserializes the response into the appropriate `rumps_types` type via `wire` conversions.
- [x] 16.9 Implement `RemoteTxn::collect()`: sends `global.collect` with optional `Scan` parameters, returns `impl Stream<Item = client::Result<(Key, Option<Value>)>>` by parsing the NDJSON response body line-by-line from the `reqwest` byte stream (use stream combinators; do not `await` and then parse).
- [x] 16.10 Implement convenience read methods on `Client`: `.get()`, `.data()`, `.order()`, `.query()`, `.collect()` (each sends the corresponding `global.*` RPC without a `"txn"` field; the server reads via implicit snapshot). Implement `.list_globals()` (sends `global.list` directly).
- [x] 16.11 Implement local ops on `Client`: `.local_get()`, `.local_set()`, `.local_kill()`, `.local_increment()`, `.local_data()`, `.local_order()`, `.local_query()`, `.local_collect()`. Each sends the corresponding `local.*` RPC.
- [x] 16.12 Integration tests: `ClientBuilder` connect/close lifecycle, CPS transaction commit/rollback, RAII transaction commit/rollback/drop, convenience reads, local ops round-trip, collect streaming, error propagation (server errors, transport errors)
- [x] 16.12.1 Unit tests for `RpcHandle::ndjson`: multi-chunk reassembly, partial lines spanning chunks, trailing line without `\n`, empty stream, interleaved small and large chunks

## 17. README

Create `crates/rumps-server/README.org` modeled on the root `README.org`: not a dry API reference or protocol dump, but a readable document that motivates the crate, shows how to use it, and makes someone want to try it. The stashed draft (`stash@{0}`) is explicitly what NOT to do; it reads like auto-generated endpoint documentation. Let lines wrap naturally; do not hard-wrap or truncate lines at any column width.

- [x] 17.1 Introduction section: what `rumps-server` is (HTTP RPC server for remote RUMPS access), why it exists (use RUMPS from any language, no need for implementing an obscure wire protocol, deploy as a standalone service, embed in a custom app), and the key design points (single `POST /rpc` endpoint, JSON wire encoding with type inference, session/transaction lifecycle, NDJSON streaming for `collect`). Should read as a motivation, not a feature list.
- [x] 17.2 Quick start section with two subsections: **Running the binary** (build command, minimal invocation with `--no-auth`, example `curl` session showing `session.start` -> `global.set` -> `global.get` -> `session.end` as a coherent narrative, not isolated snippets) and **Embedding in Rust** (programmatic `Server` builder example showing `.database()`, `.auth()`, `.run()` with brief explanation).
- [x] 17.3 Configuration section: show a complete example `server.toml` with inline comments explaining each section (`[server]`, `[database]`, `[session]`, `[transaction]`, `[auth]`). Mention CLI overrides (`--bind`, `--port`, `--db`, `--no-auth`) in a short paragraph, not a table of flags. Mention structured JSON logging via `RUST_LOG`.
- [x] 17.4 Rust client section (feature-gated under `client`): show `Client::connect` and `ClientBuilder` with auth, a CPS transaction example, convenience reads without a transaction, `collect` streaming, and local ops. Should mirror the narrative flow of the root README's quick-start Rust API section; not just method signatures.
- [x] 17.5 Wire encoding section: explain the JSON type inference rule (booleans, integers, floats, strings map naturally) and the `$`-prefixed tag system for types that cannot be inferred (`$char`, `$json`, `$int`, `$float`, `$bool`, `$str`). Use a brief table for the tag reference, but lead with a paragraph explaining why tags exist.
- [x] 17.6 Authentication section: explain the startup requirement (must configure auth or pass `--no-auth`), bearer token sources (`token`, `token_env`, `token_file` in config), and the custom validator escape hatch for embedding. Keep it short.
- [x] 17.7 Final polish: add a table of contents (`:toc@2@gh:` property), ensure consistent org-mode formatting (use `=code=` for inline code, `#+begin_src` for blocks), verify all code examples are correct against the actual API. No sections longer than they need to be; every paragraph should earn its place.
