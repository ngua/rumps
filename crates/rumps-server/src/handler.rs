//! Shared handler logic for global and local operations.

use std::iter;

use rumps_storage::{Database, Transaction};
use rumps_types::{DataStatus, Increment, Key, Name, Subscript, Value};

use crate::error::{Error, Result};
use crate::{response, session, wire, Id};

/// Abstraction over `Transaction`, `Database`, and session-scoped `Database`
/// for locals, allowing shared handler implementations for all namespaces.
pub(crate) trait Context {
    async fn get(&self, name: &Name, key: &Key) -> Result<Option<Value>>;
    async fn set(&self, name: &Name, key: &Key, val: Value) -> Result<()>;
    async fn increment(
        &self,
        name: &Name,
        key: &Key,
        by: Increment,
    ) -> Result<Value>;
    async fn kill(&self, name: &Name, key: &Key) -> Result<()>;
    async fn data(&self, name: &Name, key: &Key) -> Result<DataStatus>;
    async fn order(
        &self,
        name: &Name,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>>;
    async fn query(
        &self,
        name: &Name,
        after: Option<&Key>,
    ) -> Result<Option<Key>>;
}

// For read-only operations that do NOT require a `txn` token. Hence the
// `Error::TxnRequired`s for any operations that mutate the DB. Without this,
// one would need to create a dummy transaction just to read from the DB.
//
// This mirrors `rumps-storage` native Rust API, along with `Transaction`
// below.
impl Context for Database {
    async fn get(&self, name: &Name, key: &Key) -> Result<Option<Value>> {
        Ok(self.get(name, key).await?)
    }

    async fn set(&self, _: &Name, _: &Key, _: Value) -> Result<()> {
        Err(Error::TxnRequired)
    }

    async fn increment(
        &self,
        _: &Name,
        _: &Key,
        _: Increment,
    ) -> Result<Value> {
        Err(Error::TxnRequired)
    }

    async fn kill(&self, _: &Name, _: &Key) -> Result<()> {
        Err(Error::TxnRequired)
    }

    async fn data(&self, name: &Name, key: &Key) -> Result<DataStatus> {
        Ok(self.data(name, key).await?)
    }

    async fn order(
        &self,
        name: &Name,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        Ok(self.order(name, prefix, after).await?)
    }

    async fn query(
        &self,
        name: &Name,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        Ok(self.query(name, after).await?)
    }
}

impl Context for Transaction {
    async fn get(&self, name: &Name, key: &Key) -> Result<Option<Value>> {
        Ok(self.get(name, key).await?)
    }

    async fn set(&self, name: &Name, key: &Key, val: Value) -> Result<()> {
        Ok(self.set(name, key, val).await?)
    }

    async fn increment(
        &self,
        name: &Name,
        key: &Key,
        by: Increment,
    ) -> Result<Value> {
        Ok(self.increment(name, key, by).await?)
    }

    async fn kill(&self, name: &Name, key: &Key) -> Result<()> {
        Ok(self.kill(name, key).await?)
    }

    async fn data(&self, name: &Name, key: &Key) -> Result<DataStatus> {
        Ok(self.data(name, key).await?)
    }

    async fn order(
        &self,
        name: &Name,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        Ok(self.order(name, prefix, after).await?)
    }

    async fn query(
        &self,
        name: &Name,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        Ok(self.query(name, after).await?)
    }
}

/// Per-request handle binding a [`Context`] and variable name. Methods
/// accept wire types, convert to storage types for the operation, and
/// wrap the result in the appropriate [`response::Response`] variant.
pub(crate) struct Handler<'a, C> {
    ctx: &'a C,
    name: &'a Name,
}

impl<'a, C: Context> Handler<'a, C> {
    pub(crate) fn new(ctx: &'a C, name: &'a Name) -> Self {
        Self { ctx, name }
    }

    pub(crate) async fn get(
        &self,
        key: wire::Key,
    ) -> Result<response::Response> {
        let key = Key::from(key);
        let val = self.ctx.get(self.name, &key).await?;
        Ok(response::Response::Value(response::Value {
            value: val.map(wire::Value::from),
        }))
    }

    pub(crate) async fn set(
        &self,
        key: wire::Key,
        val: wire::Value,
    ) -> Result<response::Response> {
        let key = Key::from(key);
        self.ctx.set(self.name, &key, Value::from(val)).await?;
        Ok(response::Response::Ok(response::Ok {}))
    }

    pub(crate) async fn increment(
        &self,
        key: wire::Key,
        amt: wire::Increment,
    ) -> Result<response::Response> {
        let key = Key::from(key);
        let val = self
            .ctx
            .increment(self.name, &key, Increment::from(amt))
            .await?;
        Ok(response::Response::Increment(response::Increment {
            value: wire::Value::from(val),
        }))
    }

    pub(crate) async fn kill(
        &self,
        key: wire::Key,
    ) -> Result<response::Response> {
        let key = Key::from(key);
        self.ctx.kill(self.name, &key).await?;
        Ok(response::Response::Ok(response::Ok {}))
    }

    pub(crate) async fn data(
        &self,
        key: wire::Key,
    ) -> Result<response::Response> {
        let key = Key::from(key);
        let status = self.ctx.data(self.name, &key).await?;
        Ok(response::Response::Data(response::Data {
            status: wire::DataStatus::from(status),
        }))
    }

    pub(crate) async fn order(
        &self,
        prefix: wire::Key,
        after: Option<wire::Subscript>,
    ) -> Result<response::Response> {
        let prefix = Key::from(prefix);
        let after = after.map(Subscript::from);
        let next = self.ctx.order(self.name, &prefix, after.as_ref()).await?;
        Ok(response::Response::Order(response::Order {
            next: next.map(wire::Subscript::from),
        }))
    }

    pub(crate) async fn query(
        &self,
        after: Option<wire::Key>,
    ) -> Result<response::Response> {
        let after = after.map(Key::from);
        let next = self.ctx.query(self.name, after.as_ref()).await?;
        Ok(response::Response::Query(response::Query {
            next: next.map(wire::Key::from),
        }))
    }

    pub(crate) async fn list_globals(
        db: &Database,
    ) -> Result<response::Response> {
        let globals = db.list_globals().await;
        Ok(response::Response::ListGlobals(response::ListGlobals {
            globals,
        }))
    }
}

// All sessions share a single in-memory `Database` for locals. Isolation is
// achieved by keying on the session's monotonic internal ID: a user key
// `[A, B]` is stored as `[iid, A, B]`. This context handles the
// prepend/strip transparently so callers see only their own namespace.
pub(crate) struct LocalContext<'a> {
    db: &'a Database,
    mgr: &'a session::Manager,
    sid: Id<response::Session>,
    iid: u64,
}

impl<'a> LocalContext<'a> {
    pub(crate) fn new(
        db: &'a Database,
        mgr: &'a session::Manager,
        sid: Id<response::Session>,
        iid: u64,
    ) -> Self {
        Self { db, mgr, sid, iid }
    }

    fn prepend(&self, key: &Key) -> Key {
        iter::once(Subscript::from(self.iid as i64))
            .chain(key.iter().cloned())
            .collect()
    }

    // Removes the leading `iid` subscript. Returns `None` when the key
    // belongs to a different session, which happens when `query` runs
    // past the end of this session's keyspace.
    fn strip(&self, key: Key) -> Option<Key> {
        let pfx = Subscript::from(self.iid as i64);
        let ok = key.get(0) == Some(&pfx);
        ok.then(|| Vec::from(key).into_iter().skip(1).collect())
    }

    // Records that this session has written to `name`, so `destroy()` can
    // clean it up. The `if let` is intentional: if the session was reaped
    // between request start and here, the write already landed and the
    // reaper already cleaned up; silently skipping is correct.
    fn track(&self, name: &Name) {
        if let Some(mut sess) = self.mgr.get(&self.sid) {
            sess.locals.insert(name.name().into());
        }
    }
}

impl Context for LocalContext<'_> {
    async fn get(&self, name: &Name, key: &Key) -> Result<Option<Value>> {
        Ok(self.db.get(name, &self.prepend(key)).await?)
    }

    async fn set(&self, name: &Name, key: &Key, val: Value) -> Result<()> {
        self.db.set(name, &self.prepend(key), val).await?;
        self.track(name);
        Ok(())
    }

    async fn increment(
        &self,
        name: &Name,
        key: &Key,
        by: Increment,
    ) -> Result<Value> {
        let v = self.db.increment(name, &self.prepend(key), by).await?;
        self.track(name);
        Ok(v)
    }

    async fn kill(&self, name: &Name, key: &Key) -> Result<()> {
        self.db.kill(name, &self.prepend(key)).await?;
        self.track(name);
        Ok(())
    }

    async fn data(&self, name: &Name, key: &Key) -> Result<DataStatus> {
        Ok(self.db.data(name, &self.prepend(key)).await?)
    }

    // `order` returns a single subscript at a level, not a full key,
    // so the result doesn't carry the `iid` prefix and needs no stripping.
    async fn order(
        &self,
        name: &Name,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        Ok(self.db.order(name, &self.prepend(prefix), after).await?)
    }

    // `query` returns full key paths. We can't call `db.query(name, None)`
    // because the shared DB holds keys from ALL sessions; that would return
    // whichever session's key sorts first globally.
    //
    // Instead, `after: None` ("give me the first key") is handled by:
    //   1. Checking whether `[iid]` itself has a value (the user's empty key).
    //      If so, the answer is `Key::new()`.
    //   2. Otherwise, querying for the first key strictly after `[iid]`. If
    //      `strip` returns `None`, we've run past this session's range.
    //
    // `after: Some(k)` just prepends `iid`, queries, and strips.
    async fn query(
        &self,
        name: &Name,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        match after {
            Some(k) => {
                let r = self.db.query(name, Some(&self.prepend(k))).await?;
                Ok(r.and_then(|k| self.strip(k)))
            }
            None => {
                let pfx = self.prepend(&Key::new());
                let status = self.db.data(name, &pfx).await?;
                if matches!(status, DataStatus::HasValue | DataStatus::Both) {
                    Ok(Some(Key::new()))
                } else {
                    let r = self.db.query(name, Some(&pfx)).await?;
                    Ok(r.and_then(|k| self.strip(k)))
                }
            }
        }
    }
}
