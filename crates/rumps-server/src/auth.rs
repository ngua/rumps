//! Authentication extractor for Axum handlers.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::error::{Error, Result};
use crate::{config, AppState};

/// Pluggable authentication validator.
pub trait Validator: Send + Sync + 'static {
    /// Validates the incoming request parts, returning `Ok(())` on success.
    fn validate(&self, parts: &Parts) -> Result<()>;

    /// Wraps a custom [`Validator`] in an `Arc<dyn Validator>` for use with
    /// [`Server::auth`](crate::Server::auth).
    fn custom(v: impl Validator) -> Arc<dyn Validator>
    where
        Self: Sized,
    {
        Arc::new(v)
    }
}

/// Built-in authentication methods.
pub enum Method {
    /// No authentication; all requests are accepted.
    None,
    /// Bearer token authentication via the `Authorization` header.
    Bearer(String),
}

pub(crate) struct NoopValidator;

impl Validator for NoopValidator {
    fn validate(&self, _: &Parts) -> Result<()> {
        Ok(())
    }
}

pub(crate) struct BearerValidator(pub(crate) String);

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

        if bearer == self.0 {
            Ok(())
        } else {
            Err(Error::AuthInvalid)
        }
    }
}

impl From<Method> for Arc<dyn Validator> {
    fn from(m: Method) -> Self {
        match m {
            Method::None => Arc::new(NoopValidator),
            Method::Bearer(tok) => Arc::new(BearerValidator(tok)),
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
        if state.no_auth {
            Ok(Self)
        } else {
            match &state.config.auth {
                Some(config::Auth::Bearer { token }) => {
                    let hdr = parts
                        .headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .ok_or(Error::AuthRequired)?;

                    let bearer = hdr
                        .get(..7)
                        .filter(|s| {
                            s[..6].eq_ignore_ascii_case("Bearer")
                                && s[6..] == *" "
                        })
                        .and_then(|_| hdr.get(7..))
                        .map(str::trim)
                        .ok_or(Error::AuthRequired)?;

                    if bearer == token {
                        Ok(Self)
                    } else {
                        Err(Error::AuthInvalid)
                    }
                }
                None => Err(Error::Internal(
                    "auth not configured but no_auth is false".into(),
                )),
            }
        }
    }
}
