use axum::body::Body;
use axum::http::{self, StatusCode};
use serde_json::json;
use tower::ServiceExt;
use uuid::Uuid;

use super::Harness;

fn assert_error_body(body: &serde_json::Value) {
    assert!(body.is_object());
    let obj = body.as_object().unwrap();
    assert_eq!(obj.len(), 1);
    assert!(obj.contains_key("error"));
    assert!(body["error"].is_string());
}

#[tokio::test]
async fn malformed_json_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h.rpc_raw(Some(&sid), "not json {{{").await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);
}

#[tokio::test]
async fn empty_body_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h.rpc_raw(Some(&sid), "").await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);
}

#[tokio::test]
async fn unknown_op_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) =
        h.rpc(Some(&sid), json!({"op": "nonexistent.op"})).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);
}

#[tokio::test]
async fn missing_op_field_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h
        .rpc(Some(&sid), json!({"name": "PATIENT", "key": [1]}))
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);
}

#[tokio::test]
async fn missing_required_field_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.set",
                "txn": tid,
                "name": "DATA",
                "key": [1],
            }),
        )
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn invalid_wire_type_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.set",
                "txn": tid,
                "name": "DATA",
                "key": [1],
                "value": {"$char": "ABC"},
            }),
        )
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn unknown_isolation_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "txn.start", "isolation": "serializable"}),
        )
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);
    assert!(body["error"].as_str().unwrap().contains("isolation"));
}

#[tokio::test]
async fn op_without_session_returns_401() {
    let h = Harness::new().await;
    let (status, body) = h
        .rpc(None, json!({"op": "local.get", "name": "X", "key": [1]}))
        .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_body(&body);
}

#[tokio::test]
async fn bogus_session_returns_401() {
    let h = Harness::new().await;
    let bogus = Uuid::new_v4().to_string();
    let (status, body) = h
        .rpc(
            Some(&bogus),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_body(&body);
}

#[tokio::test]
async fn ended_session_returns_401() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    h.rpc(Some(&sid), json!({"op": "session.end"})).await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error_body(&body);
}

#[tokio::test]
async fn bogus_txn_returns_410() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let bogus = Uuid::new_v4().to_string();

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.get",
                "txn": bogus,
                "name": "X",
                "key": [1],
            }),
        )
        .await;

    assert_eq!(status, StatusCode::GONE);
    assert_error_body(&body);
}

#[tokio::test]
async fn op_on_committed_txn_returns_410() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.get",
                "txn": tid,
                "name": "X",
                "key": [1],
            }),
        )
        .await;

    assert_eq!(status, StatusCode::GONE);
    assert_error_body(&body);
}

#[tokio::test]
async fn op_on_rolled_back_txn_returns_410() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.set",
                "txn": tid,
                "name": "X",
                "key": [1],
                "value": "v",
            }),
        )
        .await;

    assert_eq!(status, StatusCode::GONE);
    assert_error_body(&body);
}

#[tokio::test]
async fn wrong_session_txn_returns_410() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;
    let tid = h.start_txn(&s1).await;

    let (status, body) = h
        .rpc(
            Some(&s2),
            json!({
                "op": "global.get",
                "txn": tid,
                "name": "X",
                "key": [1],
            }),
        )
        .await;

    assert_eq!(status, StatusCode::GONE);
    assert_error_body(&body);

    h.rpc(Some(&s1), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn write_conflict_returns_409() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let t1 = h.start_txn(&sid).await;
    let t2 = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": t1,
            "name": "CONFLICT",
            "key": [1],
            "value": "from-t1",
        }),
    )
    .await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": t2,
            "name": "CONFLICT",
            "key": [1],
            "value": "from-t2",
        }),
    )
    .await;

    let (s1, _) = h
        .rpc(Some(&sid), json!({"op": "txn.commit", "txn": t1}))
        .await;
    assert_eq!(s1, StatusCode::OK);

    let (s2, body) = h
        .rpc(Some(&sid), json!({"op": "txn.commit", "txn": t2}))
        .await;
    assert_eq!(s2, StatusCode::CONFLICT);
    assert_error_body(&body);
}

#[tokio::test]
async fn global_set_missing_txn_field_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.set",
                "name": "DATA",
                "key": [1],
                "value": "v",
            }),
        )
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);
}

#[tokio::test]
async fn tag_type_mismatch_returns_400() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.set",
                "txn": tid,
                "name": "DATA",
                "key": [1],
                "value": {"$bool": 42},
            }),
        )
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error_body(&body);

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn double_commit_returns_410() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (s1, _) = h
        .rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;
    assert_eq!(s1, StatusCode::OK);

    let (s2, body) = h
        .rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;
    assert_eq!(s2, StatusCode::GONE);
    assert_error_body(&body);
}

#[tokio::test]
async fn error_body_contains_descriptive_message() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (_, body) = h.rpc(Some(&sid), json!({"op": "nonexistent.op"})).await;
    let msg = body["error"].as_str().unwrap();
    assert!(!msg.is_empty());

    let (_, body) = h.rpc(None, json!({"op": "txn.start"})).await;
    let msg = body["error"].as_str().unwrap();
    assert!(!msg.is_empty());
}

#[tokio::test]
async fn oversized_body_returns_413() {
    let h = Harness::with_body_limit(64).await;
    let big = "x".repeat(128);
    let req = http::Request::builder()
        .method(http::Method::POST)
        .uri("/rpc")
        .header("content-type", "application/json")
        .body(Body::from(big))
        .unwrap();
    let resp = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}
