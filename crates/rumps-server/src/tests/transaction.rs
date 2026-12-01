use axum::http::StatusCode;
use serde_json::json;
use uuid::Uuid;

use super::Harness;

#[tokio::test]
async fn start_returns_txn_id() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h.rpc(Some(&sid), json!({"op": "txn.start"})).await;

    assert_eq!(status, StatusCode::OK);
    let id = body["txn"].as_str().unwrap();
    assert!(id.parse::<Uuid>().is_ok());
}

#[tokio::test]
async fn start_with_timeout() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h
        .rpc(Some(&sid), json!({"op": "txn.start", "timeout-ms": 5000}))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["txn"].as_str().unwrap().parse::<Uuid>().is_ok());
}

#[tokio::test]
async fn start_with_isolation() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "txn.start", "isolation": "snapshot"}),
        )
        .await;

    assert_eq!(status, StatusCode::OK);
    assert!(body["txn"].as_str().unwrap().parse::<Uuid>().is_ok());
}

#[tokio::test]
async fn start_unknown_isolation_rejected() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "txn.start", "isolation": "serializable"}),
        )
        .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("isolation"));
}

#[tokio::test]
async fn start_requires_session() {
    let h = Harness::new().await;
    let (status, _) = h.rpc(None, json!({"op": "txn.start"})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn commit_ok() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (status, _) = h
        .rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn rollback_ok() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (status, _) = h
        .rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;

    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn set_then_get_within_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (status, _) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.set",
                "txn": tid,
                "name": "PATIENT",
                "key": [123, "NAME"],
                "value": "Alice",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.get",
                "txn": tid,
                "name": "PATIENT",
                "key": [123, "NAME"],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!("Alice"));

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn commit_persists_data() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "persisted",
        }),
    )
    .await;

    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "DATA", "key": [1]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!("persisted"));
}

#[tokio::test]
async fn rollback_discards_data() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "discarded",
        }),
    )
    .await;

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "DATA", "key": [1]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!(null));
}

#[tokio::test]
async fn double_commit_fails() {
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
    assert!(body["error"].as_str().is_some());
}

#[tokio::test]
async fn double_rollback_fails() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (s1, _) = h
        .rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
    assert_eq!(s1, StatusCode::OK);

    let (s2, body) = h
        .rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
    assert_eq!(s2, StatusCode::GONE);
    assert!(body["error"].as_str().is_some());
}

#[tokio::test]
async fn commit_after_rollback_fails() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;

    let (status, _) = h
        .rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;
    assert_eq!(status, StatusCode::GONE);
}

#[tokio::test]
async fn bogus_txn_token_rejected() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let bogus = Uuid::new_v4().to_string();

    let (status, _) = h
        .rpc(Some(&sid), json!({"op": "txn.commit", "txn": bogus}))
        .await;
    assert_eq!(status, StatusCode::GONE);
}

#[tokio::test]
async fn wrong_session_cannot_use_txn() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;
    let tid = h.start_txn(&s1).await;

    let (status, _) = h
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

    h.rpc(Some(&s1), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn wrong_session_cannot_commit() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;
    let tid = h.start_txn(&s1).await;

    let (status, _) = h
        .rpc(Some(&s2), json!({"op": "txn.commit", "txn": tid}))
        .await;
    assert_eq!(status, StatusCode::GONE);

    h.rpc(Some(&s1), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn wrong_session_cannot_rollback() {
    let h = Harness::new().await;
    let s1 = h.start_session().await;
    let s2 = h.start_session().await;
    let tid = h.start_txn(&s1).await;

    let (status, _) = h
        .rpc(Some(&s2), json!({"op": "txn.rollback", "txn": tid}))
        .await;
    assert_eq!(status, StatusCode::GONE);

    h.rpc(Some(&s1), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn multiple_txns_independent() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let t1 = h.start_txn(&sid).await;
    let t2 = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": t1,
            "name": "A",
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
            "name": "B",
            "key": [1],
            "value": "from-t2",
        }),
    )
    .await;

    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": t1}))
        .await;
    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": t2}))
        .await;

    let (_, b1) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "A", "key": [1]}),
        )
        .await;
    let (_, b2) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "B", "key": [1]}),
        )
        .await;

    assert_eq!(b1["value"], json!("from-t1"));
    assert_eq!(b2["value"], json!(null));
}

#[tokio::test]
async fn increment_within_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.increment",
                "txn": tid,
                "name": "CTR",
                "key": ["visits"],
                "amount": 1,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!(1));

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.increment",
                "txn": tid,
                "name": "CTR",
                "key": ["visits"],
                "amount": 5,
            }),
        )
        .await;
    assert_eq!(body["value"], json!(6));

    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "CTR", "key": ["visits"]}),
        )
        .await;
    assert_eq!(body["value"], json!(6));
}

#[tokio::test]
async fn kill_within_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    // Seed data
    let t1 = h.start_txn(&sid).await;
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": t1,
            "name": "DATA",
            "key": [1],
            "value": "doomed",
        }),
    )
    .await;
    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": t1}))
        .await;

    // Kill it
    let t2 = h.start_txn(&sid).await;
    let (status, _) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.kill",
                "txn": t2,
                "name": "DATA",
                "key": [1],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": t2}))
        .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "DATA", "key": [1]}),
        )
        .await;
    assert_eq!(body["value"], json!(null));
}

#[tokio::test]
async fn data_within_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    // No data yet
    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.data",
                "txn": tid,
                "name": "DATA",
                "key": [1],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], json!(0));

    // Set value
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "val",
        }),
    )
    .await;

    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.data",
                "txn": tid,
                "name": "DATA",
                "key": [1],
            }),
        )
        .await;
    assert_eq!(body["status"], json!(1));

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn order_within_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1, "a"],
            "value": "x",
        }),
    )
    .await;
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1, "b"],
            "value": "y",
        }),
    )
    .await;

    // First subscript under prefix `[1]`
    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.order",
                "txn": tid,
                "name": "DATA",
                "prefix": [1],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["next"], json!("a"));

    // After `"a"`
    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.order",
                "txn": tid,
                "name": "DATA",
                "prefix": [1],
                "after": "a",
            }),
        )
        .await;
    assert_eq!(body["next"], json!("b"));

    // After `"b"` -> `null` (no more)
    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.order",
                "txn": tid,
                "name": "DATA",
                "prefix": [1],
                "after": "b",
            }),
        )
        .await;
    assert_eq!(body["next"], json!(null));

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn query_within_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "first",
        }),
    )
    .await;
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [2],
            "value": "second",
        }),
    )
    .await;

    // First valued key
    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.query",
                "txn": tid,
                "name": "DATA",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["next"], json!([1.0]));

    // After `[1]`
    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.query",
                "txn": tid,
                "name": "DATA",
                "after": [1],
            }),
        )
        .await;
    assert_eq!(body["next"], json!([2.0]));

    // After `[2]` -> `null`
    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.query",
                "txn": tid,
                "name": "DATA",
                "after": [2],
            }),
        )
        .await;
    assert_eq!(body["next"], json!(null));

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn read_without_txn_uses_committed_snapshot() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    // Commit data
    let tid = h.start_txn(&sid).await;
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "committed",
        }),
    )
    .await;
    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    // Read without txn
    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "DATA", "key": [1]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["value"], json!("committed"));
}

#[tokio::test]
async fn txn_less_read_does_not_see_uncommitted() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "uncommitted",
        }),
    )
    .await;

    // Read without txn should not see uncommitted data
    let (_, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.get", "name": "DATA", "key": [1]}),
        )
        .await;
    assert_eq!(body["value"], json!(null));

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": tid}))
        .await;
}

#[tokio::test]
async fn global_set_without_txn_rejected() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (status, body) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.set",
                "name": "DATA",
                "key": [1],
                "value": "nope",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().is_some());
}

#[tokio::test]
async fn global_kill_without_txn_rejected() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (status, _) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.kill",
                "name": "DATA",
                "key": [1],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn global_increment_without_txn_rejected() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    let (status, _) = h
        .rpc(
            Some(&sid),
            json!({
                "op": "global.increment",
                "name": "CTR",
                "key": ["x"],
                "amount": 1,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn session_end_rolls_back_active_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "orphaned",
        }),
    )
    .await;

    h.rpc(Some(&sid), json!({"op": "session.end"})).await;

    // Start a new session and verify the data was not persisted
    let sid2 = h.start_session().await;
    let (_, body) = h
        .rpc(
            Some(&sid2),
            json!({"op": "global.get", "name": "DATA", "key": [1]}),
        )
        .await;
    assert_eq!(body["value"], json!(null));
}

#[tokio::test]
async fn txn_count_reflects_lifecycle() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    assert_eq!(h.state.txns.len(), 0);

    let t1 = h.start_txn(&sid).await;
    assert_eq!(h.state.txns.len(), 1);

    let t2 = h.start_txn(&sid).await;
    assert_eq!(h.state.txns.len(), 2);

    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": t1}))
        .await;
    assert_eq!(h.state.txns.len(), 1);

    h.rpc(Some(&sid), json!({"op": "txn.rollback", "txn": t2}))
        .await;
    assert_eq!(h.state.txns.len(), 0);
}

#[tokio::test]
async fn global_list_after_commit() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "ALPHA",
            "key": [1],
            "value": "a",
        }),
    )
    .await;
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "BETA",
            "key": [1],
            "value": "b",
        }),
    )
    .await;
    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    let (status, body) = h.rpc(Some(&sid), json!({"op": "global.list"})).await;
    assert_eq!(status, StatusCode::OK);

    let globals = body["globals"].as_array().unwrap();
    let names: Vec<&str> = globals.iter().filter_map(|v| v.as_str()).collect();
    assert!(names.contains(&"ALPHA"));
    assert!(names.contains(&"BETA"));
}

#[tokio::test]
async fn use_txn_after_commit_fails() {
    let h = Harness::new().await;
    let sid = h.start_session().await;
    let tid = h.start_txn(&sid).await;

    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    let (status, _) = h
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
}

#[tokio::test]
async fn data_order_query_without_txn() {
    let h = Harness::new().await;
    let sid = h.start_session().await;

    // Seed data
    let tid = h.start_txn(&sid).await;
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [1],
            "value": "val",
        }),
    )
    .await;
    h.rpc(
        Some(&sid),
        json!({
            "op": "global.set",
            "txn": tid,
            "name": "DATA",
            "key": [2],
            "value": "val2",
        }),
    )
    .await;
    h.rpc(Some(&sid), json!({"op": "txn.commit", "txn": tid}))
        .await;

    // `data` without txn
    let (s, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.data", "name": "DATA", "key": [1]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["status"], json!(1));

    // `order` without txn
    let (s, body) = h
        .rpc(
            Some(&sid),
            json!({"op": "global.order", "name": "DATA", "prefix": []}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["next"], json!(1.0));

    // `query` without txn
    let (s, body) = h
        .rpc(Some(&sid), json!({"op": "global.query", "name": "DATA"}))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["next"], json!([1.0]));
}
