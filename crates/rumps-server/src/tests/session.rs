use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

use super::Harness;

#[tokio::test]
async fn start_returns_session_id() {
    let h = Harness::new().await;
    let (status, body) = h.rpc(None, json!({"op": "session.start"})).await;

    assert_eq!(status, StatusCode::OK);
    let id = body["id"].as_str().unwrap();
    assert!(id.parse::<Uuid>().is_ok());
}

#[tokio::test]
async fn end_requires_session_header() {
    let h = Harness::new().await;
    let (status, body) = h.rpc(None, json!({"op": "session.end"})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body["error"].as_str().is_some());
}

#[tokio::test]
async fn start_then_end() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (status, _) = h.rpc(Some(&sid), json!({"op": "session.end"})).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn end_expired_session() {
    let h = Harness::new().await;
    let bogus = Uuid::new_v4().to_string();

    let (status, _) = h.rpc(Some(&bogus), json!({"op": "session.end"})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn double_end_fails() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (s1, _) = h.rpc(Some(&sid), json!({"op": "session.end"})).await;
    assert_eq!(s1, StatusCode::OK);

    let (s2, _) = h.rpc(Some(&sid), json!({"op": "session.end"})).await;
    assert_eq!(s2, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn session_usable_for_rpc() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (status, _) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.set", "name": "X", "key": [1], "value": "hello"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!("hello"));
}

#[tokio::test]
async fn rpc_after_end_rejected() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(Some(&sid), json!({"op": "session.end"})).await;

    let (status, _) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn multiple_sessions_independent() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "s1"}),
    )
    .await;
    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "s2"}),
    )
    .await;

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;
    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;

    assert_eq!(b1["value"], json!("s1"));
    assert_eq!(b2["value"], json!("s2"));
}

#[tokio::test]
async fn end_cleans_up_locals() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "T", "key": [1], "value": "val"}),
    )
    .await;

    h.rpc(Some(&sid), json!({"op": "session.end"})).await;

    assert_eq!(h.state.sessions.len(), 0);
}

#[tokio::test]
async fn session_count_reflects_lifecycle() {
    let h = Harness::new().await;
    assert_eq!(h.state.sessions.len(), 0);

    let s1 = h.start_session().await;
    assert_eq!(h.state.sessions.len(), 1);

    let s2 = h.start_session().await;
    assert_eq!(h.state.sessions.len(), 2);

    h.rpc(Some(&s1), json!({"op": "session.end"})).await;
    assert_eq!(h.state.sessions.len(), 1);

    h.rpc(Some(&s2), json!({"op": "session.end"})).await;
    assert_eq!(h.state.sessions.len(), 0);
}
