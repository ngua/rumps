use std::{env, fs};

use axum::http::StatusCode;
use axum::http::request::Parts;
use serde_json::json;

use super::Harness;
use crate::auth::Validator as _;
use crate::{auth, error};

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
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("invalid authentication token")
    );
}

#[tokio::test]
async fn missing_auth_header_returns_401() {
    let h = Harness::with_auth(TOKEN).await;
    let (status, body) =
        h.rpc_auth(None, None, json!({"op": "session.start"})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("authentication required")
    );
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

struct ApiKeyValidator(String);

impl crate::auth::Validator for ApiKeyValidator {
    fn validate(&self, parts: &Parts) -> error::Result<()> {
        parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .filter(|v| *v == self.0)
            .map(|_| ())
            .ok_or(error::Error::AuthInvalid)
    }
}

#[tokio::test]
async fn custom_validator_accepts_valid_request() {
    let v = ApiKeyValidator::custom(ApiKeyValidator("my-key".into()));
    let h = Harness::with_validator(v).await;
    let (status, body) = h
        .rpc_auth(None, Some("my-key"), json!({"op": "session.start"}))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["id"].as_str().is_some());
}

#[tokio::test]
async fn custom_validator_rejects_invalid_request() {
    let v = ApiKeyValidator::custom(ApiKeyValidator("my-key".into()));
    let h = Harness::with_validator(v).await;
    let (status, _) = h
        .rpc_auth(None, Some("wrong"), json!({"op": "session.start"}))
        .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[test]
fn bearer_source_unsafe_literal_resolves() {
    let tok: String = auth::BearerSource::UnsafeLiteral("tok".into())
        .resolve()
        .unwrap()
        .into();
    assert_eq!(tok, "tok");
}

#[test]
fn bearer_source_env_set_resolves() {
    let var = "RUMPS_TEST_BEARER_SOURCE_SET";
    unsafe { env::set_var(var, "env-tok") };
    let tok: String = auth::BearerSource::Env(var.into())
        .resolve()
        .unwrap()
        .into();
    assert_eq!(tok, "env-tok");
    unsafe { env::remove_var(var) };
}

#[test]
fn bearer_source_env_unset_errors() {
    let var = "RUMPS_TEST_BEARER_SOURCE_UNSET";
    unsafe { env::remove_var(var) };
    let err = auth::BearerSource::Env(var.into()).resolve().unwrap_err();
    assert!(matches!(err, error::Error::AuthEnvMissing(_)));
}

#[test]
fn bearer_source_file_valid_resolves() {
    let path = env::temp_dir().join("rumps-test-bearer-source-valid");
    fs::write(&path, "  file-tok  \n").unwrap();
    let tok: String = auth::BearerSource::File(path.clone())
        .resolve()
        .unwrap()
        .into();
    assert_eq!(tok, "file-tok");
    fs::remove_file(path).unwrap();
}

#[test]
fn bearer_source_file_missing_errors() {
    let path = env::temp_dir().join("rumps-test-bearer-source-missing");
    let _ = fs::remove_file(&path);
    let err = auth::BearerSource::File(path).resolve().unwrap_err();
    assert!(matches!(err, error::Error::AuthFileRead(..)));
}
