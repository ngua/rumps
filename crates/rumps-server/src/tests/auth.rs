use axum::http::StatusCode;
use serde_json::json;

use super::Harness;

const TOKEN: &str = "test-secret-token";

fn bearer(tok: &str) -> String {
    format!("Bearer {tok}")
}

#[tokio::test]
async fn valid_token_allows_rpc() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) = h
        .rpc_auth(None, Some(&bearer(TOKEN)), json!({"op": "session.start"}))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["id"].as_str().is_some());
}

#[tokio::test]
async fn invalid_token_returns_401() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) = h
        .rpc_auth(
            None,
            Some(&bearer("wrong-token")),
            json!({"op": "session.start"}),
        )
        .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("invalid authentication token"));
}

#[tokio::test]
async fn missing_auth_header_returns_401() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) =
        h.rpc_auth(None, None, json!({"op": "session.start"})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("authentication required"));
}

#[tokio::test]
async fn malformed_auth_header_returns_401() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) = h
        .rpc_auth(
            None,
            Some("NotBearer token"),
            json!({"op": "session.start"}),
        )
        .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body["error"].as_str().is_some());
}

#[tokio::test]
async fn health_bypasses_auth() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) = h.get("/health", None).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
}

#[tokio::test]
async fn status_without_auth_returns_401() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) = h.get("/status", None).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body["error"].as_str().is_some());
}

#[tokio::test]
async fn status_with_valid_token() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) = h.get("/status", Some(&bearer(TOKEN))).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["session-count"].is_number());
    assert!(body["transaction-count"].is_number());
}

#[tokio::test]
async fn status_with_invalid_token_returns_401() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, _) = h.get("/status", Some(&bearer("wrong"))).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn authenticated_session_lifecycle() {
    let h = Harness::with_auth(TOKEN).await;
    let auth = bearer(TOKEN);

    let (status, body) = h
        .rpc_auth(None, Some(&auth), json!({"op": "session.start"}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let sid = body["id"].as_str().unwrap().to_owned();

    let (status, _) = h
        .rpc_auth(
            Some(&sid),
            Some(&auth),
            json!({"op": "local.set", "name": "X", "key": [1], "value": "v"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = h
        .rpc_auth(
            Some(&sid),
            Some(&auth),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!("v"));

    let (status, _) = h
        .rpc_auth(Some(&sid), Some(&auth), json!({"op": "session.end"}))
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn no_auth_mode_rpc_without_header() {
    let h = Harness::new().await;
    let (status, body) =
        h.rpc_auth(None, None, json!({"op": "session.start"})).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["id"].as_str().is_some());
}

#[tokio::test]
async fn no_auth_mode_status_accessible() {
    let h = Harness::new().await;
    let (status, body) = h.get("/status", None).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["session-count"].is_number());
}

#[tokio::test]
async fn no_auth_mode_ignores_bad_token() {
    let h = Harness::new().await;
    let (status, body) = h
        .rpc_auth(
            None,
            Some(&bearer("garbage")),
            json!({"op": "session.start"}),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["id"].as_str().is_some());
}

#[tokio::test]
async fn bearer_prefix_case_insensitive() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) = h
        .rpc_auth(
            None,
            Some(&format!("bEaReR {TOKEN}")),
            json!({"op": "session.start"}),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["id"].as_str().is_some());
}

#[tokio::test]
async fn empty_bearer_value_returns_401() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, _) = h
        .rpc_auth(None, Some("Bearer "), json!({"op": "session.start"}))
        .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
