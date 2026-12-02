//! Axum router and HTTP handlers.

use axum::extract::{DefaultBodyLimit, State};
use axum::routing::{get, post};
use axum::Json;
use bytes::Bytes;
use futures::TryFutureExt;
use tower_http::limit::RequestBodyLimitLayer;
use tracing::Instrument;
use uuid::Uuid;

use crate::auth::Auth;
use crate::error::{Error, Result};
use crate::rpc::Request;
use crate::session::Gate;
use crate::{response, status, AppState};

/// HTTP router for the RUMPS server.
pub(crate) struct Router;

impl Router {
    /// Builds the [`axum::Router`] with all routes wired to `state`.
    pub(crate) fn build(state: AppState) -> axum::Router {
        let limit = state.config.server.body_limit();

        axum::Router::new()
            .route("/health", get(Self::health))
            .route("/status", get(Self::status))
            .route("/rpc", post(Self::rpc))
            .layer(DefaultBodyLimit::disable())
            .layer(RequestBodyLimitLayer::new(limit))
            .with_state(state)
    }

    async fn health() -> Json<response::Health> {
        Json(response::Health::ok())
    }

    async fn status(
        State(state): State<AppState>,
        _: Auth,
    ) -> Json<status::Status> {
        let db_stats = state.db.debug().await;

        Json(status::Status::new(
            state.sessions.len(),
            state.txns.len(),
            db_stats,
        ))
    }

    async fn rpc(
        State(state): State<AppState>,
        _: Auth,
        gate: Gate,
        body: Bytes,
    ) -> Result<axum::response::Response> {
        let req = serde_json::from_slice::<Request>(&body)
            .map_err(|e| Error::BadRequest(e.to_string()))?;

        let span = tracing::info_span!(
            "rpc",
            req = %Uuid::new_v4(),
            op = req.name(),
            session = tracing::field::Empty,
            txn = tracing::field::Empty,
        );
        if let Some(s) = gate.0.as_ref() {
            span.record("session", tracing::field::display(s.id));
        }
        if let Some(t) = req.txn() {
            span.record("txn", tracing::field::display(t));
        }

        req.dispatch(&state, gate)
            .map_ok(|(resp, trace)| {
                if let Some(t) = trace {
                    t.emit();
                }
                axum::response::IntoResponse::into_response(resp)
            })
            .instrument(span)
            .await
    }
}
