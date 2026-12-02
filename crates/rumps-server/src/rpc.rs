//! RPC request types and dispatch.
//!
//! All operations (except admin endpoints) are dispatched through `POST /rpc`.
//! The request body contains an `"op"` field that determines which variant of
//! [`Request`] is deserialized; serde handles both dispatch and field extraction
//! in a single step.

use std::iter;
use std::ops::Bound;
use std::sync::Arc;

use futures::{future, TryFutureExt, TryStreamExt};
use rumps_storage::{IsolationLevel, Transaction};
use rumps_types::{Bounds, Name, Subscript};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::handler::{Handler, LocalContext};
use crate::session::Gate;
use crate::{response, wire, AppState, Id};

/// An RPC request dispatched by the `"op"` field.
#[derive(Debug, Deserialize, Serialize)]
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
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::SessionStart => "session.start",
            Self::SessionEnd => "session.end",
            Self::TxnStart { .. } => "txn.start",
            Self::TxnCommit { .. } => "txn.commit",
            Self::TxnRollback { .. } => "txn.rollback",
            Self::GlobalGet { .. } => "global.get",
            Self::GlobalSet { .. } => "global.set",
            Self::GlobalIncrement { .. } => "global.increment",
            Self::GlobalKill { .. } => "global.kill",
            Self::GlobalData { .. } => "global.data",
            Self::GlobalOrder { .. } => "global.order",
            Self::GlobalQuery { .. } => "global.query",
            Self::GlobalCollect { .. } => "global.collect",
            Self::GlobalList => "global.list",
            Self::LocalGet { .. } => "local.get",
            Self::LocalSet { .. } => "local.set",
            Self::LocalIncrement { .. } => "local.increment",
            Self::LocalKill { .. } => "local.kill",
            Self::LocalData { .. } => "local.data",
            Self::LocalOrder { .. } => "local.order",
            Self::LocalQuery { .. } => "local.query",
            Self::LocalCollect { .. } => "local.collect",
        }
    }

    pub(crate) fn txn(&self) -> Option<Id<response::Txn>> {
        match self {
            Self::TxnCommit { txn } | Self::TxnRollback { txn } => Some(*txn),
            Self::GlobalSet { txn, .. }
            | Self::GlobalIncrement { txn, .. }
            | Self::GlobalKill { txn, .. } => Some(*txn),
            Self::GlobalGet { txn, .. }
            | Self::GlobalData { txn, .. }
            | Self::GlobalOrder { txn, .. }
            | Self::GlobalQuery { txn, .. }
            | Self::GlobalCollect { txn, .. } => *txn,
            _ => None,
        }
    }

    pub(crate) async fn dispatch(
        self,
        state: &AppState,
        gate: Gate,
    ) -> Result<(response::Response, Option<Trace>)> {
        match self {
            Self::SessionStart => {
                let id = state.sessions.create();
                Ok((
                    response::Response::Session(response::Session { id }),
                    Some(Trace::SessionCreated(id)),
                ))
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
                        Ok((
                            response::Response::Ok(response::Ok {}),
                            Some(Trace::SessionDestroyed(sess.id)),
                        ))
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

                        Ok((
                            response::Response::Txn(response::Txn { txn: id }),
                            Some(Trace::TxnStarted {
                                txn: id,
                                session: sess.id,
                            }),
                        ))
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
                        Ok((
                            response::Response::Ok(response::Ok {}),
                            Some(Trace::TxnCommitted(txn)),
                        ))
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
                        Ok((
                            response::Response::Ok(response::Ok {}),
                            Some(Trace::TxnRolledBack(txn)),
                        ))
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
                        .map(|r| (r, None))
                    }
                    Self::GlobalSet {
                        txn,
                        name,
                        key,
                        value,
                    } => {
                        let txn = state.txns.get(&txn, sess.id)?;
                        let name = Name::global(&name);
                        Handler::new(&*txn, &name)
                            .set(key, value)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::GlobalIncrement {
                        txn,
                        name,
                        key,
                        amount,
                    } => {
                        let txn = state.txns.get(&txn, sess.id)?;
                        let name = Name::global(&name);
                        Handler::new(&*txn, &name)
                            .increment(key, amount)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::GlobalKill { txn, name, key } => {
                        let txn = state.txns.get(&txn, sess.id)?;
                        let name = Name::global(&name);
                        Handler::new(&*txn, &name)
                            .kill(key)
                            .map_ok(|r| (r, None))
                            .await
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
                        .map(|r| (r, None))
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
                        .map(|r| (r, None))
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
                        .map(|r| (r, None))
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

                        Ok((response::Response::Stream(stream), None))
                    }
                    Self::GlobalList => {
                        Handler::<Transaction>::list_globals(&state.db)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::LocalGet { name, key } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name)
                            .get(key)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::LocalSet { name, key, value } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name)
                            .set(key, value)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::LocalIncrement { name, key, amount } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name)
                            .increment(key, amount)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::LocalKill { name, key } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name)
                            .kill(key)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::LocalData { name, key } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name)
                            .data(key)
                            .map_ok(|r| (r, None))
                            .await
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
                        Handler::new(&ctx, &name)
                            .order(prefix, after)
                            .map_ok(|r| (r, None))
                            .await
                    }
                    Self::LocalQuery { name, after } => {
                        let ctx = LocalContext::new(
                            &state.sessions.locals_db,
                            &state.sessions,
                            sess.id,
                            sess.internal_id,
                        );
                        let name = Name::local(&name);
                        Handler::new(&ctx, &name)
                            .query(after)
                            .map_ok(|r| (r, None))
                            .await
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
                                tx.drive(
                                    db.collect(&name, scan)
                                        .map_err(Error::from)
                                        .map_ok(|s| {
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
                                        }),
                                )
                                .await
                            },
                        );

                        Ok((response::Response::Stream(stream), None))
                    }
                }
            }
        }
    }
}

// Info traces for handler events
pub(crate) enum Trace {
    SessionCreated(Id<response::Session>),
    SessionDestroyed(Id<response::Session>),
    TxnStarted {
        txn: Id<response::Txn>,
        session: Id<response::Session>,
    },
    TxnCommitted(Id<response::Txn>),
    TxnRolledBack(Id<response::Txn>),
}

impl Trace {
    pub(crate) fn emit(&self) {
        match self {
            Self::SessionCreated(id) => {
                tracing::info!(session = %id, "session created");
            }
            Self::SessionDestroyed(id) => {
                tracing::info!(session = %id, "session destroyed");
            }
            Self::TxnStarted { txn, session } => {
                tracing::info!(
                    txn = %txn,
                    session = %session,
                    "transaction started"
                );
            }
            Self::TxnCommitted(id) => {
                tracing::info!(txn = %id, "transaction committed");
            }
            Self::TxnRolledBack(id) => {
                tracing::info!(txn = %id, "transaction rolled back");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod wire {
        use serde_json::json;
        use uuid::Uuid;

        use super::super::*;

        #[test]
        fn session_start() {
            let req = serde_json::from_value::<Request>(
                json!({"op": "session.start"}),
            )
            .unwrap();
            assert!(matches!(req, Request::SessionStart));
        }

        #[test]
        fn session_end() {
            let req =
                serde_json::from_value::<Request>(json!({"op": "session.end"}))
                    .unwrap();
            assert!(matches!(req, Request::SessionEnd));
        }

        #[test]
        fn txn_start_minimal() {
            let req =
                serde_json::from_value::<Request>(json!({"op": "txn.start"}))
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
        fn txn_start_with_fields() {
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
        fn txn_commit() {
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
        fn txn_rollback() {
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
        fn global_get() {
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
        fn global_set() {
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
        fn global_increment() {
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
        fn global_kill() {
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
        fn global_data() {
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
        fn global_order_no_after() {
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
        fn global_order_with_after() {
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
        fn global_query_no_after() {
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
        fn global_query_with_after() {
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
        fn global_collect_minimal() {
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
        fn global_collect_full() {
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
        fn global_list() {
            let req =
                serde_json::from_value::<Request>(json!({"op": "global.list"}))
                    .unwrap();
            assert!(matches!(req, Request::GlobalList));
        }

        #[test]
        fn local_get() {
            let req = serde_json::from_value::<Request>(json!({
                "op": "local.get",
                "name": "TEMP",
                "key": ["x"]
            }))
            .unwrap();
            assert!(matches!(req, Request::LocalGet { .. }));
        }

        #[test]
        fn local_set() {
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
        fn local_increment() {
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
        fn local_kill() {
            let req = serde_json::from_value::<Request>(json!({
                "op": "local.kill",
                "name": "TEMP",
                "key": ["x"]
            }))
            .unwrap();
            assert!(matches!(req, Request::LocalKill { .. }));
        }

        #[test]
        fn local_data() {
            let req = serde_json::from_value::<Request>(json!({
                "op": "local.data",
                "name": "TEMP",
                "key": ["x"]
            }))
            .unwrap();
            assert!(matches!(req, Request::LocalData { .. }));
        }

        #[test]
        fn local_order() {
            let req = serde_json::from_value::<Request>(json!({
                "op": "local.order",
                "name": "TEMP",
                "prefix": []
            }))
            .unwrap();
            assert!(matches!(req, Request::LocalOrder { .. }));
        }

        #[test]
        fn local_query() {
            let req = serde_json::from_value::<Request>(json!({
                "op": "local.query",
                "name": "TEMP"
            }))
            .unwrap();
            assert!(matches!(req, Request::LocalQuery { .. }));
        }

        #[test]
        fn local_collect_minimal() {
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
        fn unknown_op_rejected() {
            assert!(serde_json::from_value::<Request>(
                json!({"op": "unknown.op"})
            )
            .is_err());
        }

        #[test]
        fn missing_op_rejected() {
            assert!(serde_json::from_value::<Request>(
                json!({"name": "PATIENT"})
            )
            .is_err());
        }

        #[test]
        fn global_get_without_txn() {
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
        fn global_set_missing_value_rejected() {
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

    mod ndjson {
        use std::sync::Arc;

        use futures::{pin_mut, StreamExt};
        use serde_json::json;

        use super::super::*;
        use crate::config::Config;
        use crate::session::{ActiveSession, Gate, Manager};
        use crate::{response, transaction, AppState};

        async fn test_state() -> AppState {
            AppState {
                db: rumps_storage::Database::in_memory().unwrap(),
                config: Config::default(),
                sessions: Arc::new(Manager::new().unwrap()),
                txns: Arc::new(transaction::Store::new()),
                validator: Arc::new(crate::auth::NoopValidator),
            }
        }

        struct Sess {
            sid: Id<response::Session>,
            iid: u64,
        }

        impl Sess {
            fn gate(&self) -> Gate {
                Gate(Some(ActiveSession {
                    id: self.sid,
                    internal_id: self.iid,
                }))
            }
        }

        fn create_session(state: &AppState) -> Sess {
            let sid = state.sessions.create();
            let sess = state.sessions.get(&sid).unwrap();
            let iid = sess.internal_id;
            drop(sess);
            Sess { sid, iid }
        }

        async fn rpc(
            state: &AppState,
            sess: &Sess,
            body: serde_json::Value,
        ) -> response::Response {
            let req = serde_json::from_value::<Request>(body).unwrap();
            req.dispatch(state, sess.gate()).await.unwrap().0
        }

        fn extract_txn(resp: response::Response) -> Id<response::Txn> {
            match resp {
                response::Response::Txn(t) => t.txn,
                _ => panic!("expected txn response"),
            }
        }

        async fn collect_lines(
            resp: response::Response,
        ) -> Vec<serde_json::Value> {
            match resp {
                response::Response::Stream(s) => {
                    let stream = s.0;
                    pin_mut!(stream);
                    let mut lines = Vec::new();
                    while let Some(item) = stream.next().await {
                        lines.push(
                            serde_json::from_slice(&item.unwrap()).unwrap(),
                        );
                    }
                    lines
                }
                _ => panic!("expected stream response"),
            }
        }

        async fn seed_global(
            state: &AppState,
            sess: &Sess,
            name: &str,
            entries: &[(serde_json::Value, serde_json::Value)],
        ) {
            let tid =
                extract_txn(rpc(state, sess, json!({"op": "txn.start"})).await);

            futures::future::join_all(entries.iter().map(|(k, v)| {
                rpc(
                    state,
                    sess,
                    json!({
                        "op": "global.set",
                        "txn": tid.to_string(),
                        "name": name,
                        "key": k,
                        "value": v,
                    }),
                )
            }))
            .await;

            rpc(
                state,
                sess,
                json!({"op": "txn.commit", "txn": tid.to_string()}),
            )
            .await;
        }

        #[tokio::test]
        async fn global_collect_streams_multiple_entries_in_order() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!("Alice")),
                    (json!([2]), json!("Bob")),
                    (json!([3]), json!("Carol")),
                ],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({"op": "global.collect", "name": "DATA"}),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 3);
            assert_eq!(lines[0], json!({"key": [1.0], "value": "Alice"}));
            assert_eq!(lines[1], json!({"key": [2.0], "value": "Bob"}));
            assert_eq!(lines[2], json!({"key": [3.0], "value": "Carol"}));
        }

        #[tokio::test]
        async fn global_collect_empty_global_yields_no_lines() {
            let state = test_state().await;
            let sess = create_session(&state);

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({"op": "global.collect", "name": "EMPTY"}),
                )
                .await,
            )
            .await;

            assert!(lines.is_empty());
        }

        #[tokio::test]
        async fn global_collect_bounded_scan() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!("a")),
                    (json!([2]), json!("b")),
                    (json!([3]), json!("c")),
                    (json!([4]), json!("d")),
                    (json!([5]), json!("e")),
                ],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "global.collect",
                        "name": "DATA",
                        "start": [2],
                        "end": [4],
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], json!({"key": [2.0], "value": "b"}));
            assert_eq!(lines[1], json!({"key": [3.0], "value": "c"}));
        }

        #[tokio::test]
        async fn global_collect_reverse_order() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!("a")),
                    (json!([2]), json!("b")),
                    (json!([3]), json!("c")),
                ],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "global.collect",
                        "name": "DATA",
                        "dir": "rev",
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 3);
            assert_eq!(lines[0], json!({"key": [3.0], "value": "c"}));
            assert_eq!(lines[1], json!({"key": [2.0], "value": "b"}));
            assert_eq!(lines[2], json!({"key": [1.0], "value": "a"}));
        }

        #[tokio::test]
        async fn global_collect_respects_limit() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!("a")),
                    (json!([2]), json!("b")),
                    (json!([3]), json!("c")),
                    (json!([4]), json!("d")),
                    (json!([5]), json!("e")),
                ],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "global.collect",
                        "name": "DATA",
                        "limit": 2,
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], json!({"key": [1.0], "value": "a"}));
            assert_eq!(lines[1], json!({"key": [2.0], "value": "b"}));
        }

        #[tokio::test]
        async fn global_collect_exclusive_start_bound() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!("a")),
                    (json!([2]), json!("b")),
                    (json!([3]), json!("c")),
                ],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "global.collect",
                        "name": "DATA",
                        "start": [1],
                        "start-exclusive": true,
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], json!({"key": [2.0], "value": "b"}));
            assert_eq!(lines[1], json!({"key": [3.0], "value": "c"}));
        }

        #[tokio::test]
        async fn global_collect_inclusive_end_bound() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!("a")),
                    (json!([2]), json!("b")),
                    (json!([3]), json!("c")),
                ],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "global.collect",
                        "name": "DATA",
                        "end": [2],
                        "end-inclusive": true,
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], json!({"key": [1.0], "value": "a"}));
            assert_eq!(lines[1], json!({"key": [2.0], "value": "b"}));
        }

        #[tokio::test]
        async fn global_collect_null_value_for_structural_node() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "TREE",
                &[(json!([100, "NAME"]), json!("Alice"))],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({"op": "global.collect", "name": "TREE"}),
                )
                .await,
            )
            .await;

            let structural: Vec<_> =
                lines.iter().filter(|l| l["value"].is_null()).collect();
            let leaf: Vec<_> =
                lines.iter().filter(|l| !l["value"].is_null()).collect();

            assert_eq!(leaf.len(), 1);
            assert_eq!(
                *leaf[0],
                json!({"key": [100.0, "NAME"], "value": "Alice"})
            );
            structural.iter().for_each(|s| {
                assert!(s["value"].is_null());
                assert!(s["key"].is_array());
            });
        }

        #[tokio::test]
        async fn global_collect_within_transaction() {
            let state = test_state().await;
            let sess = create_session(&state);

            let tid = extract_txn(
                rpc(&state, &sess, json!({"op": "txn.start"})).await,
            );

            rpc(
                &state,
                &sess,
                json!({
                    "op": "global.set",
                    "txn": tid.to_string(),
                    "name": "DATA",
                    "key": [1],
                    "value": "uncommitted",
                }),
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "global.collect",
                        "txn": tid.to_string(),
                        "name": "DATA",
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0], json!({"key": [1.0], "value": "uncommitted"}));

            rpc(
                &state,
                &sess,
                json!({"op": "txn.rollback", "txn": tid.to_string()}),
            )
            .await;
        }

        #[tokio::test]
        async fn global_collect_bounded_reverse_with_limit() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!("a")),
                    (json!([2]), json!("b")),
                    (json!([3]), json!("c")),
                    (json!([4]), json!("d")),
                    (json!([5]), json!("e")),
                ],
            )
            .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "global.collect",
                        "name": "DATA",
                        "start": [2],
                        "end": [5],
                        "dir": "rev",
                        "limit": 2,
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], json!({"key": [4.0], "value": "d"}));
            assert_eq!(lines[1], json!({"key": [3.0], "value": "c"}));
        }

        #[tokio::test]
        async fn local_collect_streams_entries() {
            let state = test_state().await;
            let sess = create_session(&state);

            rpc(
            &state,
            &sess,
            json!({"op": "local.set", "name": "TEMP", "key": [1], "value": "x"}),
        )
        .await;
            rpc(
            &state,
            &sess,
            json!({"op": "local.set", "name": "TEMP", "key": [2], "value": "y"}),
        )
        .await;
            rpc(
            &state,
            &sess,
            json!({"op": "local.set", "name": "TEMP", "key": [3], "value": "z"}),
        )
        .await;

            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({"op": "local.collect", "name": "TEMP"}),
                )
                .await,
            )
            .await;

            // 4 entries: structural root (session prefix node) + 3 leaves
            assert_eq!(lines.len(), 4);
            assert_eq!(lines[0], json!({"key": [], "value": null}));
            assert_eq!(lines[1], json!({"key": [1.0], "value": "x"}));
            assert_eq!(lines[2], json!({"key": [2.0], "value": "y"}));
            assert_eq!(lines[3], json!({"key": [3.0], "value": "z"}));
        }

        #[tokio::test]
        async fn local_collect_isolates_sessions() {
            let state = test_state().await;
            let s1 = create_session(&state);
            let s2 = create_session(&state);

            rpc(
            &state,
            &s1,
            json!({"op": "local.set", "name": "X", "key": [1], "value": "s1"}),
        )
        .await;
            rpc(
            &state,
            &s2,
            json!({"op": "local.set", "name": "X", "key": [1], "value": "s2"}),
        )
        .await;

            let l1 = collect_lines(
                rpc(&state, &s1, json!({"op": "local.collect", "name": "X"}))
                    .await,
            )
            .await;
            let l2 = collect_lines(
                rpc(&state, &s2, json!({"op": "local.collect", "name": "X"}))
                    .await,
            )
            .await;

            // Each session sees its structural root + 1 leaf
            assert_eq!(l1.len(), 2);
            assert_eq!(l1[0], json!({"key": [], "value": null}));
            assert_eq!(l1[1], json!({"key": [1.0], "value": "s1"}));

            assert_eq!(l2.len(), 2);
            assert_eq!(l2[0], json!({"key": [], "value": null}));
            assert_eq!(l2[1], json!({"key": [1.0], "value": "s2"}));
        }

        #[tokio::test]
        async fn local_collect_with_limit_and_reverse() {
            let state = test_state().await;
            let sess = create_session(&state);

            rpc(
            &state,
            &sess,
            json!({"op": "local.set", "name": "T", "key": [1], "value": "a"}),
        )
        .await;
            rpc(
            &state,
            &sess,
            json!({"op": "local.set", "name": "T", "key": [2], "value": "b"}),
        )
        .await;
            rpc(
            &state,
            &sess,
            json!({"op": "local.set", "name": "T", "key": [3], "value": "c"}),
        )
        .await;

            // Reverse with limit `3`: highest keys first
            let lines = collect_lines(
                rpc(
                    &state,
                    &sess,
                    json!({
                        "op": "local.collect",
                        "name": "T",
                        "dir": "rev",
                        "limit": 3,
                    }),
                )
                .await,
            )
            .await;

            assert_eq!(lines.len(), 3);
            assert_eq!(lines[0], json!({"key": [3.0], "value": "c"}));
            assert_eq!(lines[1], json!({"key": [2.0], "value": "b"}));
            assert_eq!(lines[2], json!({"key": [1.0], "value": "a"}));
        }

        #[tokio::test]
        async fn ndjson_lines_are_newline_terminated() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(&state, &sess, "DATA", &[(json!([1]), json!("val"))])
                .await;

            let resp = rpc(
                &state,
                &sess,
                json!({"op": "global.collect", "name": "DATA"}),
            )
            .await;

            match resp {
                response::Response::Stream(s) => {
                    let stream = s.0;
                    pin_mut!(stream);
                    let chunk = stream.next().await.unwrap().unwrap();
                    assert!(chunk.ends_with(b"\n"));
                    assert_eq!(
                        chunk.iter().filter(|&&b| b == b'\n').count(),
                        1
                    );
                }
                _ => panic!("expected stream response"),
            }
        }

        #[tokio::test]
        async fn ndjson_each_line_is_valid_json() {
            let state = test_state().await;
            let sess = create_session(&state);

            seed_global(
                &state,
                &sess,
                "DATA",
                &[
                    (json!([1]), json!(true)),
                    (json!([2]), json!(42)),
                    (json!([3]), json!("hello")),
                    (json!([4]), json!(3.14)),
                ],
            )
            .await;

            let resp = rpc(
                &state,
                &sess,
                json!({"op": "global.collect", "name": "DATA"}),
            )
            .await;

            match resp {
                response::Response::Stream(s) => {
                    let stream = s.0;
                    pin_mut!(stream);
                    let mut count = 0;
                    while let Some(item) = stream.next().await {
                        let bytes = item.unwrap();
                        let line = bytes.strip_suffix(b"\n").unwrap();
                        let v: serde_json::Value =
                            serde_json::from_slice(line).unwrap();
                        assert!(v.is_object());
                        assert!(v.get("key").unwrap().is_array());
                        assert!(v.get("value").is_some());
                        count += 1;
                    }
                    assert_eq!(count, 4);
                }
                _ => panic!("expected stream response"),
            }
        }
    }
}
