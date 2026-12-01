use axum::http::StatusCode;
use serde_json::json;

use super::Harness;

#[tokio::test]
async fn set_then_get() {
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
async fn get_missing_returns_null() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!(null));
}

#[tokio::test]
async fn sessions_isolated_same_name_same_key() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "from-s1"}),
    )
    .await;
    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "from-s2"}),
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

    assert_eq!(b1["value"], json!("from-s1"));
    assert_eq!(b2["value"], json!("from-s2"));
}

#[tokio::test]
async fn session_does_not_see_other_sessions_key() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": ["secret"], "value": 42}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.get", "name": "X", "key": ["secret"]}),
        )
        .await;
    assert_eq!(body["value"], json!(null));
}

#[tokio::test]
async fn data_isolated_across_sessions() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "val"}),
    )
    .await;

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.data", "name": "X", "key": [1]}),
        )
        .await;
    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.data", "name": "X", "key": [1]}),
        )
        .await;

    assert_eq!(b1["status"], json!(1));
    assert_eq!(b2["status"], json!(0));
}

#[tokio::test]
async fn order_isolated_across_sessions() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": ["a"], "value": 1}),
    )
    .await;
    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": ["b"], "value": 2}),
    )
    .await;

    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": ["z"], "value": 99}),
    )
    .await;

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.order", "name": "X", "prefix": []}),
        )
        .await;
    assert_eq!(b1["next"], json!("a"));

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.order", "name": "X", "prefix": [], "after": "a"}),
        )
        .await;
    assert_eq!(b1["next"], json!("b"));

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.order", "name": "X", "prefix": [], "after": "b"}),
        )
        .await;
    assert_eq!(b1["next"], json!(null));

    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.order", "name": "X", "prefix": []}),
        )
        .await;
    assert_eq!(b2["next"], json!("z"));

    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.order", "name": "X", "prefix": [], "after": "z"}),
        )
        .await;
    assert_eq!(b2["next"], json!(null));
}

#[tokio::test]
async fn query_isolated_across_sessions() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "a"}),
    )
    .await;
    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": [2], "value": "b"}),
    )
    .await;

    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": [99], "value": "z"}),
    )
    .await;

    let (_, b1) = h
        .rpc(Some(&s1), json!({"op": "local.query", "name": "X"}))
        .await;
    assert_eq!(b1["next"], json!([1.0]));

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.query", "name": "X", "after": [1]}),
        )
        .await;
    assert_eq!(b1["next"], json!([2.0]));

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.query", "name": "X", "after": [2]}),
        )
        .await;
    assert_eq!(b1["next"], json!(null));

    let (_, b2) = h
        .rpc(Some(&s2), json!({"op": "local.query", "name": "X"}))
        .await;
    assert_eq!(b2["next"], json!([99.0]));

    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.query", "name": "X", "after": [99]}),
        )
        .await;
    assert_eq!(b2["next"], json!(null));
}

#[tokio::test]
async fn increment_isolated_across_sessions() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.increment", "name": "CTR", "key": ["n"], "amount": 10}),
        )
        .await;
    assert_eq!(b1["value"], json!(10));

    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.increment", "name": "CTR", "key": ["n"], "amount": 1}),
        )
        .await;
    assert_eq!(b2["value"], json!(1));

    let (_, b1) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.get", "name": "CTR", "key": ["n"]}),
        )
        .await;
    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.get", "name": "CTR", "key": ["n"]}),
        )
        .await;
    assert_eq!(b1["value"], json!(10));
    assert_eq!(b2["value"], json!(1));
}

#[tokio::test]
async fn kill_isolated_across_sessions() {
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

    h.rpc(
        Some(&s1),
        json!({"op": "local.kill", "name": "X", "key": [1]}),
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

    assert_eq!(b1["value"], json!(null));
    assert_eq!(b2["value"], json!("s2"));
}

#[tokio::test]
async fn end_session_cleans_locals_without_affecting_other() {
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

    h.rpc(Some(&s1), json!({"op": "session.end"})).await;

    let (_, b2) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(b2["value"], json!("s2"));
}

#[tokio::test]
async fn multiple_local_names_isolated() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "A", "key": [1], "value": "s1a"}),
    )
    .await;
    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "B", "key": [1], "value": "s1b"}),
    )
    .await;

    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "A", "key": [1], "value": "s2a"}),
    )
    .await;

    let (_, b) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.get", "name": "A", "key": [1]}),
        )
        .await;
    assert_eq!(b["value"], json!("s1a"));

    let (_, b) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.get", "name": "B", "key": [1]}),
        )
        .await;
    assert_eq!(b["value"], json!("s1b"));

    let (_, b) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.get", "name": "A", "key": [1]}),
        )
        .await;
    assert_eq!(b["value"], json!("s2a"));

    let (_, b) = h
        .rpc(
            Some(&s2),
            json!({"op": "local.get", "name": "B", "key": [1]}),
        )
        .await;
    assert_eq!(b["value"], json!(null));
}

#[tokio::test]
async fn prefix_not_leaked_in_get_response() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": [1, "a"], "value": "v"}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.get", "name": "X", "key": [1, "a"]}),
        )
        .await;
    assert_eq!(body["value"], json!("v"));
    assert!(body.get("key").is_none());
}

#[tokio::test]
async fn prefix_not_leaked_in_order_response() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": ["alpha"], "value": 1}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.order", "name": "X", "prefix": []}),
        )
        .await;

    assert_eq!(body["next"], json!("alpha"));
}

#[tokio::test]
async fn prefix_not_leaked_in_query_response() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": [5, "a"], "value": "v"}),
    )
    .await;

    let (_, body) = h
        .rpc(Some(&sid), json!({"op": "local.query", "name": "X"}))
        .await;

    let next = body["next"].as_array().unwrap();
    assert_eq!(next.len(), 2);
    assert_eq!(next[0], json!(5.0));
    assert_eq!(next[1], json!("a"));
}

#[tokio::test]
async fn data_status_values() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.data", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(body["status"], json!(0));

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "v"}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.data", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(body["status"], json!(1));

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": [1, "child"], "value": "c"}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.data", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(body["status"], json!(11));
}

#[tokio::test]
async fn order_iterates_within_session_only() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": [100], "value": 1}),
    )
    .await;
    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": [200], "value": 2}),
    )
    .await;
    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": [300], "value": 3}),
    )
    .await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "only"}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.order", "name": "X", "prefix": []}),
        )
        .await;
    assert_eq!(body["next"], json!(1.0));

    let (_, body) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.order", "name": "X", "prefix": [], "after": 1}),
        )
        .await;
    assert_eq!(body["next"], json!(null));
}

#[tokio::test]
async fn query_stops_at_session_boundary() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;

    h.rpc(
        Some(&s1),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "a"}),
    )
    .await;

    h.rpc(
        Some(&s2),
        json!({"op": "local.set", "name": "X", "key": [999], "value": "z"}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&s1),
            json!({"op": "local.query", "name": "X", "after": [1]}),
        )
        .await;
    assert_eq!(body["next"], json!(null));
}

#[tokio::test]
async fn kill_then_data_shows_zero() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "v"}),
    )
    .await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.kill", "name": "X", "key": [1]}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.data", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(body["status"], json!(0));
}

#[tokio::test]
async fn locals_require_session() {
    let h = Harness::new().await;

    let (status, _) = h
        .rpc(None, json!({"op": "local.get", "name": "X", "key": [1]}))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = h
        .rpc(
            None,
            json!({"op": "local.set", "name": "X", "key": [1], "value": "v"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn overwrite_local_value() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "old"}),
    )
    .await;
    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "X", "key": [1], "value": "new"}),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "local.get", "name": "X", "key": [1]}),
        )
        .await;
    assert_eq!(body["value"], json!("new"));
}

#[tokio::test]
async fn locals_do_not_appear_in_global_list() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    h.rpc(
        Some(&sid),
        json!({"op": "local.set", "name": "TEMP", "key": [1], "value": "v"}),
    )
    .await;

    let (_, body) = h.rpc(Some(&sid), json!({"op": "global.list"})).await;
    let globals = body["globals"].as_array().unwrap();
    let has_temp = globals.iter().any(|v| v.as_str() == Some("TEMP"));
    assert!(!has_temp);
}
