//! Unified error type for the RUMPS server.

#![allow(missing_docs)]

use std::path::PathBuf;
use std::{io, net, result};

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use rumps_types::StorageError;
use thiserror::Error;

/// Unified error type for the RUMPS server.
#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to read config file `{0}`: {1}")]
    ConfigIo(PathBuf, io::Error),
    #[error("failed to parse config: {0}")]
    ConfigParse(#[from] toml::de::Error),
    #[error("auth must be configured or `--no-auth` must be passed")]
    NoAuth,
    #[error("authentication token env var `{0}` is not set")]
    AuthEnvMissing(String),
    #[error("failed to read authentication token file `{0}`: {1}")]
    AuthFileRead(PathBuf, io::Error),
    #[error("bearer auth requires a token source (`token`, `env`, or `file`)")]
    AuthSourceMissing,
    #[error(
        "bearer auth requires exactly one token source; multiple were set"
    )]
    AuthSourceAmbiguous,
    #[error("{0}")]
    BadRequest(String),
    #[error("authentication required")]
    AuthRequired,
    #[error("invalid authentication token")]
    AuthInvalid,
    #[error("session token required")]
    SessionRequired,
    #[error("session expired or not found")]
    SessionExpired,
    #[error("transaction required for write operations")]
    TxnRequired,
    #[error("transaction not found or expired")]
    TxnNotFound,
    #[error("transaction is busy (concurrent operation in flight)")]
    TxnBusy,
    #[error("{0}")]
    Storage(#[from] rumps_storage::Error),
    #[error("response serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("client disconnected")]
    ClientDisconnected,
    #[error("invalid bind address: {0}")]
    AddrParse(#[from] net::AddrParseError),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("internal error: {0}")]
    Internal(String),
}

impl IntoResponse for Error {
    fn into_response(self) -> axum::response::Response {
        let (status, msg) = match &self {
            Self::BadRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            Self::AuthRequired | Self::AuthInvalid => {
                (StatusCode::UNAUTHORIZED, self.to_string())
            }
            Self::SessionRequired => {
                (StatusCode::UNAUTHORIZED, self.to_string())
            }
            Self::SessionExpired => (StatusCode::GONE, self.to_string()),
            Self::TxnRequired => (StatusCode::FORBIDDEN, self.to_string()),
            Self::TxnNotFound => (StatusCode::GONE, self.to_string()),
            Self::TxnBusy => (StatusCode::CONFLICT, self.to_string()),
            Self::Storage(ref inner) => {
                let rumps_storage::Error::Storage(ref se) = *inner;
                let status = match se {
                    StorageError::WriteConflict { .. } => StatusCode::CONFLICT,
                    StorageError::TransactionNotActive { .. } => {
                        StatusCode::GONE
                    }
                    StorageError::TransactionTimeout { .. } => {
                        StatusCode::REQUEST_TIMEOUT
                    }
                    StorageError::GlobalRequiresTransaction
                    | StorageError::WrongValueType { .. }
                    | StorageError::InvalidOperation(_)
                    | StorageError::InvalidConfiguration(_)
                    | StorageError::IntegerOverflow { .. }
                    | StorageError::FloatConversion { .. } => {
                        StatusCode::BAD_REQUEST
                    }
                    StorageError::TooManyConcurrentTransactions { .. } => {
                        StatusCode::TOO_MANY_REQUESTS
                    }
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                };
                (status, self.to_string())
            }
            Self::Serialization(_)
            | Self::ClientDisconnected
            | Self::ConfigIo(..)
            | Self::ConfigParse(_)
            | Self::NoAuth
            | Self::AuthEnvMissing(_)
            | Self::AuthFileRead(..)
            | Self::AuthSourceMissing
            | Self::AuthSourceAmbiguous
            | Self::AddrParse(_)
            | Self::Io(_)
            | Self::Internal(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
            }
        };

        (status, Json(serde_json::json!({"error": msg}))).into_response()
    }
}

impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Self::Storage(e.into())
    }
}

/// Convenience alias for `Result<T, Error>`.
pub type Result<T> = result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use rumps_types::{Key, Name, StorageError};

    use super::Error;

    async fn status_and_body(err: Error) -> (StatusCode, serde_json::Value) {
        let resp = err.into_response();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, body)
    }

    fn storage(se: StorageError) -> Error {
        Error::from(se)
    }

    #[tokio::test]
    async fn bad_request_is_400() {
        let (s, b) = status_and_body(Error::BadRequest("oops".into())).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert_eq!(b["error"], "oops");
    }

    #[tokio::test]
    async fn auth_required_is_401() {
        let (s, b) = status_and_body(Error::AuthRequired).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert!(b["error"].as_str().unwrap().contains("authentication"));
    }

    #[tokio::test]
    async fn auth_invalid_is_401() {
        let (s, _) = status_and_body(Error::AuthInvalid).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn session_required_is_401() {
        let (s, _) = status_and_body(Error::SessionRequired).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn session_expired_is_410() {
        let (s, _) = status_and_body(Error::SessionExpired).await;
        assert_eq!(s, StatusCode::GONE);
    }

    #[tokio::test]
    async fn txn_required_is_403() {
        let (s, _) = status_and_body(Error::TxnRequired).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn txn_not_found_is_410() {
        let (s, _) = status_and_body(Error::TxnNotFound).await;
        assert_eq!(s, StatusCode::GONE);
    }

    #[tokio::test]
    async fn txn_busy_is_409() {
        let (s, _) = status_and_body(Error::TxnBusy).await;
        assert_eq!(s, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn write_conflict_is_409() {
        let (s, _) = status_and_body(storage(StorageError::WriteConflict {
            txn_id: 1,
            name: Name::global("X"),
            key: Key::default(),
        }))
        .await;
        assert_eq!(s, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn txn_not_active_is_410() {
        let (s, _) =
            status_and_body(storage(StorageError::TransactionNotActive {
                id: 1,
                state: "committed".into(),
            }))
            .await;
        assert_eq!(s, StatusCode::GONE);
    }

    #[tokio::test]
    async fn txn_timeout_is_408() {
        let (s, _) =
            status_and_body(storage(StorageError::TransactionTimeout {
                ms: 5000,
            }))
            .await;
        assert_eq!(s, StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn global_requires_txn_is_400() {
        let (s, _) =
            status_and_body(storage(StorageError::GlobalRequiresTransaction))
                .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn wrong_value_type_is_400() {
        let (s, _) = status_and_body(storage(StorageError::WrongValueType {
            expected: "Integer",
            actual: "String".into(),
        }))
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn integer_overflow_is_400() {
        let (s, _) = status_and_body(storage(StorageError::IntegerOverflow {
            value: i64::MAX,
            target: "i32",
        }))
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn float_conversion_is_400() {
        let (s, _) = status_and_body(storage(StorageError::FloatConversion {
            value: f64::NAN,
            target: "i64",
        }))
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn too_many_txns_is_429() {
        let (s, _) = status_and_body(storage(
            StorageError::TooManyConcurrentTransactions { limit: 100 },
        ))
        .await;
        assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn key_not_found_is_500() {
        let (s, _) =
            status_and_body(storage(StorageError::KeyNotFound("k".into())))
                .await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn internal_error_is_500() {
        let (s, b) = status_and_body(Error::Internal("boom".into())).await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(b["error"], "internal error: boom");
    }

    #[tokio::test]
    async fn body_has_error_field() {
        let (_, b) =
            status_and_body(Error::BadRequest("test msg".into())).await;
        assert!(b.is_object());
        assert!(b.get("error").is_some());
        assert_eq!(b.as_object().unwrap().len(), 1);
    }
}
