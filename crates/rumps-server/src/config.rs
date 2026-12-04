//! TOML-based server configuration.

#![allow(missing_docs)]

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::auth;
use crate::error::{Error, Result};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub database: Database,
    #[serde(default)]
    pub session: Session,
    #[serde(default)]
    pub transaction: Transaction,
    pub auth: Option<Auth>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Server {
    pub bind: String,
    pub port: u16,
    pub body_limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Database {
    pub path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Session {
    pub idle_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Transaction {
    pub idle_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "method")]
pub enum Auth {
    #[serde(rename = "bearer")]
    Bearer {
        token: Option<String>,
        env: Option<String>,
        file: Option<PathBuf>,
    },
}

impl Auth {
    /// Validates that exactly one token source is set and constructs the
    /// corresponding [`auth::BearerSource`].
    pub fn resolve(self) -> Result<auth::BearerSource> {
        let Self::Bearer { token, env, file } = self;
        match (token, env, file) {
            (Some(t), None, None) => Ok(auth::BearerSource::UnsafeLiteral(t)),
            (None, Some(e), None) => Ok(auth::BearerSource::Env(e)),
            (None, None, Some(f)) => Ok(auth::BearerSource::File(f)),
            (None, None, None) => Err(Error::AuthSourceMissing),
            _ => Err(Error::AuthSourceAmbiguous),
        }
    }
}

impl Server {
    const DEFAULT_BODY_LIMIT: usize = 1_048_576;

    pub fn body_limit(&self) -> usize {
        self.body_limit.unwrap_or(Self::DEFAULT_BODY_LIMIT)
    }
}

impl Config {
    pub fn from_file(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path)
            .map_err(|e| Error::ConfigIo(path.to_path_buf(), e))?;
        toml::from_str(&contents).map_err(Error::ConfigParse)
    }
}

impl Default for Server {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0".into(),
            port: 7700,
            body_limit: None,
        }
    }
}

impl Default for Database {
    fn default() -> Self {
        Self {
            path: PathBuf::from("./data"),
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 300,
        }
    }
}

impl Default for Transaction {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 30,
        }
    }
}
