//! Authentication extractor for Axum handlers.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::error::{Error, Result};
use crate::{config, AppState};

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
                        .get(..6)
                        .filter(|s| s.eq_ignore_ascii_case("Bearer"))
                        .and_then(|_| hdr.get(6..))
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
