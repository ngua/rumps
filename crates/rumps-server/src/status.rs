//! `GET /status` response types.

use rumps_storage::{
    BTreeStats, DatabaseStats, DirtyPageStats, StorageMetadata,
};
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Status {
    session_count: usize,
    #[serde(rename = "transaction-count")]
    txn_count: usize,
    root_count: usize,
    active_txns: usize,
    dirty: Option<Dirty>,
    storage: Option<Storage>,
    in_memory: bool,
    /// B-tree statistics; populated only when `rumps-storage` is compiled with
    /// the `debug` feature, otherwise all fields are defaults.
    btree: BTree,
}

impl Status {
    pub(crate) fn new(
        session_count: usize,
        txn_count: usize,
        db: DatabaseStats,
    ) -> Self {
        Self {
            session_count,
            txn_count,
            root_count: db.root_count,
            active_txns: db.active_txns,
            dirty: db.dirty.map(Dirty::from),
            storage: db.storage.map(Storage::from),
            in_memory: db.in_memory,
            btree: BTree::from(db.btree),
        }
    }
}

#[derive(Debug, Serialize)]
struct Dirty {
    writes: u64,
    flushes: u64,
}

impl From<DirtyPageStats> for Dirty {
    fn from(d: DirtyPageStats) -> Self {
        Self {
            writes: d.writes,
            flushes: d.flushes,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Storage {
    allocated_pages: u64,
    free_pages: u64,
    dirty_pages: usize,
    cache_size: usize,
}

impl From<StorageMetadata> for Storage {
    fn from(s: StorageMetadata) -> Self {
        Self {
            allocated_pages: s.allocated_pages,
            free_pages: s.free_pages,
            dirty_pages: s.dirty_pages,
            cache_size: s.cache_size,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
struct BTree {
    height: usize,
    node_count: usize,
    key_count: usize,
    avg_fill_factor: f64,
    memory_bytes: usize,
    splits: u64,
    merges: u64,
}

impl From<BTreeStats> for BTree {
    fn from(b: BTreeStats) -> Self {
        Self {
            height: b.height,
            node_count: b.node_count,
            key_count: b.key_count,
            avg_fill_factor: b.avg_fill_factor,
            memory_bytes: b.memory_bytes,
            splits: b.splits,
            merges: b.merges,
        }
    }
}
