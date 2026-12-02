## Context

RUMPS is an embedded database accessed exclusively through its Rust API. Remote clients, non-Rust languages, and network-distributed tooling have no access path. The `rumps-storage` crate is deliberately dependency-free from server concerns; networking belongs in a separate crate.

The existing API surface (`Database`, `Transaction`, `TransactionBuilder`) is well-defined with clear ownership semantics (transactions own write buffers, sessions own locals). The challenge is mapping these Rust-native ownership patterns to a stateless HTTP protocol.

## Goals / Non-Goals

**Goals:**
- HTTP RPC server in a new `rumps-server` crate that provides remote access to all core RUMPS operations
- Type-safe wire encoding that preserves the full RUMPS type system (all `Subscript` and `Value` variants) while keeping the common case (numbers, strings, bools) ergonomic
- Session and transaction lifecycle management with timeout-based reaping
- Streaming support for `collect` operations via NDJSON
- Pluggable auth via Axum extractor

**Non-Goals:**
- WebSocket support (future consideration)
- Rate limiting (defer to reverse proxy)
- TLS termination (defer to reverse proxy)
- Query language support (lives in `rumps-query`)
- Batch/pipeline requests (single op per request for v1)
- Non-Rust client libraries (other languages use raw HTTP)

## Decisions

### 1. Crate structure

`crates/rumps-server/` with both `lib.rs` (for embedding/testing) and `main.rs` (CLI binary). The library exposes the server builder; the binary handles CLI args, config loading, and startup.

**Why:** Separating lib from bin lets users embed the server in custom applications and makes integration testing straightforward.

### 2. Wire encoding: type inference with `$`-prefixed tags

JSON primitives are inferred to RUMPS types; exotic types use `$`-prefixed tags.

**Inference rules (request deserialization):**

| JSON value        | Subscript             | Value              |
|-------------------|-----------------------|--------------------|
| `true`/`false`    | `Boolean`             | `Boolean`          |
| integer (no `.`)  | `Number(n as f64)`    | `Integer(n)`       |
| float (has `.`)   | `Number(n)`           | `Double(n)`        |
| `"string"`        | `String`              | `String`           |
| object/array      | parse as tag; else error | parse as tag; else error |

Note: `Subscript::Number` is always `f64` regardless of whether the JSON was integer or float. `Value` distinguishes `Integer` from `Double` based on whether the JSON number has a fractional part.

**Explicit tags:** `{"$bool": true}`, `{"$int": 42}`, `{"$float": 42}`, `{"$char": "A"}`, `{"$str": "hello"}`, `{"$json": {...}}`

**Response serialization:** Always uses tags for `Char` and `Json` to enable lossless round-tripping. `Boolean`, `Integer`, `Double`, `String` use bare JSON.

**Implementation:** Custom `serde::Deserialize` for a `wire::Subscript` / `wire::Value` newtype that wraps the core types. The `Deserialize` impl uses `serde_json::Value` as an intermediate: check if it's a tagged object (single key starting with `$`), otherwise infer.

**Alternatives considered:**
- Full tagging always: rejected; makes the common case verbose (`{"$int": 123}` vs `123`)
- Infer everything including JSON: rejected; ambiguity between `{"a": 1}` as a tagged type vs a JSON subscript is irrecoverable

### 3. Session-scoped locals via shared in-memory DB with key prefix

All sessions share a single `Database::in_memory()` for local variables. Each session is assigned a monotonic `u64` internal ID (from an `AtomicU64` counter). Local ops prepend this ID as a `Subscript::Number` to the key: `local.set(name: "TEMP", key: ["x"])` becomes `db.set(&local!("TEMP"), &key![session_n, "x"], val)`.

Session destruction kills the prefix: for each local name the session wrote to (tracked in a `HashSet<SmolStr>`), call `db.kill(&Name::local(name), &key![session_n])`.

The external token (UUID v4, returned to client) maps to the internal `u64` ID. The client never sees the internal ID; keys are prefixed on the way in and stripped on the way out.

**Why:** One shared `Database::in_memory()` avoids per-session overhead (no extra `BTree`, `TransactionManager`, page allocator per session). Cleanup is a single `kill` per used local name; no database to drop. The key-prefix scheme reuses the existing tree semantics (`order`, `data`, `collect`) with zero special casing.

**Why `u64` not UUID for internal prefix:** A `Subscript::Number(n)` is 8 bytes; a UUID string subscript is 36 bytes. The counter is monotonic and collision-free within a server lifetime.

**Alternative considered:** Per-session `Database::in_memory()`. Rejected; each instance allocates a full `BTree`, `TransactionManager`, and root map. The shared-DB approach scales to thousands of sessions with constant overhead.

### 4. Transaction management: `Arc<Transaction>` in a `DashMap`

The server holds transactions in a `DashMap<Id<Txn>, Entry>` where `Entry.txn` is `Arc<Transaction>`. On `txn.start`, a `TransactionBuilder` is configured and `.start().await` is called, yielding a `Transaction` wrapped in `Arc` and stored. On `global.*` ops, `Store::get` clones the `Arc` (cheap ref-count bump) and drops the `DashMap` shard lock before returning; callers hold only the `Arc` across `.await`, never a shard guard. On `txn.commit`/`txn.rollback`, the entry is removed from the map and `Arc::try_unwrap` extracts the owned `Transaction` for the consuming `.commit()`/`.rollback()` call. If `try_unwrap` fails (another operation holds an `Arc` clone), the server returns a `409 TxnBusy` error; this means the client issued a commit/rollback while a concurrent data op was still in flight.

**Why `Arc<Transaction>` instead of borrowing from the `DashMap`:** `DashMap::get_mut` returns a `RefMut` guard that holds a shard write-lock. Holding that guard across `.await` (the storage operation) blocks all unrelated transactions hashing to the same shard. With `Arc`, the shard lock is held only for the duration of the ownership check, timestamp update, and `Arc::clone`; the actual I/O runs lock-free.

**Why not `Clone` directly:** `Transaction` derives `Clone` and all fields are `Arc`-wrapped, so clones are cheap. However, `Transaction` has a `Drop` impl that aborts active transactions. A cloned `Transaction` dropped after a data op would set the shared `TransactionState` to `Aborted`, corrupting the live transaction. Using `ManuallyDrop` to suppress this would leak the clone's `Arc` ref counts (the fields are private to `rumps-storage`, so individual field destructors cannot be run separately). `Arc<Transaction>` avoids both problems: the ref count manages the lifecycle, and `Drop` runs exactly once when the last clone is released.

**Reaping:** A background `tokio` task runs periodically (e.g. every `timeout / 10`), iterating the transaction map and removing any entry whose last-use timestamp exceeds the idle timeout. After removal, `Arc::try_unwrap` attempts to extract the owned `Transaction` for explicit rollback. If a concurrent op is in flight (the `Arc` has other clones), the reaper skips the explicit rollback; `Transaction`'s `Drop` impl will handle cleanup when the last clone is released.

### 5. NDJSON streaming with no pagination

`collect` ops stream `application/x-ndjson` using `axum::body::Body::from_stream()`. The stream is produced by `Transaction::collect()` (or `Database::collect()` for locals), mapped to JSON lines. The `limit` parameter, if present, wraps the stream in `.take(limit)`.

**Why no pagination:** Pagination requires either server-side cursor state (memory pressure, reaping complexity) or client-side re-seeking (expensive for B-tree prefix scans). NDJSON streaming is universally supported and avoids both problems. Clients that disconnect can resume by re-issuing with an updated `start` bound.

### 6. Axum router structure

```
Router::new()
    .route("/health", get(health))
    .route("/status", get(status))
    .route("/rpc", post(rpc))
    .with_state(AppState { db, config, sessions, transactions })
```

Auth and session validation are handled via Axum extractors in handler signatures, not middleware layers. See sections 7 and the session-management spec.

**Dispatch pattern:** `rpc::Request` is a `#[serde(tag = "op")]` enum. Each variant carries its own typed fields. Invalid or unknown ops fail at deserialization. The Axum handler deserializes the request body into `rpc::Request` and calls `Request::dispatch`, which matches on `self` to dispatch to per-op handlers:

```rust
#[serde(tag = "op")]
enum Request {
    #[serde(rename = "session.start")]
    SessionStart,
    #[serde(rename = "session.end")]
    SessionEnd,
    #[serde(rename = "txn.start")]
    TxnStart {
        #[serde(rename = "timeout-ms")]
        timeout_ms: Option<u64>,
        isolation: Option<String>,
    },
    #[serde(rename = "txn.commit")]
    TxnCommit { txn: Uuid },
    #[serde(rename = "txn.rollback")]
    TxnRollback { txn: Uuid },
    #[serde(rename = "global.get")]
    GlobalGet { txn: Option<Uuid>, name: String, key: wire::Key },
    #[serde(rename = "global.set")]
    GlobalSet { txn: Uuid, name: String, key: wire::Key, value: wire::Value },
    // ... read ops (get, data, order, query, collect) take txn: Option<Uuid>;
    // write ops (set, increment, kill) require txn: Uuid
}
```

No string dispatch, no dynamic dispatch, no trait objects, no registry. The op set is small and fixed; serde handles both dispatch and field extraction in one step.

### 7. Auth as Axum extractor with pluggable validation

Auth is an Axum extractor (`impl FromRequestParts`) that produces a typed `Auth` value. Handlers that require authentication declare `Auth` in their parameter list. Handlers that do not need auth (e.g. `health`) simply omit the extractor; no bypass logic or path-matching is needed. `status` requires auth because it exposes operational details (session/transaction counts, storage metadata).

**Why not Tower middleware:** A Tower layer requires conditional application (changing the `Router` type), explicit bypass for unprotected routes, and a no-op passthrough variant. The extractor approach makes auth a typed value in the handler signature: present means required, absent means open. This is more type-driven and simpler.

**Pluggable validation:** The `Auth` extractor delegates to an `Arc<dyn auth::Validator>` stored in `AppState`. The `auth` module defines:

```rust
pub trait Validator: Send + Sync + 'static {
    fn validate(&self, parts: &Parts) -> Result<()>;
}

pub enum Method {
    None,
    Bearer(BearerSource),
}

pub enum BearerSource {
    /// Plaintext token; only for development/testing.
    UnsafeLiteral(String),
    /// Name of an environment variable holding the token.
    Env(String),
    /// Path to a file whose contents are the token (trimmed).
    File(PathBuf),
}
```

`Server::auth(v: impl Into<Arc<dyn auth::Validator>>)` accepts both built-in methods and custom validators through a single entry point. `TryFrom<auth::Method>` for `Arc<dyn auth::Validator>` resolves `Method::None` to a no-op validator (always succeeds; replaces the old `no_auth: bool`) and `Method::Bearer(source)` to a bearer token validator by calling `BearerSource::resolve()` to obtain the plaintext token. A blanket `From<T: Validator>` for `Arc<dyn Validator>` is blocked by orphan rules (`Arc` is not a fundamental type), so the `Validator` trait provides an associated function `Validator::custom(v: impl Validator) -> Arc<dyn Validator>` instead, letting library users wrap a custom validator (JWT, mTLS, etc.) for use with `Server::auth()` without reimplementing the router or server startup.

**Bearer source resolution:** `BearerSource` supports three token sources. `UnsafeLiteral(s)` uses `s` directly (for dev/testing only). `Env(var)` reads the named environment variable. `File(path)` reads the file contents and trims whitespace. `BearerSource::resolve(&self) -> Result<String>` is fallible; errors (missing env var, unreadable file) surface at server startup before binding. The resolved plaintext token is passed to `BearerValidator`; `BearerSource` is not retained after resolution. This keeps secrets out of config files and source code in production.

The `Auth` extractor's `FromRequestParts` impl simply calls `state.validator.validate(parts)`. The router type is unchanged regardless of auth scheme.

`main.rs` reads the config and constructs the appropriate `auth::Method`: if `--no-auth` is passed, `Method::None`; otherwise, it reads `config.auth` and constructs `Method::Bearer(source)` from the config's token source fields. If neither `--no-auth` nor a valid `[auth]` config is present, startup fails.

### 8. Server config

TOML config file for server settings: bind address, port, database path, session idle timeout, transaction idle timeout, auth method and parameters.

```toml
[server]
bind = "0.0.0.0"
port = 7700

[database]
path = "./data"

[session]
idle_timeout_secs = 300

[transaction]
idle_timeout_secs = 30

[auth]
method = "bearer"
# Exactly one of token, token_env, or token_file must be set:
token = "dev-only-secret"            # BearerSource::UnsafeLiteral (dev/testing only)
token_env = "RUMPS_AUTH_TOKEN"       # BearerSource::Env
token_file = "/run/secrets/rumps"    # BearerSource::File
```

`config::Auth::Bearer` deserializes all three fields as `Option`, then `Config::resolve()` validates that exactly one is present and constructs the corresponding `BearerSource`. If zero or more than one token source is set, resolution fails with a descriptive error at startup.

CLI args override config file values. `--no-auth` overrides `[auth]` section.

### 9. Rust client module (`client`)

A first-party Rust client in `rumps_server::client` provides an ergonomic API that mirrors the native `Database`/`Transaction` interface. The primary motivation for choosing HTTP was ease of writing clients; shipping a Rust client that exploits the wire types already in the crate is the natural complement.

**Why in-crate:** The client reuses `wire::Subscript`, `wire::Value`, `wire::Key`, and other serde types already defined in the server crate. A separate crate would either duplicate these types or require extracting them into a shared crate; keeping the client in `rumps_server` avoids both.

**Feature gating:** The client module and its dependencies (`reqwest`, `futures`) are behind a `client` cargo feature flag, off by default. Users who only embed the server or run the binary do not pull `reqwest`.

**HTTP client:** `reqwest` (async API). De-facto Rust HTTP client; supports streaming response bodies (needed for NDJSON `collect`) and integrates with `tokio`.

**Auth method:** The server supports pluggable auth (see section 7), so the client must not assume bearer tokens. `ClientBuilder::auth()` accepts `auth::Method` (the same enum the server uses). For the built-in cases (`Method::None`, `Method::Bearer(token)`), the client knows natively what to do (send no headers, or attach `Authorization: Bearer <token>`). For custom auth schemes, the same `.auth()` method accepts a custom `auth::Provider` via `From` impls, mirroring the server-side pattern:

```rust
#[cfg(feature = "client")]
pub trait Provider: Send + Sync + 'static {
    fn apply(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder;
}
```

This is the client-side dual of `auth::Validator`: the validator checks incoming requests on the server, the provider decorates outgoing requests on the client. `ClientBuilder::auth(v: impl Into<Arc<dyn auth::Provider>>)` accepts `auth::Method` (via `From<auth::Method>`) directly. Custom providers use `Provider::custom(v)` (same pattern as `Validator::custom`; blanket `From` blocked by orphan rules on `Arc`).

When `.auth()` is not called on the builder, the default is `Method::None`.

**Shared RPC handle:** `Client` and `RemoteTxn` share the same connection plumbing: an HTTP client, base URL, session token, and auth provider. Rather than duplicating these fields and the RPC send/receive logic, both types wrap a `pub(crate) struct RpcHandle` that owns the shared state and provides `rpc<T>(&self, body: &Request) -> Result<T>` (send + deserialize), `handle<T>(resp) -> Result<T>` (response parsing), and `spawn(&self, body: Request)` (background `tokio::spawn` for `Drop` cleanup). `RpcHandle` derives `Clone`; all fields are cheaply cloneable (`reqwest::Client` is `Arc`-wrapped internally, `Arc<dyn Provider>` is a ref-count bump, `Id` is `Copy`, and `base: String` is the only real allocation). `Client` holds `inner: RpcHandle`; `RemoteTxn` holds `inner: RpcHandle` + `txn: Id<Txn>`. When `Client` creates a `RemoteTxn` it clones its handle.

**Session auto-management:** `Client` owns a server session. `ClientBuilder::connect()` sends `session.start` and stores the token in the `RpcHandle`; `Client::close()` sends `session.end`. The `X-Session-Id` header is attached to every request automatically by `RpcHandle::rpc`. On `Drop`, if the session has not been explicitly closed, `RpcHandle::spawn` sends `session.end` as best-effort cleanup; the server's reaper handles the case where this fails.

**Transaction styles:** Two styles, mirroring the native API:

1. **CPS (closure-passing):** `client.transaction(|txn| async { ... }).await` sends `txn.start`, passes a `&RemoteTxn` to the closure, sends `txn.commit` on `Ok(T)`, sends `txn.rollback` on `Err`. This is the primary API.
2. **RAII (manual):** `client.start_txn().await` returns a `RemoteTxn` directly. The caller calls `.commit()` or `.rollback()` explicitly. If dropped without either, the `Drop` impl spawns a background `txn.rollback` via `RpcHandle::spawn`. This is for cases where the closure style doesn't fit (e.g. transactions spanning multiple method calls).

`client.build_transaction()` returns a `TxnBuilder` with `.timeout(ms)` and `.isolation(level)`, then either `.begin(|txn| async { ... })` (CPS) or `.start().await` (RAII).

**Convenience reads on `Client`:** The server accepts `txn` as optional on read-only `global.*` ops, mirroring the native API where `Database::get(...)`, `Database::query(...)`, etc. read via implicit snapshots without requiring a transaction. Convenience methods on `Client` (`.get()`, `.data()`, `.order()`, `.query()`, `.collect()`) send the RPC without a `txn` field, so no ephemeral transaction management is needed. `RemoteTxn` also exposes these same read methods, which include the transaction token for snapshot-consistent reads within that transaction.

**NDJSON streaming:** `RemoteTxn::collect()` and `Client::collect()` return a `futures::Stream` of `Result<(Key, Option<Value>)>`. The underlying `reqwest` response body is read as a byte stream; each newline-delimited JSON line is parsed into the typed tuple. Backpressure is handled by TCP flow control; the stream is lazy.

**Drop semantics:** Both `Client` and `RemoteTxn` may need async cleanup (`session.end`, `txn.rollback`). Since `Drop` cannot be async, both delegate to `RpcHandle::spawn` which uses `tokio::spawn` to fire-and-forget the cleanup RPC. This is best-effort; the server's reapers handle the failure case. Explicit `.close()` / `.commit()` / `.rollback()` are preferred and return `Result` for error visibility.

**Ownership:** `Client` is not `Clone`. It owns a single server session, and `Drop` sends `session.end`; shared ownership would require last-clone-closes semantics. Users who need shared access should wrap in `Arc` and manage the lifecycle explicitly. `RemoteTxn` is similarly not `Clone`; `commit()` and `rollback()` consume `self` by move, so the `Drop` impl only runs in the un-resolved case (neither was called).

## Risks / Trade-offs

**[Transaction holding across HTTP requests]** Transactions are held in server memory between requests. If a client starts a transaction and disappears, the transaction holds resources until reaped. Mitigation: Aggressive default timeout (30s), background reaper task.

**[NDJSON streaming and backpressure]** If a client reads slowly, the server buffers NDJSON lines. `axum`/`hyper` handle TCP backpressure at the transport level, but the stream producer (`collect`) may still allocate B-tree pages ahead of consumption. Mitigation: The existing `collect` implementation is lazy (cursor-based); it only fetches pages as the stream is consumed.

**[Type inference ambiguity at JSON boundaries]** `serde_json` represents both `42` and `42.0` as `Number`. The `is_i64()` / `is_f64()` methods on `serde_json::Number` are used to distinguish them, but some JSON producers may not preserve this distinction. Mitigation: Explicit tags (`$int`, `$float`) are always available as a fallback.

**[Single-threaded dispatch per request]** Each RPC request is handled in a single Tokio task. For `collect` streams this means one task per stream. This is fine for expected concurrency levels but could be a bottleneck under extreme load. Mitigation: Tokio's work-stealing scheduler distributes tasks across cores.

**[Fire-and-forget cleanup on Drop]** `Client::drop` and `RemoteTxn::drop` spawn background tasks to send `session.end` / `txn.rollback`. If the tokio runtime is shutting down, the spawn may fail silently, leaving the server to reap stale sessions/transactions. Mitigation: The server already has reaper tasks; the cleanup RPCs are an optimization, not a correctness requirement.

## Resolved Questions

- **`global.get` on missing key:** Returns `200` with `{"value": null}`. The Rust API returns `Ok(None)`, not `Err(KeyNotFound)`. `KeyNotFound` is an internal B-tree error mapped to `500`.
- **`local.list`:** Not supported. The Rust `Database::list_globals` only lists globals; locals are not enumerable at the database level.
- **`GET /status` response shape:** Returns `session-count`, `transaction-count`, and the subset of `DatabaseStats` fields useful for monitoring: `root-count`, `active-txns`, `dirty` (write/flush counts; persistent DBs only), `storage` (page count, file size; persistent DBs only), and `in-memory` (whether the DB is memory-only). B-tree stats (`btree` field from `DatabaseStats`) are only populated when `rumps-storage` is compiled with the `debug` feature, which adds a write lock on every insert/delete; this should not be enabled for production databases. The status endpoint omits the `btree` section entirely when the feature is off.
- **`GET /status` requires auth:** Unlike `/health`, `/status` exposes operational details and is gated behind the `Auth` extractor.
