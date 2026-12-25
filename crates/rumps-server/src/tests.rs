mod auth;
#[cfg(feature = "client")]
mod client;
mod error;
mod local;
mod session;
mod transaction;

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{self, Request, StatusCode};
use tower::ServiceExt;

use crate::AppState;
use crate::auth::{BearerSource, Method, Validator};
use crate::config::Config;

struct Harness {
    state: AppState,
    router: axum::Router,
}

impl Harness {
    async fn new() -> Self {
        let validator: Arc<dyn Validator> = Method::None.try_into().unwrap();
        let state = AppState {
            db: rumps_storage::Database::in_memory().await.unwrap(),
            config: Config::default(),
            sessions: Arc::new(crate::session::Manager::new().await.unwrap()),
            txns: Arc::new(crate::transaction::Store::new()),
            validator,
        };
        let router = state.clone().into_router();
        Self { state, router }
    }

    async fn with_body_limit(limit: usize) -> Self {
        let validator: Arc<dyn Validator> = Method::None.try_into().unwrap();
        let state = AppState {
            db: rumps_storage::Database::in_memory().await.unwrap(),
            config: Config {
                server: crate::config::Server {
                    body_limit: Some(limit),
                    ..crate::config::Server::default()
                },
                ..Config::default()
            },
            sessions: Arc::new(crate::session::Manager::new().await.unwrap()),
            txns: Arc::new(crate::transaction::Store::new()),
            validator,
        };
        let router = state.clone().into_router();
        Self { state, router }
    }

    async fn with_auth(tok: &str) -> Self {
        let src = BearerSource::UnsafeLiteral(tok.to_owned());
        let validator: Arc<dyn Validator> =
            Method::Bearer(src).try_into().unwrap();
        let state = AppState {
            db: rumps_storage::Database::in_memory().await.unwrap(),
            config: Config::default(),
            sessions: Arc::new(crate::session::Manager::new().await.unwrap()),
            txns: Arc::new(crate::transaction::Store::new()),
            validator,
        };
        let router = state.clone().into_router();
        Self { state, router }
    }

    async fn with_validator(v: Arc<dyn Validator>) -> Self {
        let state = AppState {
            db: rumps_storage::Database::in_memory().await.unwrap(),
            config: Config::default(),
            sessions: Arc::new(crate::session::Manager::new().await.unwrap()),
            txns: Arc::new(crate::transaction::Store::new()),
            validator: v,
        };
        let router = state.clone().into_router();
        Self { state, router }
    }

    async fn rpc(
        &self,
        session: Option<&str>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(http::Method::POST)
            .uri("/rpc")
            .header("content-type", "application/json");

        if let Some(sid) = session {
            req = req.header("x-session-id", sid);
        }

        let req = req.body(Body::from(body.to_string())).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    async fn rpc_raw(
        &self,
        session: Option<&str>,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(http::Method::POST)
            .uri("/rpc")
            .header("content-type", "application/json");

        if let Some(sid) = session {
            req = req.header("x-session-id", sid);
        }

        let req = req.body(Body::from(body.to_owned())).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let json =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::json!({}));
        (status, json)
    }

    async fn rpc_auth(
        &self,
        session: Option<&str>,
        auth: Option<&str>,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(http::Method::POST)
            .uri("/rpc")
            .header("content-type", "application/json");

        if let Some(sid) = session {
            req = req.header("x-session-id", sid);
        }
        if let Some(a) = auth {
            req = req.header("authorization", a);
        }

        let req = req.body(Body::from(body.to_string())).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    async fn get(
        &self,
        uri: &str,
        auth: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().method(http::Method::GET).uri(uri);

        if let Some(a) = auth {
            req = req.header("authorization", a);
        }

        let req = req.body(Body::empty()).unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    }

    async fn start_session(&self) -> String {
        let (status, body) = self
            .rpc(None, serde_json::json!({"op": "session.start"}))
            .await;
        assert_eq!(status, StatusCode::OK);
        body["id"].as_str().unwrap().to_owned()
    }

    async fn start_txn(&self, sid: &str) -> String {
        let (status, body) = self
            .rpc(Some(sid), serde_json::json!({"op": "txn.start"}))
            .await;
        assert_eq!(status, StatusCode::OK);
        body["txn"].as_str().unwrap().to_owned()
    }
}
