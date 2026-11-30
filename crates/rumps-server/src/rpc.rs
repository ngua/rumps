//! RPC request types and dispatch.
//!
//! All operations (except admin endpoints) are dispatched through `POST /rpc`.
//! The request body contains an `"op"` field that determines which variant of
//! [`Request`] is deserialized; serde handles both dispatch and field extraction
//! in a single step.

use std::iter;
use std::ops::Bound;
use std::sync::Arc;

use futures::{future, TryStreamExt};
use rumps_storage::{IsolationLevel, Transaction};
use rumps_types::{Bounds, Name, Subscript};
use serde::Deserialize;

use crate::error::{Error, Result};
use crate::handler::{Handler, LocalContext};
use crate::session::Gate;
use crate::{response, wire, AppState, Id};

/// An RPC request dispatched by the `"op"` field.
#[derive(Debug, Deserialize)]
#[serde(tag = "op")]
pub(crate) enum Request {
    // Session ops
    #[serde(rename = "session.start")]
    SessionStart,
    #[serde(rename = "session.end")]
    SessionEnd,

    // Transaction ops
    #[serde(rename = "txn.start")]
    TxnStart {
        #[serde(rename = "timeout-ms")]
        timeout_ms: Option<u64>,
        isolation: Option<String>,
    },
    #[serde(rename = "txn.commit")]
    TxnCommit { txn: Id<response::Txn> },
    #[serde(rename = "txn.rollback")]
    TxnRollback { txn: Id<response::Txn> },

    // Global ops
    #[serde(rename = "global.get")]
    GlobalGet {
        txn: Option<Id<response::Txn>>,
        name: String,
        key: wire::Key,
    },
    #[serde(rename = "global.set")]
    GlobalSet {
        txn: Id<response::Txn>,
        name: String,
        key: wire::Key,
        value: wire::Value,
    },
    #[serde(rename = "global.increment")]
    GlobalIncrement {
        txn: Id<response::Txn>,
        name: String,
        key: wire::Key,
        amount: wire::Increment,
    },
    #[serde(rename = "global.kill")]
    GlobalKill {
        txn: Id<response::Txn>,
        name: String,
        key: wire::Key,
    },
    #[serde(rename = "global.data")]
    GlobalData {
        txn: Option<Id<response::Txn>>,
        name: String,
        key: wire::Key,
    },
    #[serde(rename = "global.order")]
    GlobalOrder {
        txn: Option<Id<response::Txn>>,
        name: String,
        prefix: wire::Key,
        after: Option<wire::Subscript>,
    },
    #[serde(rename = "global.query")]
    GlobalQuery {
        txn: Option<Id<response::Txn>>,
        name: String,
        after: Option<wire::Key>,
    },
    #[serde(rename = "global.collect")]
    GlobalCollect {
        txn: Option<Id<response::Txn>>,
        name: String,
        start: Option<wire::Key>,
        end: Option<wire::Key>,
        #[serde(rename = "start-exclusive", default)]
        start_exclusive: bool,
        #[serde(rename = "end-inclusive", default)]
        end_inclusive: bool,
        dir: Option<wire::Dir>,
        limit: Option<u64>,
    },
    #[serde(rename = "global.list")]
    GlobalList,

    // Local ops
    #[serde(rename = "local.get")]
    LocalGet { name: String, key: wire::Key },
    #[serde(rename = "local.set")]
    LocalSet {
        name: String,
        key: wire::Key,
        value: wire::Value,
    },
    #[serde(rename = "local.increment")]
    LocalIncrement {
        name: String,
        key: wire::Key,
        amount: wire::Increment,
    },
    #[serde(rename = "local.kill")]
    LocalKill { name: String, key: wire::Key },
    #[serde(rename = "local.data")]
    LocalData { name: String, key: wire::Key },
    #[serde(rename = "local.order")]
    LocalOrder {
        name: String,
        prefix: wire::Key,
        after: Option<wire::Subscript>,
    },
    #[serde(rename = "local.query")]
    LocalQuery {
        name: String,
        after: Option<wire::Key>,
    },
    #[serde(rename = "local.collect")]
    LocalCollect {
        name: String,
        start: Option<wire::Key>,
        end: Option<wire::Key>,
        #[serde(rename = "start-exclusive", default)]
        start_exclusive: bool,
        #[serde(rename = "end-inclusive", default)]
        end_inclusive: bool,
        dir: Option<wire::Dir>,
        limit: Option<u64>,
    },
}

impl Request {
    pub(crate) async fn dispatch(
        self,
        state: &AppState,
        gate: Gate,
    ) -> Result<response::Response> {
        match self {
            Self::SessionStart => {
                let id = state.sessions.create();
                Ok(response::Response::Session(response::Session { id }))
            }
            // This somewhat ugly pattern (catch-all `other` and then `match`ing
            // on it) is necessary for the `session::Gate::require` before any
            // handler runs. Obviously this does not apply to a session start
            other => {
                let sess = gate.require()?;
                match other {
                    Self::SessionStart => unreachable!(),
                    Self::SessionEnd => {
                        let txn_ids = state.sessions.destroy(&sess.id).await;
                        future::join_all(
                            txn_ids
                                .iter()
                                .filter_map(|id| {
                                    state.txns.remove_unchecked(id).and_then(
                                        |e| Arc::try_unwrap(e.txn).ok(),
                                    )
                                })
                                .map(|txn| async move {
                                    if let Err(e) = txn.rollback().await {
                                        tracing::warn!(
                                        "rollback on session end failed: {e}"
                                    );
                                    }
                                }),
                        )
                        .await;
                        Ok(response::Response::Ok(response::Ok {}))
                    }
                    Self::TxnStart {
                        timeout_ms,
                        isolation,
                    } => {
                        let iso = match isolation.as_deref() {
                            None | Some("snapshot") => {
                                IsolationLevel::SnapshotIsolation
                            }
                            Some(other) => Err(Error::BadRequest(format!(
                                "unknown isolation level: `{other}`"
                            )))?,
                        };

                        let mut b = state.db.build_transaction().isolation(iso);
                        if let Some(ms) = timeout_ms {
                            b = b.timeout(ms);
                        }

                        let txn = b.start().await?;
                        let id = state.txns.insert(sess.id, txn);

                        // Session could have been reaped between
                        // `gate.require()` and here; the txn reaper
                        // will clean up the orphan in that case
                        if let Some(mut s) = state.sessions.get(&sess.id) {
                            s.txns.insert(id);
                        }

                        Ok(response::Response::Txn(response::Txn { txn: id }))
                    }
                    Self::TxnCommit { txn } => {
                        let entry = state.txns.remove(&txn, sess.id)?;

                        if let Some(mut s) = state.sessions.get(&sess.id) {
                            s.txns.remove(&txn);
                        }

                        Arc::try_unwrap(entry.txn)
                            .map_err(|_| Error::TxnBusy)?
                            .commit()
                            .await?;
                        Ok(response::Response::Ok(response::Ok {}))
                    }
                    Self::TxnRollback { txn } => {
                        let entry = state.txns.remove(&txn, sess.id)?;

                        if let Some(mut s) = state.sessions.get(&sess.id) {
                            s.txns.remove(&txn);
                        }

                        Arc::try_unwrap(entry.txn)
                            .map_err(|_| Error::TxnBusy)?
                            .rollback()
                            .await?;
                        Ok(response::Response::Ok(response::Ok {}))
                    }
                    Self::GlobalGet { txn, name, key } => {
                        let name = Name::global(&name);
                        match txn {
                            Some(id) => {
                                let txn = state.txns.get(&id, sess.id)?;
                                Handler::new(&*txn, &name).get(key).await
                            }
                            None => {
                                Handler::new(&state.db, &name).get(key).await
                            }
                        }
                    }
                    Self::GlobalSet {
                        txn,
                        name,
                        key,
                        value,
                    } => {
                        let txn = state.txns.get(&txn, sess.id)?;
                        let name = Name::global(&name);
                        Handler::new(&*txn, &name).set(key, value).await
                    }
                    Self::GlobalIncrement {
                        txn,
                        name,
                        key,
                        amount,
                    } => {
                        let txn = state.txns.get(&txn, sess.id)?;
                        let name = Name::global(&name);
                        Handler::new(&*txn, &name).increment(key, amount).await
                    }
                    Self::GlobalKill { txn, name, key } => {
                        let txn = state.txns.get(&txn, sess.id)?;
                        let name = Name::global(&name);
                        Handler::new(&*txn, &name).kill(key).await
                    }
                    Self::GlobalData { txn, name, key } => {
                        let name = Name::global(&name);
                        match txn {
                            Some(id) => {
                                let txn = state.txns.get(&id, sess.id)?;
                                Handler::new(&*txn, &name).data(key).await
                            }
                            None => {
                                Handler::new(&state.db, &name).data(key).await
                            }
                        }
                    }
                    Self::GlobalOrder {
                        txn,
                        name,
                        prefix,
                        after,
                    } => {
                        let name = Name::global(&name);
                        match txn {
                            Some(id) => {
                                let txn = state.txns.get(&id, sess.id)?;
                                Handler::new(&*txn, &name)
                                    .order(prefix, after)
                                    .await
                            }
                            None => {
                                Handler::new(&state.db, &name)
                                    .order(prefix, after)
                                    .await
                            }
                        }
                    }
                    Self::GlobalQuery { txn, name, after } => {
                        let name = Name::global(&name);
                        match txn {
                            Some(id) => {
                                let txn = state.txns.get(&id, sess.id)?;
                                Handler::new(&*txn, &name).query(after).await
                            }
                            None => {
                                Handler::new(&state.db, &name)
                                    .query(after)
                                    .await
                            }
                        }
                    }
                    Self::GlobalCollect {
                        txn,
                        name,
                        start,
                        end,
                        start_exclusive,
                        end_inclusive,
                        dir,
                        limit,
                    } => {
                        let name = Name::global(&name);
                        let scan = wire::Scan::new(
                            start,
                            end,
                            start_exclusive,
                            end_inclusive,
                            dir,
                        );

                        let stream = match txn {
                            Some(id) => {
                                let txn = state.txns.get(&id, sess.id)?;
                                wire::NdjsonStream::spawn(
                                    limit,
                                    |tx| async move {
                                        tx.drive(txn.collect(&name, scan)).await
                                    },
                                )
                            }
                            None => {
                                let db = state.db.clone();
                                wire::NdjsonStream::spawn(
                                    limit,
                                    |tx| async move {
                                        tx.drive(db.collect(&name, scan)).await
                                    },
                                )
                            }
                        };

                        Ok(response::Response::Stream(stream))
                    }
                    Self::GlobalList => {
                        Handler::<Transaction>::list_globals(&state.db).await
                    }
                    Self::LocalGet { name, key } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name).get(key).await
                    }
                    Self::LocalSet { name, key, value } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name).set(key, value).await
                    }
                    Self::LocalIncrement { name, key, amount } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name).increment(key, amount).await
                    }
                    Self::LocalKill { name, key } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name).kill(key).await
                    }
                    Self::LocalData { name, key } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name).data(key).await
                    }
                    Self::LocalOrder {
                        name,
                        prefix,
                        after,
                    } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name).order(prefix, after).await
                    }
                    Self::LocalQuery { name, after } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name).query(after).await
                    }
                    Self::LocalCollect {
                        name,
                        start,
                        end,
                        start_exclusive,
                        end_inclusive,
                        dir,
                        limit,
                    } => {
                        let name = Name::local(&name);
                        let iid = sess.internal_id;
                        let pfx = Subscript::from(iid as i64);

                        let prepend = |wk: wire::Key| -> rumps_types::Key {
                            iter::once(pfx.clone())
                                .chain(rumps_types::Key::from(wk))
                                .collect()
                        };

                        let lo = match start {
                            Some(k) if start_exclusive => {
                                Bound::Excluded(prepend(k))
                            }
                            Some(k) => Bound::Included(prepend(k)),
                            None => Bound::Included(
                                iter::once(pfx.clone()).collect(),
                            ),
                        };
                        let hi = match end {
                            Some(k) if end_inclusive => {
                                Bound::Included(prepend(k))
                            }
                            Some(k) => Bound::Excluded(prepend(k)),
                            // Wraps on extremely unlikely `i64` overflow scenario
                            // (i.e. if `iid == i64::MAX`);
                            //
                            // Would yield empty scan, not UB
                            None => Bound::Excluded(
                                iter::once(Subscript::from(iid as i64 + 1))
                                    .collect(),
                            ),
                        };

                        let scan = rumps_types::Scan::new(
                            Bounds::new(lo, hi),
                            dir.map_or(rumps_types::Dir::Forward, Into::into),
                        );

                        let db = state.sessions.locals_db.clone();
                        let stream = wire::NdjsonStream::spawn(
                            limit,
                            |tx| async move {
                                tx.drive(async {
                                    db.collect(&name, scan)
                                        .await
                                        .map_err(Error::from)
                                        .map(|s| {
                                            s.map_err(Error::from).and_then(
                                                move |(k, v)| {
                                                    let r = if k.get(0)
                                                        == Some(&pfx)
                                                    {
                                                        let k: rumps_types::Key =
                                                            Vec::from(k)
                                                                .into_iter()
                                                                .skip(1)
                                                                .collect();
                                                        Ok((k, v))
                                                    } else {
                                                        Err(Error::Internal(
                                                            "collect returned key outside session prefix".into(),
                                                        ))
                                                    };
                                                    future::ready(r)
                                                },
                                            )
                                        })
                                })
                                .await
                            },
                        );

                        Ok(response::Response::Stream(stream))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn deser_session_start() {
        let req =
            serde_json::from_value::<Request>(json!({"op": "session.start"}))
                .unwrap();
        assert!(matches!(req, Request::SessionStart));
    }

    #[test]
    fn deser_session_end() {
        let req =
            serde_json::from_value::<Request>(json!({"op": "session.end"}))
                .unwrap();
        assert!(matches!(req, Request::SessionEnd));
    }

    #[test]
    fn deser_txn_start_minimal() {
        let req = serde_json::from_value::<Request>(json!({"op": "txn.start"}))
            .unwrap();
        assert!(matches!(
            req,
            Request::TxnStart {
                timeout_ms: None,
                isolation: None,
            }
        ));
    }

    #[test]
    fn deser_txn_start_with_fields() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "txn.start",
            "timeout-ms": 5000,
            "isolation": "snapshot"
        }))
        .unwrap();
        assert!(matches!(
            req,
            Request::TxnStart {
                timeout_ms: Some(5000),
                isolation: Some(ref s),
            } if s == "snapshot"
        ));
    }

    #[test]
    fn deser_txn_commit() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "txn.commit",
            "txn": id.to_string()
        }))
        .unwrap();
        assert!(
            matches!(req, Request::TxnCommit { txn } if txn == Id::from(id))
        );
    }

    #[test]
    fn deser_txn_rollback() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "txn.rollback",
            "txn": id.to_string()
        }))
        .unwrap();
        assert!(
            matches!(req, Request::TxnRollback { txn } if txn == Id::from(id))
        );
    }

    #[test]
    fn deser_global_get() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.get",
            "txn": id.to_string(),
            "name": "PATIENT",
            "key": [123, "NAME"]
        }))
        .unwrap();
        assert!(matches!(
            req,
            Request::GlobalGet { txn, ref name, .. }
            if txn == Some(Id::from(id)) && name == "PATIENT"
        ));
    }

    #[test]
    fn deser_global_set() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.set",
            "txn": id.to_string(),
            "name": "PATIENT",
            "key": [123, "NAME"],
            "value": "Alice"
        }))
        .unwrap();
        assert!(matches!(
            req,
            Request::GlobalSet { txn, ref name, .. }
            if txn == Id::from(id) && name == "PATIENT"
        ));
    }

    #[test]
    fn deser_global_increment() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.increment",
            "txn": id.to_string(),
            "name": "COUNTER",
            "key": ["visits"],
            "amount": 1
        }))
        .unwrap();
        assert!(matches!(req, Request::GlobalIncrement { .. }));
    }

    #[test]
    fn deser_global_kill() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.kill",
            "txn": id.to_string(),
            "name": "PATIENT",
            "key": [123]
        }))
        .unwrap();
        assert!(matches!(req, Request::GlobalKill { .. }));
    }

    #[test]
    fn deser_global_data() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.data",
            "txn": id.to_string(),
            "name": "PATIENT",
            "key": [123]
        }))
        .unwrap();
        assert!(matches!(req, Request::GlobalData { .. }));
    }

    #[test]
    fn deser_global_order_no_after() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.order",
            "txn": id.to_string(),
            "name": "DATA",
            "prefix": [1]
        }))
        .unwrap();
        assert!(matches!(req, Request::GlobalOrder { after: None, .. }));
    }

    #[test]
    fn deser_global_order_with_after() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.order",
            "txn": id.to_string(),
            "name": "DATA",
            "prefix": [1],
            "after": "A"
        }))
        .unwrap();
        assert!(matches!(req, Request::GlobalOrder { after: Some(_), .. }));
    }

    #[test]
    fn deser_global_query_no_after() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.query",
            "txn": id.to_string(),
            "name": "PATIENT"
        }))
        .unwrap();
        assert!(matches!(req, Request::GlobalQuery { after: None, .. }));
    }

    #[test]
    fn deser_global_query_with_after() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.query",
            "txn": id.to_string(),
            "name": "PATIENT",
            "after": [123, "NAME"]
        }))
        .unwrap();
        assert!(matches!(req, Request::GlobalQuery { after: Some(_), .. }));
    }

    #[test]
    fn deser_global_collect_minimal() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.collect",
            "txn": id.to_string(),
            "name": "PATIENT"
        }))
        .unwrap();
        assert!(matches!(
            req,
            Request::GlobalCollect {
                start: None,
                end: None,
                start_exclusive: false,
                end_inclusive: false,
                dir: None,
                limit: None,
                ..
            }
        ));
    }

    #[test]
    fn deser_global_collect_full() {
        let id = Uuid::new_v4();
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.collect",
            "txn": id.to_string(),
            "name": "PATIENT",
            "start": [100],
            "end": [200],
            "start-exclusive": true,
            "end-inclusive": true,
            "dir": "rev",
            "limit": 50
        }))
        .unwrap();
        assert!(matches!(
            req,
            Request::GlobalCollect {
                start: Some(_),
                end: Some(_),
                start_exclusive: true,
                end_inclusive: true,
                dir: Some(wire::Dir::Reverse),
                limit: Some(50),
                ..
            }
        ));
    }

    #[test]
    fn deser_global_list() {
        let req =
            serde_json::from_value::<Request>(json!({"op": "global.list"}))
                .unwrap();
        assert!(matches!(req, Request::GlobalList));
    }

    #[test]
    fn deser_local_get() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.get",
            "name": "TEMP",
            "key": ["x"]
        }))
        .unwrap();
        assert!(matches!(req, Request::LocalGet { .. }));
    }

    #[test]
    fn deser_local_set() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.set",
            "name": "TEMP",
            "key": ["x"],
            "value": 42
        }))
        .unwrap();
        assert!(matches!(req, Request::LocalSet { .. }));
    }

    #[test]
    fn deser_local_increment() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.increment",
            "name": "TEMP",
            "key": ["count"],
            "amount": 1
        }))
        .unwrap();
        assert!(matches!(req, Request::LocalIncrement { .. }));
    }

    #[test]
    fn deser_local_kill() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.kill",
            "name": "TEMP",
            "key": ["x"]
        }))
        .unwrap();
        assert!(matches!(req, Request::LocalKill { .. }));
    }

    #[test]
    fn deser_local_data() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.data",
            "name": "TEMP",
            "key": ["x"]
        }))
        .unwrap();
        assert!(matches!(req, Request::LocalData { .. }));
    }

    #[test]
    fn deser_local_order() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.order",
            "name": "TEMP",
            "prefix": []
        }))
        .unwrap();
        assert!(matches!(req, Request::LocalOrder { .. }));
    }

    #[test]
    fn deser_local_query() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.query",
            "name": "TEMP"
        }))
        .unwrap();
        assert!(matches!(req, Request::LocalQuery { .. }));
    }

    #[test]
    fn deser_local_collect_minimal() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "local.collect",
            "name": "TEMP"
        }))
        .unwrap();
        assert!(matches!(
            req,
            Request::LocalCollect {
                start: None,
                end: None,
                dir: None,
                limit: None,
                ..
            }
        ));
    }

    #[test]
    fn deser_unknown_op_rejected() {
        assert!(
            serde_json::from_value::<Request>(json!({"op": "unknown.op"}))
                .is_err()
        );
    }

    #[test]
    fn deser_missing_op_rejected() {
        assert!(
            serde_json::from_value::<Request>(json!({"name": "PATIENT"}))
                .is_err()
        );
    }

    #[test]
    fn deser_global_get_without_txn() {
        let req = serde_json::from_value::<Request>(json!({
            "op": "global.get",
            "name": "PATIENT",
            "key": [123]
        }))
        .unwrap();
        assert!(matches!(
            req,
            Request::GlobalGet { txn: None, ref name, .. }
            if name == "PATIENT"
        ));
    }

    #[test]
    fn deser_global_set_missing_value_rejected() {
        let id = Uuid::new_v4();
        assert!(serde_json::from_value::<Request>(json!({
            "op": "global.set",
            "txn": id.to_string(),
            "name": "PATIENT",
            "key": [123]
        }))
        .is_err());
    }
}
