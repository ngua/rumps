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
