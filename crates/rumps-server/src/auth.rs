//! Authentication extractor for Axum handlers.

use std::path::PathBuf;
use std::sync::Arc;
use std::{env, fs};

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::error::{Error, Result};
use crate::AppState;

/// Pluggable authentication validator.
pub trait Validator: Send + Sync + 'static {
    /// Validates the incoming request parts, returning `Ok(())` on success.
    fn validate(&self, parts: &Parts) -> Result<()>;

    /// Returns `true` if this validator accepts all requests unconditionally.
    fn is_noop(&self) -> bool {
        false
    }

    /// Wraps a custom [`Validator`] in an `Arc<dyn Validator>` for use with
    /// [`Server::auth`](crate::Server::auth).
    fn custom(v: impl Validator) -> Arc<dyn Validator>
    where
        Self: Sized,
    {
        Arc::new(v)
    }
}

/// Resolved bearer token.
#[derive(Debug)]
pub struct BearerToken(String);

impl From<String> for BearerToken {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<BearerToken> for String {
    fn from(t: BearerToken) -> Self {
        t.0
    }
}

/// Source for a bearer authentication token.
pub enum BearerSource {
    /// Plaintext token; only for development/testing.
    UnsafeLiteral(String),
    /// Name of an environment variable holding the token.
    Env(String),
    /// Path to a file whose contents are the token (trimmed).
    File(PathBuf),
}

impl BearerSource {
    /// Resolves the token from the configured source.
    pub fn resolve(self) -> Result<BearerToken> {
        match self {
            Self::UnsafeLiteral(s) => Ok(BearerToken(s)),
            Self::Env(var) => env::var(&var)
                .map(BearerToken)
                .map_err(|_| Error::AuthEnvMissing(var)),
            Self::File(path) => fs::read_to_string(&path)
                .map(|s| BearerToken(s.trim().to_owned()))
                .map_err(|e| Error::AuthFileRead(path, e)),
        }
    }
}

/// Built-in authentication methods.
pub enum Method {
    /// No authentication; all requests are accepted.
    None,
    /// Bearer token authentication via the `Authorization` header.
    Bearer(BearerSource),
}

pub(crate) struct NoopValidator;

impl Validator for NoopValidator {
    fn validate(&self, _: &Parts) -> Result<()> {
        Ok(())
    }

    fn is_noop(&self) -> bool {
        true
    }
}

pub(crate) struct BearerValidator(BearerToken);

impl BearerValidator {
    pub(crate) fn new(tok: BearerToken) -> Self {
        Self(tok)
    }
}

impl Validator for BearerValidator {
    fn validate(&self, parts: &Parts) -> Result<()> {
        let hdr = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .ok_or(Error::AuthRequired)?;

        let bearer = hdr
            .get(..7)
            .filter(|s| s[..6].eq_ignore_ascii_case("Bearer") && s[6..] == *" ")
            .and_then(|_| hdr.get(7..))
            .map(str::trim)
            .ok_or(Error::AuthRequired)?;

        if bearer == self.0 .0 {
            Ok(())
        } else {
            Err(Error::AuthInvalid)
        }
    }
}

impl TryFrom<Method> for Arc<dyn Validator> {
    type Error = Error;

    fn try_from(m: Method) -> Result<Self> {
        match m {
            Method::None => Ok(Arc::new(NoopValidator)),
            Method::Bearer(src) => src
                .resolve()
                .map(|tok| Arc::new(BearerValidator::new(tok)) as Self),
        }
    }
}

/// Typed authentication context extracted from the request.
///
/// Handlers that require authentication declare this in their parameter list;
/// handlers that do not (e.g. `health`, `status`) simply omit it.
pub(crate) struct Auth;

impl FromRequestParts<AppState> for Auth {
    type Rejection = Error;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self> {
        state.validator.validate(parts)?;
        Ok(Self)
    }
}

#[cfg(feature = "client")]
pub(crate) use provider::NoopProvider;
#[cfg(feature = "client")]
pub use provider::Provider;

#[cfg(feature = "client")]
mod provider {
    use std::sync::Arc;

    use super::{Error, Method, Result};

    /// Client-side authentication provider that decorates outgoing requests.
    ///
    /// This is the client-side dual of [`super::Validator`]: the validator
    /// checks incoming requests on the server, the provider decorates
    /// outgoing requests on the client.
    pub trait Provider: Send + Sync + 'static {
        /// Applies authentication to an outgoing request.
        fn apply(
            &self,
            req: reqwest::RequestBuilder,
        ) -> reqwest::RequestBuilder;

        /// Wraps a custom [`Provider`] in an `Arc<dyn Provider>` for use
        /// with [`ClientBuilder::auth`](crate::client::ClientBuilder::auth).
        fn custom(v: impl Provider) -> Arc<dyn Provider>
        where
            Self: Sized,
        {
            Arc::new(v)
        }
    }

    pub(crate) struct NoopProvider;

    impl Provider for NoopProvider {
        fn apply(
            &self,
            req: reqwest::RequestBuilder,
        ) -> reqwest::RequestBuilder {
            req
        }
    }

    pub(crate) struct BearerProvider(String);

    impl Provider for BearerProvider {
        fn apply(
            &self,
            req: reqwest::RequestBuilder,
        ) -> reqwest::RequestBuilder {
            req.bearer_auth(&self.0)
        }
    }

    impl TryFrom<Method> for Arc<dyn Provider> {
        type Error = Error;

        fn try_from(m: Method) -> Result<Self> {
            match m {
                Method::None => Ok(Arc::new(NoopProvider)),
                Method::Bearer(src) => src.resolve().map(|tok| {
                    Arc::new(BearerProvider(String::from(tok))) as Self
                }),
            }
        }
    }
}
