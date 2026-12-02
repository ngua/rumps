//! First-party HTTP client for the RUMPS server.
//!
//! Mirrors the native `Database`/`Transaction` API over HTTP RPC.
//! Requires the `client` feature flag.

use std::sync::Arc;
use std::time::Duration;
use std::{mem, result};

use futures::TryFutureExt;
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use thiserror::Error;

use crate::auth::{NoopProvider, Provider};
use crate::rpc::Request;
use crate::{response, Id};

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
}

impl Error {
    /// Returns the HTTP status code, if available.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Server { status, .. } => Some(*status),
            Self::Transport(e) => e.status(),
            Self::Deserialization(_) => None,
        }
    }

    /// Returns the server error message for `Server` errors, or a brief
    /// description for transport/deserialization errors.
    pub fn message(&self) -> &str {
        match self {
            Self::Server { message, .. } => message,
            Self::Transport(_) => "HTTP transport error",
            Self::Deserialization(_) => "response deserialization failed",
        }
    }
}

/// Convenience alias for `Result<T, client::Error>`.
pub type Result<T> = result::Result<T, Error>;

/// First-party Rust HTTP client for the RUMPS server.
///
/// Owns a single server session. Not `Clone`; wrap in `Arc` for shared
/// access. On `Drop`, sends a best-effort `session.end` if not explicitly
/// closed.
pub struct Client {
    http: reqwest::Client,
    base: String,
    session: Id<response::Session>,
    provider: Arc<dyn Provider>,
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

    pub(crate) async fn rpc<T: DeserializeOwned>(
        &self,
        body: &Request,
    ) -> Result<T> {
        let url = format!("{}/rpc", self.base);

        self.provider
            .apply(
                self.http
                    .post(&url)
                    .json(body)
                    .header("X-Session-Id", self.session.to_string()),
            )
            .send()
            .map_err(Error::from)
            .and_then(Self::handle)
            .await
    }

    /// Sends `session.end` and consumes the client.
    pub async fn close(self) -> Result<()> {
        // Suppress `Drop`'s background cleanup after explicit close
        let this = mem::ManuallyDrop::new(self);

        let url = format!("{}/rpc", this.base);

        this.provider
            .apply(
                this.http
                    .post(&url)
                    .json(&Request::SessionEnd)
                    .header("X-Session-Id", this.session.to_string()),
            )
            .send()
            .map_err(Error::from)
            .and_then(Self::handle::<response::Ok>)
            .await
            .map(|_| ())
    }

    async fn handle<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
        let status = resp.status();

        if status.is_success() {
            resp.json::<T>().map_err(Error::Deserialization).await
        } else {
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
}

impl Drop for Client {
    fn drop(&mut self) {
        let http = self.http.clone();
        let url = format!("{}/rpc", self.base);
        let provider = Arc::clone(&self.provider);
        let session = self.session;

        tokio::spawn(async move {
            let req = provider.apply(
                http.post(&url)
                    .json(&Request::SessionEnd)
                    .header("X-Session-Id", session.to_string()),
            );
            let _ = req.send().await;
        });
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

        let mut bld = reqwest::Client::builder();

        if let Some(dur) = self.timeout {
            bld = bld.timeout(dur);
        }

        let http = bld.build()?;

        let url = format!("{base}/rpc");

        self.provider
            .apply(http.post(&url).json(&Request::SessionStart))
            .send()
            .map_err(Error::from)
            .and_then(Client::handle::<SessionResp>)
            .await
            .map(|sess| Client {
                http,
                base,
                session: sess.id,
                provider: self.provider,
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
