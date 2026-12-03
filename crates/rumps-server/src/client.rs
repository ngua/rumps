//! First-party HTTP client for the RUMPS server.
//!
//! Mirrors the native `Database`/`Transaction` API over HTTP RPC.
//! Requires the `client` feature flag.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::{mem, result};

use bytes::BytesMut;
use futures::{Stream, StreamExt, TryFutureExt};
use reqwest::StatusCode;
use rumps_types::{DataStatus, Increment, Key, Scan, Subscript, Value};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use thiserror::Error;

use crate::auth::{NoopProvider, Provider};
use crate::rpc::Request;
use crate::{response, wire, Id};

/// Client-side error covering transport, server, and deserialization failures.
#[derive(Debug, Error)]
pub enum Error {
    /// HTTP transport error from `reqwest`.
    #[error("transport error: {0}")]
    Transport(#[from] reqwest::Error),
    /// Server returned a structured error response.
    #[error("server error ({status}): {message}")]
    Server {
        /// HTTP status code.
        status: StatusCode,
        /// Error message from the `{"error": "..."}` body.
        message: String,
    },
    /// Failed to deserialize the server response.
    #[error("deserialization error: {0}")]
    Deserialization(reqwest::Error),
    /// Failed to parse an NDJSON line from a streaming response.
    #[error("parse error: {0}")]
    Parse(#[from] serde_json::Error),
}

impl Error {
    /// Returns the HTTP status code, if available.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Server { status, .. } => Some(*status),
            Self::Transport(e) => e.status(),
            Self::Deserialization(_) | Self::Parse(_) => None,
        }
    }

    /// Returns the server error message for `Server` errors, or a brief
    /// description for transport/deserialization errors.
    pub fn message(&self) -> &str {
        match self {
            Self::Server { message, .. } => message,
            Self::Transport(_) => "HTTP transport error",
            Self::Deserialization(_) | Self::Parse(_) => {
                "response deserialization failed"
            }
        }
    }
}

/// Convenience alias for `Result<T, client::Error>`.
pub type Result<T> = result::Result<T, Error>;

/// A boxed stream of `(Key, Option<Value>)` pairs from a `collect` operation.
pub type Entries =
    Pin<Box<dyn Stream<Item = Result<(Key, Option<Value>)>> + Send>>;

/// Shared RPC plumbing used by both [`Client`] and [`Txn`].
#[derive(Clone)]
pub(crate) struct RpcHandle {
    http: reqwest::Client,
    url: Arc<str>,
    session: Id<response::Session>,
    provider: Arc<dyn Provider>,
}

impl RpcHandle {
    pub(crate) async fn rpc<T: DeserializeOwned>(
        &self,
        body: &Request,
    ) -> Result<T> {
        self.send(body)
            .and_then(|r| r.json::<T>().map_err(Error::Deserialization))
            .await
    }

    async fn send(&self, body: &Request) -> Result<reqwest::Response> {
        Self::handle(
            self.provider
                .apply(
                    self.http
                        .post(&*self.url)
                        .json(body)
                        .header("X-Session-Id", self.session.to_string()),
                )
                .send()
                .await?,
        )
        .await
    }

    async fn handle(resp: reqwest::Response) -> Result<reqwest::Response> {
        if resp.status().is_success() {
            Ok(resp)
        } else {
            let status = resp.status();
            let body = resp
                .json::<ErrorBody>()
                .map_err(Error::Deserialization)
                .await?;
            Err(Error::Server {
                status,
                message: body.error,
            })
        }
    }

    pub(crate) fn ndjson(resp: reqwest::Response) -> Entries {
        type ByteStream = Pin<
            Box<dyn Stream<Item = result::Result<bytes::Bytes, Error>> + Send>,
        >;

        type Entry = (Key, Option<Value>);

        fn parse(line: &[u8]) -> Result<Entry> {
            let e: CollectEntry = serde_json::from_slice(line)?;
            Ok((Key::from(e.key), e.value.map(Value::from)))
        }

        fn take_line(buf: &mut BytesMut) -> Result<Option<Entry>> {
            buf.iter()
                .position(|&b| b == b'\n')
                .map(|pos| parse(&buf.split_to(pos + 1)[..pos]))
                .transpose()
        }

        let body: ByteStream =
            Box::pin(resp.bytes_stream().map(|r| r.map_err(Error::from)));

        Box::pin(futures::stream::try_unfold(
            (body, BytesMut::new()),
            |(mut body, mut buf): (ByteStream, BytesMut)| async move {
                if let Some(entry) = take_line(&mut buf)? {
                    Ok(Some((entry, (body, buf))))
                } else {
                    let mut found = None;
                    while let Some(chunk) = if found.is_none() {
                        body.next().await
                    } else {
                        None
                    } {
                        buf.extend_from_slice(&chunk?);
                        found = take_line(&mut buf)?;
                    }

                    match found {
                        Some(entry) => Ok(Some((entry, (body, buf)))),
                        None if buf.is_empty() => Ok(None),
                        None => {
                            parse(&buf.split()).map(|e| Some((e, (body, buf))))
                        }
                    }
                }
            },
        ))
    }

    fn spawn(&self, body: Request) {
        let http = self.http.clone();
        let url = Arc::clone(&self.url);
        let provider = Arc::clone(&self.provider);
        let session = self.session;

        tokio::spawn(async move {
            let req = provider.apply(
                http.post(&*url)
                    .json(&body)
                    .header("X-Session-Id", session.to_string()),
            );
            let _ = req.send().await;
        });
    }
}

/// First-party Rust HTTP client for the RUMPS server.
///
/// Owns a single server session. Not `Clone`; wrap in `Arc` for shared
/// access. On `Drop`, sends a best-effort `session.end` if not explicitly
/// closed.
pub struct Client {
    inner: RpcHandle,
}

impl Client {
    /// Shorthand for `Client::builder().url(url).connect().await`.
    pub async fn connect(url: &str) -> Result<Self> {
        ClientBuilder::new().url(url).connect().await
    }

    /// Returns a new [`ClientBuilder`].
    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    /// Executes a closure within a transaction (CPS-style).
    ///
    /// Sends `txn.start`, passes `&Txn` to `f`, commits on `Ok`,
    /// rolls back on `Err`. On panic, `Txn`'s `Drop` impl spawns
    /// a best-effort rollback.
    pub async fn transaction<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Txn) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.build_txn().begin(f).await
    }

    /// Returns a [`TxnBuilder`] for configuring a transaction.
    pub fn build_txn(&self) -> TxnBuilder<'_> {
        TxnBuilder {
            handle: &self.inner,
            timeout_ms: None,
            isolation: None,
        }
    }

    /// Starts a transaction and returns a [`Txn`] handle (RAII-style).
    ///
    /// Shorthand for `self.build_txn().start().await`.
    pub async fn txn(&self) -> Result<Txn> {
        self.build_txn().start().await
    }

    /// Reads a value from a global variable via implicit snapshot (no
    /// transaction required).
    pub async fn get(&self, name: &str, key: &Key) -> Result<Option<Value>> {
        let resp: ValueResp = self
            .inner
            .rpc(&Request::GlobalGet {
                txn: None,
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await?;
        Ok(resp.value.map(Value::from))
    }

    /// Returns the `data` status of a node via implicit snapshot.
    pub async fn data(&self, name: &str, key: &Key) -> Result<DataStatus> {
        let resp: DataResp = self
            .inner
            .rpc(&Request::GlobalData {
                txn: None,
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await?;
        Ok(DataStatus::from(resp.status))
    }

    /// Returns the next subscript at the given level after `after` (or the
    /// first if `after` is `None`) via implicit snapshot.
    pub async fn order(
        &self,
        name: &str,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        let resp: OrderResp = self
            .inner
            .rpc(&Request::GlobalOrder {
                txn: None,
                name: name.into(),
                prefix: wire::Key::from(prefix.clone()),
                after: after.cloned().map(wire::Subscript::from),
            })
            .await?;
        Ok(resp.next.map(Subscript::from))
    }

    /// Returns the next full key path after `after` (or the first if `after`
    /// is `None`) via implicit snapshot.
    pub async fn query(
        &self,
        name: &str,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        let resp: QueryResp = self
            .inner
            .rpc(&Request::GlobalQuery {
                txn: None,
                name: name.into(),
                after: after.cloned().map(wire::Key::from),
            })
            .await?;
        Ok(resp.next.map(Key::from))
    }

    /// Streams all entries matching `scan` from a global variable via
    /// implicit snapshot (no transaction required).
    pub async fn collect(
        &self,
        name: &str,
        scan: impl Into<Scan>,
        limit: Option<u64>,
    ) -> Result<Entries> {
        let scan = scan.into();
        let (start, start_exclusive) =
            wire::Key::from_bound(scan.bounds().start());
        let (end, exclusive) = wire::Key::from_bound(scan.bounds().end());
        let end_inclusive = !exclusive;
        let dir = Some(wire::Dir::from(scan.dir()));

        let resp = self
            .inner
            .send(&Request::GlobalCollect {
                txn: None,
                name: name.into(),
                start,
                end,
                start_exclusive,
                end_inclusive,
                dir,
                limit,
            })
            .await?;

        Ok(RpcHandle::ndjson(resp))
    }

    /// Returns a [`Locals`] handle for session-local variable operations.
    ///
    /// Cloning the underlying handle is very cheap (all fields are
    /// `Arc`-wrapped or `Copy`), so this can be called freely.
    pub fn locals(&self) -> Locals {
        Locals(self.inner.clone())
    }

    /// Lists all global variable names on the server.
    pub async fn list_globals(&self) -> Result<Vec<String>> {
        let resp: ListGlobalsResp =
            self.inner.rpc(&Request::GlobalList).await?;
        Ok(resp.globals)
    }

    /// Sends `session.end` and consumes the client.
    pub async fn close(self) -> Result<()> {
        let this = mem::ManuallyDrop::new(self);
        this.inner
            .rpc::<response::Ok>(&Request::SessionEnd)
            .await
            .map(|_| ())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.inner.spawn(Request::SessionEnd);
    }
}

/// Handle for session-local variable operations.
///
/// Obtained via [`Client::locals()`]. Wraps a cheaply-cloned [`RpcHandle`];
/// creating one is essentially free.
pub struct Locals(RpcHandle);

impl Locals {
    /// Reads a value from a session-local variable.
    pub async fn get(&self, name: &str, key: &Key) -> Result<Option<Value>> {
        let resp: ValueResp = self
            .0
            .rpc(&Request::LocalGet {
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await?;
        Ok(resp.value.map(Value::from))
    }

    /// Sets a value on a session-local variable.
    pub async fn set(&self, name: &str, key: &Key, val: Value) -> Result<()> {
        self.0
            .rpc::<response::Ok>(&Request::LocalSet {
                name: name.into(),
                key: wire::Key::from(key.clone()),
                value: wire::Value::from(val),
            })
            .await
            .map(|_| ())
    }

    /// Deletes a node (and its descendants) from a session-local variable.
    pub async fn kill(&self, name: &str, key: &Key) -> Result<()> {
        self.0
            .rpc::<response::Ok>(&Request::LocalKill {
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await
            .map(|_| ())
    }

    /// Atomically increments a session-local value and returns the new value.
    pub async fn increment(
        &self,
        name: &str,
        key: &Key,
        amt: Increment,
    ) -> Result<Value> {
        let resp: IncrResp = self
            .0
            .rpc(&Request::LocalIncrement {
                name: name.into(),
                key: wire::Key::from(key.clone()),
                amount: wire::Increment::from(amt),
            })
            .await?;
        Ok(Value::from(resp.value))
    }

    /// Returns the `data` status of a session-local node.
    pub async fn data(&self, name: &str, key: &Key) -> Result<DataStatus> {
        let resp: DataResp = self
            .0
            .rpc(&Request::LocalData {
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await?;
        Ok(DataStatus::from(resp.status))
    }

    /// Returns the next subscript at the given level after `after` (or the
    /// first if `after` is `None`) from a session-local variable.
    pub async fn order(
        &self,
        name: &str,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        let resp: OrderResp = self
            .0
            .rpc(&Request::LocalOrder {
                name: name.into(),
                prefix: wire::Key::from(prefix.clone()),
                after: after.cloned().map(wire::Subscript::from),
            })
            .await?;
        Ok(resp.next.map(Subscript::from))
    }

    /// Returns the next full key path after `after` (or the first if `after`
    /// is `None`) from a session-local variable.
    pub async fn query(
        &self,
        name: &str,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        let resp: QueryResp = self
            .0
            .rpc(&Request::LocalQuery {
                name: name.into(),
                after: after.cloned().map(wire::Key::from),
            })
            .await?;
        Ok(resp.next.map(Key::from))
    }

    /// Streams all entries matching `scan` from a session-local variable.
    pub async fn collect(
        &self,
        name: &str,
        scan: impl Into<Scan>,
        limit: Option<u64>,
    ) -> Result<Entries> {
        let scan = scan.into();
        let (start, start_exclusive) =
            wire::Key::from_bound(scan.bounds().start());
        let (end, exclusive) = wire::Key::from_bound(scan.bounds().end());
        let end_inclusive = !exclusive;
        let dir = Some(wire::Dir::from(scan.dir()));

        let resp = self
            .0
            .send(&Request::LocalCollect {
                name: name.into(),
                start,
                end,
                start_exclusive,
                end_inclusive,
                dir,
                limit,
            })
            .await?;

        Ok(RpcHandle::ndjson(resp))
    }
}

/// A remote transaction handle. Not `Clone`.
///
/// Consuming methods (`commit`, `rollback`) finalize the transaction.
/// If dropped without either, a background `txn.rollback` is spawned.
pub struct Txn {
    inner: RpcHandle,
    txn: Id<response::Txn>,
}

impl Txn {
    pub(crate) fn new(inner: RpcHandle, txn: Id<response::Txn>) -> Self {
        Self { inner, txn }
    }

    /// Commits the transaction and consumes the handle.
    pub async fn commit(self) -> Result<()> {
        let this = mem::ManuallyDrop::new(self);
        this.inner
            .rpc::<response::Ok>(&Request::TxnCommit { txn: this.txn })
            .await
            .map(|_| ())
    }

    /// Rolls back the transaction and consumes the handle.
    pub async fn rollback(self) -> Result<()> {
        let this = mem::ManuallyDrop::new(self);
        this.inner
            .rpc::<response::Ok>(&Request::TxnRollback { txn: this.txn })
            .await
            .map(|_| ())
    }

    /// Reads a value from a global variable within this transaction.
    pub async fn get(&self, name: &str, key: &Key) -> Result<Option<Value>> {
        let resp: ValueResp = self
            .inner
            .rpc(&Request::GlobalGet {
                txn: Some(self.txn),
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await?;
        Ok(resp.value.map(Value::from))
    }

    /// Sets a value on a global variable within this transaction.
    pub async fn set(&self, name: &str, key: &Key, val: Value) -> Result<()> {
        self.inner
            .rpc::<response::Ok>(&Request::GlobalSet {
                txn: self.txn,
                name: name.into(),
                key: wire::Key::from(key.clone()),
                value: wire::Value::from(val),
            })
            .await
            .map(|_| ())
    }

    /// Deletes a node (and its descendants) from a global variable.
    pub async fn kill(&self, name: &str, key: &Key) -> Result<()> {
        self.inner
            .rpc::<response::Ok>(&Request::GlobalKill {
                txn: self.txn,
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await
            .map(|_| ())
    }

    /// Atomically increments a value and returns the new value.
    pub async fn increment(
        &self,
        name: &str,
        key: &Key,
        amt: Increment,
    ) -> Result<Value> {
        let resp: IncrResp = self
            .inner
            .rpc(&Request::GlobalIncrement {
                txn: self.txn,
                name: name.into(),
                key: wire::Key::from(key.clone()),
                amount: wire::Increment::from(amt),
            })
            .await?;
        Ok(Value::from(resp.value))
    }

    /// Returns the `data` status of a node.
    pub async fn data(&self, name: &str, key: &Key) -> Result<DataStatus> {
        let resp: DataResp = self
            .inner
            .rpc(&Request::GlobalData {
                txn: Some(self.txn),
                name: name.into(),
                key: wire::Key::from(key.clone()),
            })
            .await?;
        Ok(DataStatus::from(resp.status))
    }

    /// Returns the next subscript at the given level after `after` (or the
    /// first if `after` is `None`).
    pub async fn order(
        &self,
        name: &str,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        let resp: OrderResp = self
            .inner
            .rpc(&Request::GlobalOrder {
                txn: Some(self.txn),
                name: name.into(),
                prefix: wire::Key::from(prefix.clone()),
                after: after.cloned().map(wire::Subscript::from),
            })
            .await?;
        Ok(resp.next.map(Subscript::from))
    }

    /// Returns the next full key path after `after` (or the first if `after`
    /// is `None`).
    pub async fn query(
        &self,
        name: &str,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        let resp: QueryResp = self
            .inner
            .rpc(&Request::GlobalQuery {
                txn: Some(self.txn),
                name: name.into(),
                after: after.cloned().map(wire::Key::from),
            })
            .await?;
        Ok(resp.next.map(Key::from))
    }

    /// Streams all entries matching `scan` from a global variable.
    ///
    /// Returns a lazy stream that parses NDJSON lines from the response
    /// body as they arrive. Backpressure is handled by TCP flow control.
    pub async fn collect(
        &self,
        name: &str,
        scan: impl Into<Scan>,
        limit: Option<u64>,
    ) -> Result<Entries> {
        let scan = scan.into();
        let (start, start_exclusive) =
            wire::Key::from_bound(scan.bounds().start());
        // `from_bound` returns exclusive; wire field is `end_inclusive`
        let (end, exclusive) = wire::Key::from_bound(scan.bounds().end());
        let end_inclusive = !exclusive;
        let dir = Some(wire::Dir::from(scan.dir()));

        let resp = self
            .inner
            .send(&Request::GlobalCollect {
                txn: Some(self.txn),
                name: name.into(),
                start,
                end,
                start_exclusive,
                end_inclusive,
                dir,
                limit,
            })
            .await?;

        Ok(RpcHandle::ndjson(resp))
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        self.inner.spawn(Request::TxnRollback { txn: self.txn });
    }
}

/// Builder for configuring and executing a remote transaction.
///
/// Obtained via [`Client::build_transaction()`]. Supports both CPS-style
/// ([`begin`](Self::begin)) and RAII-style ([`start`](Self::start))
/// transaction execution.
pub struct TxnBuilder<'a> {
    handle: &'a RpcHandle,
    timeout_ms: Option<u64>,
    isolation: Option<String>,
}

impl<'a> TxnBuilder<'a> {
    /// Sets the transaction timeout in milliseconds.
    pub fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    /// Sets the isolation level (e.g. `"snapshot"`).
    pub fn isolation(mut self, level: &str) -> Self {
        self.isolation = Some(level.to_owned());
        self
    }

    /// Executes a closure within the transaction (CPS-style).
    ///
    /// Sends `txn.start`, passes `&Txn` to `f`, commits on `Ok`,
    /// rolls back on `Err`. On panic, `Txn`'s `Drop` impl spawns
    /// a best-effort rollback.
    pub async fn begin<F, Fut, T>(self, f: F) -> Result<T>
    where
        F: FnOnce(&Txn) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let txn = self.start().await?;

        match f(&txn).await {
            Ok(val) => txn.commit().await.map(|()| val),
            Err(e) => {
                let _ = txn.rollback().await;
                Err(e)
            }
        }
    }

    /// Starts the transaction and returns a [`Txn`] handle (RAII-style).
    ///
    /// The caller must call [`Txn::commit()`] or
    /// [`Txn::rollback()`] explicitly. If dropped without either,
    /// a background rollback is spawned.
    pub async fn start(self) -> Result<Txn> {
        let resp: TxnResp = self
            .handle
            .rpc(&Request::TxnStart {
                timeout_ms: self.timeout_ms,
                isolation: self.isolation,
            })
            .await?;

        Ok(Txn::new(self.handle.clone(), resp.txn))
    }
}

/// Builder for [`Client`].
pub struct ClientBuilder {
    url: Option<String>,
    provider: Arc<dyn Provider>,
    timeout: Option<Duration>,
}

impl ClientBuilder {
    fn new() -> Self {
        Self {
            url: None,
            provider: Arc::new(NoopProvider),
            timeout: None,
        }
    }

    /// Sets the base URL of the RUMPS server.
    pub fn url(mut self, url: &str) -> Self {
        self.url = Some(url.trim_end_matches('/').to_owned());
        self
    }

    /// Sets the authentication provider.
    ///
    /// Accepts `Arc<dyn Provider>` directly (from `TryFrom<auth::Method>` or
    /// `Provider::custom()`). Default is no authentication.
    ///
    /// Note that this MUST match the [`Validator`](crate::auth::Validator)
    /// that is configured for the server.
    pub fn auth(mut self, v: impl Into<Arc<dyn Provider>>) -> Self {
        self.provider = v.into();
        self
    }

    /// Sets the HTTP request timeout.
    pub fn timeout(mut self, dur: Duration) -> Self {
        self.timeout = Some(dur);
        self
    }

    /// Connects to the server, sending `session.start` and storing the token.
    pub async fn connect(self) -> Result<Client> {
        let base = self.url.unwrap_or_else(|| "http://localhost:7700".into());
        let url: Arc<str> = format!("{base}/rpc").into();

        let mut bld = reqwest::Client::builder();

        if let Some(dur) = self.timeout {
            bld = bld.timeout(dur);
        }

        let http = bld.build()?;

        RpcHandle::handle(
            self.provider
                .apply(http.post(&*url).json(&Request::SessionStart))
                .send()
                .await?,
        )
        .await?
        .json::<SessionResp>()
        .map_err(Error::Deserialization)
        .await
        .map(|sess| Client {
            inner: RpcHandle {
                http,
                url,
                session: sess.id,
                provider: self.provider,
            },
        })
    }
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

#[derive(Deserialize)]
struct SessionResp {
    id: Id<response::Session>,
}

#[derive(Deserialize)]
struct TxnResp {
    txn: Id<response::Txn>,
}

#[derive(Deserialize)]
struct ValueResp {
    value: Option<wire::Value>,
}

#[derive(Deserialize)]
struct IncrResp {
    value: wire::Value,
}

#[derive(Deserialize)]
struct DataResp {
    status: wire::DataStatus,
}

#[derive(Deserialize)]
struct OrderResp {
    next: Option<wire::Subscript>,
}

#[derive(Deserialize)]
struct QueryResp {
    next: Option<wire::Key>,
}

#[derive(Deserialize)]
struct CollectEntry {
    key: wire::Key,
    value: Option<wire::Value>,
}

#[derive(Deserialize)]
struct ListGlobalsResp {
    globals: Vec<String>,
}
