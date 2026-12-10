//! Transaction-related types for the RUMPS database.
//!
//! # Overview
//!
//! RUMPS requires explicit transactions for all writes to persistent globals.
//! This module provides the fundamental types for managing transactions, including
//! unique identifiers, state tracking, and metadata for snapshot isolation.
//!
//! ## Transaction Model
//!
//! - **Explicit Transactions**: All writes to globals (`^NAME`) must occur within transactions
//! - **ACID Properties**: Atomicity, Consistency, Isolation, Durability
//! - **Snapshot Isolation**: Each transaction sees a consistent snapshot of the database
//! - **Auto-commit/rollback**: Transactions auto-commit on `Ok`, auto-rollback on `Err`
//! - **WAL Integration**: Transaction IDs are used in Write-Ahead Log records
//!
//! ## Key Types
//!
//! - [`TransactionId`]: Unique identifier for each transaction
//! - [`TransactionState`]: Lifecycle states (Active, Committed, Aborted)
//! - [`TransactionTimestamp`]: Logical timestamps for snapshot isolation
//! - [`IsolationLevel`]: Transaction isolation levels (currently only SnapshotIsolation)
//! - [`TransactionMetadata`]: Complete metadata for a transaction
//! - [`TransactionContext`]: Context passed to BTree operations
//!
//! ## Example Usage
//!
//! ```ignore
//! use rumps_storage::transaction::{TransactionId, TransactionState, TransactionMetadata, TransactionTimestamp};
//!
//! // Create a new transaction
//! let txn_id = TransactionId::from(1);
//! let start_ts = TransactionTimestamp::from(100);
//! let mut metadata = TransactionMetadata::new(txn_id, start_ts);
//!
//! // Transaction is initially active
//! assert!(metadata.state.is_active());
//!
//! // Commit the transaction
//! let commit_ts = TransactionTimestamp::from(101);
//! metadata = metadata.commit(commit_ts);
//! assert!(metadata.state.is_committed());
//! ```

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map};
use std::ops::{Bound, Deref};
use std::sync::Arc;
use std::sync::atomic::{self, AtomicU64};
use std::time::{Duration, Instant};
use std::{fmt, future, mem};

use futures::stream::{self, BoxStream, StreamExt, TryStreamExt};
use rumps_types::{
    Bounds, DataStatus, Dir, Error, Increment, Key, Name, Result, Scan,
    Subscript, Value,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

use crate::database::Database;
use crate::error::StorageError;
use crate::node::{NodeData, NodeId};
use crate::wal::WalRecord;

/// One stream of snapshot entries, with the next entry peeked.
struct SnapshotState<'a> {
    stream: BoxStream<'a, Result<(Key, Option<Value>)>>,
    next: Option<(Key, Option<Value>)>,
    error: Option<Error>,
    done: bool,
}

impl<'a> SnapshotState<'a> {
    /// Opens the snapshot of `name` for a scan in `dir` over `bounds`.
    ///
    /// A forward scan with `past` set starts after `past` and all of its
    /// descendants instead of at the start of `bounds`.
    async fn open(
        db: &'a Database,
        name: &'a Name,
        dir: Dir,
        bounds: Bounds,
        past: Option<Key>,
    ) -> Self {
        let res = match (dir, past) {
            (Dir::Forward, Some(p)) => db
                .collect_past(name, p, bounds.end().clone())
                .await
                .map(StreamExt::boxed),
            (Dir::Forward | Dir::Reverse, _) => db
                .collect(name, Scan::new(bounds, dir))
                .await
                .map(StreamExt::boxed),
        };
        match res {
            Ok(stream) => Self {
                stream,
                next: None,
                error: None,
                done: false,
            },
            Err(e) => Self {
                stream: stream::empty().boxed(),
                next: None,
                error: Some(e),
                done: true,
            },
        }
    }

    async fn advance(&mut self) {
        if self.next.is_none() && !self.done {
            match self.stream.next().await {
                None => {
                    self.done = true;
                }
                Some(Err(e)) => {
                    self.error = Some(e);
                }
                Some(Ok(entry)) => {
                    self.next = Some(entry);
                }
            }
        }
    }
}

/// Lazily merges the writes a transaction buffered for one name with its
/// snapshot, in scan order.
///
/// A buffered write at a key replaces the snapshot entry there. A buffered
/// kill hides the snapshot entries under its key: when the snapshot reaches
/// the first of them, it is reopened after the killed subtree, so none of
/// the entries a kill hides is read. Each snapshot entry costs one lookup
/// among the outer kills buffered for the name, and nothing when there are
/// none; each buffered write is visited once.
struct MergeState<'a> {
    db: &'a Database,
    name: &'a Name,
    /// The writes buffered for `name`, if any.
    writes: Option<OwnedRwLockReadGuard<BTreeMap<Name, Writes>, Writes>>,
    bounds: Bounds,
    dir: Dir,
    /// Forward only: the scan starts after this key and its descendants.
    past: Option<Key>,
    /// The last buffered key taken; `None` before the first.
    last: Option<Key>,
    /// The next buffered write in scan order, with the value it leaves at
    /// its key; `None` for a `Delete` or a `KillSubtree`.
    buffered: Option<(Key, Option<Value>)>,
    snapshot: SnapshotState<'a>,
}

impl MergeState<'_> {
    /// Advances to the next buffered write within the scan.
    ///
    /// Each lookup is a range lookup that starts at the last key taken and
    /// stops at the far bound, so the writes outside the scan are never
    /// visited.
    fn advance_buffered(&mut self) {
        let next = self.writes.as_deref().and_then(|w| match self.dir {
            Dir::Forward => {
                let lo = match (&self.last, &self.past) {
                    (Some(k), _) | (None, Some(k)) => Bound::Excluded(k),
                    (None, None) => self.bounds.start().as_ref(),
                };
                w.ops
                    .range::<Key, _>((lo, Bound::Unbounded))
                    .skip_while(|(k, _)| {
                        self.past.as_ref().is_some_and(|p| k.starts_with(p))
                    })
                    .take_while(|(k, _)| self.bounds.contains(k))
                    .next()
            }
            Dir::Reverse => {
                let hi = match &self.last {
                    Some(k) => Bound::Excluded(k),
                    None => self.bounds.end().as_ref(),
                };
                w.ops
                    .range::<Key, _>((Bound::Unbounded, hi))
                    .rev()
                    .take_while(|(k, _)| self.bounds.contains(k))
                    .next()
            }
        });
        self.buffered = next.map(|(k, op)| (k.clone(), op.value()));
        if let Some((k, _)) = &self.buffered {
            self.last = Some(k.clone());
        }
    }

    /// Yields the next merged entry.
    async fn next(&mut self) -> Option<Result<(Key, Option<Value>)>> {
        let mut out = None;
        let mut again = Some(());
        while again.take().is_some() {
            self.snapshot.advance().await;
            out = match self.snapshot.error.take() {
                Some(e) => Some(Err(e)),
                None => {
                    let kill = self
                        .snapshot
                        .next
                        .as_ref()
                        .and_then(|(k, _)| {
                            self.writes.as_deref().and_then(|w| w.covering(k))
                        })
                        .cloned();

                    match kill {
                        // The rest of the killed subtree is hidden, so the
                        // snapshot resumes after it
                        Some(c) => {
                            let (bounds, past) = match self.dir {
                                Dir::Forward => (self.bounds.clone(), Some(c)),
                                Dir::Reverse => (
                                    Bounds::new(
                                        self.bounds.start().clone(),
                                        Bound::Excluded(c),
                                    ),
                                    None,
                                ),
                            };
                            self.snapshot = SnapshotState::open(
                                self.db, self.name, self.dir, bounds, past,
                            )
                            .await;
                            again = Some(());
                            None
                        }
                        None => {
                            let step =
                                match (&self.buffered, &self.snapshot.next) {
                                    (None, None) => None,
                                    (Some(_), None) => Some(Ordering::Less),
                                    (None, Some(_)) => Some(Ordering::Greater),
                                    (Some((b, _)), Some((s, _))) => {
                                        Some(match self.dir {
                                            Dir::Forward => b.cmp(s),
                                            Dir::Reverse => s.cmp(b),
                                        })
                                    }
                                };

                            match step {
                                None => None,
                                Some(Ordering::Greater) => {
                                    self.snapshot.next.take().map(Ok)
                                }
                                Some(o) => {
                                    // A buffered write replaces the snapshot
                                    // entry at its key
                                    if o == Ordering::Equal {
                                        self.snapshot.next = None;
                                    }
                                    let item = self.buffered.take().and_then(
                                        |(k, v)| v.map(|v| (k, Some(v))),
                                    );
                                    self.advance_buffered();
                                    again = item.is_none().then_some(());
                                    item.map(Ok)
                                }
                            }
                        }
                    }
                }
            };
        }
        out
    }
}

/// A unique identifier for a database transaction.
///
/// Transaction IDs are monotonically increasing and are used throughout
/// the system for tracking operations in the Write-Ahead Log, managing
/// concurrent transactions, and ensuring consistency.
///
/// # Examples
///
/// ```ignore
/// use rumps_storage::transaction::TransactionId;
///
/// let txn1 = TransactionId::from(1);
/// let txn2 = TransactionId::from(2);
///
/// assert!(txn1 < txn2);
/// assert_eq!(*txn1, 1);
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
pub(crate) struct TransactionId(u64);

impl TransactionId {
    /// The implicit transaction ID.
    ///
    /// Used for single-transaction WAL logging when full multi-transaction
    /// support is not required.
    pub(crate) const IMPLICIT: Self = Self(0);
}

impl fmt::Display for TransactionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Txn({})", **self)
    }
}

impl From<u64> for TransactionId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<TransactionId> for u64 {
    fn from(id: TransactionId) -> Self {
        *id
    }
}

impl Deref for TransactionId {
    type Target = u64;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// The lifecycle state of a transaction.
///
/// Transactions progress through these states:
/// 1. **Active**: Transaction is in progress, can accept new operations
/// 2. **Committed**: Transaction has been successfully committed to the database
/// 3. **Aborted**: Transaction has been rolled back due to error or explicit abort
///
/// # Examples
///
/// ```ignore
/// use rumps_storage::transaction::TransactionState;
///
/// let state = TransactionState::Active;
/// assert!(state.is_active());
/// assert!(!state.is_terminal());
///
/// let state = TransactionState::Committed;
/// assert!(state.is_committed());
/// assert!(state.is_terminal());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TransactionState {
    /// Transaction is currently active and accepting operations.
    Active,
    /// Transaction has been successfully committed.
    Committed,
    /// Transaction has been aborted/rolled back.
    Aborted,
}

impl TransactionState {
    /// Returns `true` if the transaction is active.
    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }

    /// Returns `true` if the transaction has been committed.
    #[inline]
    pub(crate) fn is_committed(&self) -> bool {
        matches!(self, Self::Committed)
    }

    /// Returns `true` if the transaction has been aborted.
    #[inline]
    pub(crate) fn is_aborted(&self) -> bool {
        matches!(self, Self::Aborted)
    }

    /// Returns `true` if the transaction is in a terminal state (Committed or Aborted).
    #[inline]
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(self, Self::Committed | Self::Aborted)
    }
}

impl fmt::Display for TransactionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active => write!(f, "Active"),
            Self::Committed => write!(f, "Committed"),
            Self::Aborted => write!(f, "Aborted"),
        }
    }
}

/// A logical timestamp for snapshot isolation.
///
/// Timestamps are used to implement Multi-Version Concurrency Control (MVCC)
/// and snapshot isolation. Each transaction sees a consistent snapshot of
/// the database at its start timestamp.
///
/// # Examples
///
/// ```ignore
/// use rumps_storage::transaction::TransactionTimestamp;
///
/// let ts1 = TransactionTimestamp::from(100);
/// let ts2 = ts1.increment();
///
/// assert_eq!(u64::from(ts1), 100);
/// assert_eq!(u64::from(ts2), 101);
/// assert!(ts1 < ts2);
/// ```
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
pub(crate) struct TransactionTimestamp(u64);

impl TransactionTimestamp {
    /// Returns a new timestamp incremented by 1.
    #[inline]
    pub(crate) fn increment(&self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl fmt::Display for TransactionTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TS({})", self.0)
    }
}

impl From<u64> for TransactionTimestamp {
    fn from(ts: u64) -> Self {
        Self(ts)
    }
}

impl From<TransactionTimestamp> for u64 {
    fn from(ts: TransactionTimestamp) -> Self {
        ts.0
    }
}

/// Monotonically increasing epoch for snapshot-based garbage collection.
///
/// Each snapshot records its epoch at creation time. GC candidates
/// (old B-tree roots replaced by COW commits) are tagged with the
/// epoch at which they were superseded. A candidate is reclaimable
/// when its epoch is strictly less than the minimum epoch of all
/// active snapshots.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
pub(crate) struct Epoch(u64);

impl fmt::Display for Epoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Epoch({})", self.0)
    }
}

impl From<u64> for Epoch {
    fn from(e: u64) -> Self {
        Self(e)
    }
}

impl From<Epoch> for u64 {
    fn from(e: Epoch) -> Self {
        e.0
    }
}

impl Deref for Epoch {
    type Target = u64;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Transaction isolation level.
///
/// Defines the level of isolation between concurrent transactions.
/// Currently, RUMPS only supports Snapshot Isolation, but the enum
/// is designed for future extensibility.
///
/// # Examples
///
/// ```
/// use rumps_storage::IsolationLevel;
///
/// let level = IsolationLevel::default();
/// assert_eq!(level, IsolationLevel::SnapshotIsolation);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[derive(Default)]
pub enum IsolationLevel {
    /// Snapshot Isolation: Each transaction sees a consistent snapshot.
    ///
    /// This is the default and currently only supported level in RUMPS.
    /// Transactions read from a consistent snapshot taken at transaction
    /// start and conflicts are detected at commit time.
    #[default]
    SnapshotIsolation,
    // Future possibilities:
    // ReadCommitted,
    // RepeatableRead,
    // Serializable,
}

impl fmt::Display for IsolationLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SnapshotIsolation => write!(f, "SnapshotIsolation"),
        }
    }
}

/// Complete metadata for a transaction.
///
/// Contains all information about a transaction including its ID, state,
/// timestamps, and isolation level. This struct tracks the full lifecycle
/// of a transaction from creation through commit or abort.
///
/// # Examples
///
/// ```ignore
/// use rumps_storage::transaction::{TransactionId, TransactionMetadata, TransactionTimestamp};
///
/// // Create a new transaction
/// let id = TransactionId::from(1);
/// let start_ts = TransactionTimestamp::from(100);
/// let metadata = TransactionMetadata::new(id, start_ts);
///
/// // Initially active
/// assert!(metadata.state.is_active());
/// assert_eq!(metadata.commit_timestamp, None);
///
/// // Commit the transaction
/// let commit_ts = TransactionTimestamp::from(101);
/// let committed = metadata.commit(commit_ts);
/// assert!(committed.state.is_committed());
/// assert_eq!(committed.commit_timestamp, Some(commit_ts));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TransactionMetadata {
    /// Unique identifier for this transaction.
    pub(crate) id: TransactionId,
    /// Current state of the transaction.
    pub(crate) state: TransactionState,
    /// Timestamp when the transaction started (snapshot time).
    pub(crate) start_timestamp: TransactionTimestamp,
    /// Timestamp when the transaction was committed (if applicable).
    pub(crate) commit_timestamp: Option<TransactionTimestamp>,
    /// Isolation level for this transaction.
    pub(crate) isolation_level: IsolationLevel,
}

impl TransactionMetadata {
    /// Creates new metadata for an active transaction.
    pub(crate) fn new(
        id: TransactionId,
        start_timestamp: TransactionTimestamp,
    ) -> Self {
        Self {
            id,
            state: TransactionState::Active,
            start_timestamp,
            commit_timestamp: None,
            isolation_level: IsolationLevel::default(),
        }
    }

    /// Creates a new instance with the transaction committed.
    ///
    /// Returns a new `TransactionMetadata` with state set to `Committed`
    /// and the commit timestamp recorded.
    pub(crate) fn commit(mut self, timestamp: TransactionTimestamp) -> Self {
        self.state = TransactionState::Committed;
        self.commit_timestamp = Some(timestamp);
        self
    }

    /// Creates a new instance with the transaction aborted.
    ///
    /// Returns a new `TransactionMetadata` with state set to `Aborted`.
    pub(crate) fn abort(mut self) -> Self {
        self.state = TransactionState::Aborted;
        self.commit_timestamp = None;
        self
    }

    /// Returns the duration of the transaction if it has been committed.
    ///
    /// Returns `None` if the transaction is still active or was aborted.
    pub(crate) fn duration(&self) -> Option<u64> {
        self.commit_timestamp.map(|commit_ts| {
            u64::from(commit_ts).saturating_sub(u64::from(self.start_timestamp))
        })
    }
}

impl fmt::Display for TransactionMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Transaction {{ id: {}, state: {}, start: {}, commit: {:?}, isolation: {} }}",
            self.id,
            self.state,
            self.start_timestamp,
            self.commit_timestamp,
            self.isolation_level
        )
    }
}

/// A transaction context that tracks the current transaction state.
///
/// This is passed to BTree operations to enforce transaction semantics:
/// - Write operations (SET, KILL) require a transaction context
/// - Read operations (GET, DATA, ORDER) can optionally use a transaction context
///
/// Includes:
/// - Write buffers for uncommitted changes
/// - Snapshot isolation metadata
/// - Conflict detection state
/// - Links to the WAL
#[derive(Debug, Clone)]
pub struct TransactionContext {
    /// Unique transaction identifier
    pub(crate) id: TransactionId,

    /// The timestamp at which this transaction started (for snapshot isolation)
    pub(crate) start_timestamp: TransactionTimestamp,

    /// Wall-clock time when the transaction began
    pub(crate) start_time: Instant,

    /// Isolation level for this transaction
    pub(crate) isolation_level: IsolationLevel,
}

impl TransactionContext {
    /// Creates a new transaction context with the given ID and timestamp.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::TransactionContext;
    /// use rumps_storage::transaction::{TransactionId, TransactionTimestamp};
    ///
    /// let txn = TransactionContext::new(
    ///     TransactionId::from(1),
    ///     TransactionTimestamp::from(100),
    /// );
    ///
    /// assert_eq!(TransactionId::from(1), txn.id);
    /// ```
    pub(crate) fn new(
        id: TransactionId,
        start_timestamp: TransactionTimestamp,
    ) -> Self {
        Self {
            id,
            start_timestamp,
            start_time: Instant::now(),
            isolation_level: IsolationLevel::default(),
        }
    }
}

/// Default maximum concurrent transactions.
const DEFAULT_MAX_CONCURRENT_TRANSACTIONS: usize = 1024;

/// A committed transaction's write set, used for conflict detection.
#[derive(Debug, Clone)]
struct CommittedWriteSet {
    /// Timestamp when this transaction committed.
    commit_ts: TransactionTimestamp,
    /// Keys that were written by this transaction.
    keys: HashSet<(Name, Key)>,
}

/// Manages concurrent transactions and their lifecycles.
///
/// The `TransactionManager` is responsible for:
/// - Allocating unique transaction IDs
/// - Tracking active transactions
/// - Providing timestamps for snapshot isolation
/// - Validating transactions for conflicts at commit time
///
/// # Thread Safety
///
/// Uses atomics for simple counters (`next_txn_id`, `next_timestamp`) and
/// `RwLock` for collections requiring consistent reads/writes.
#[derive(Debug)]
pub(crate) struct TransactionManager {
    /// Monotonically increasing transaction ID counter.
    ///
    /// Uses `AtomicU64` with `Relaxed` ordering; we only need uniqueness,
    /// not ordering guarantees. Transaction IDs are opaque identifiers.
    next_txn_id: AtomicU64,

    /// Monotonically increasing timestamp for snapshot isolation.
    ///
    /// Uses `AtomicU64` with `Relaxed` ordering; relative ordering between
    /// transactions is established by `committed_writes` (which uses a lock).
    /// What matters is `commit_ts > start_ts` for the same transaction, which
    /// is guaranteed since both are fetched sequentially within the txn lifecycle.
    next_timestamp: AtomicU64,

    /// Currently active transactions (`txn_id` → metadata).
    active: RwLock<HashMap<TransactionId, TransactionMetadata>>,

    /// Write sets of recently committed transactions.
    ///
    /// Used for conflict detection: a transaction conflicts if it tries
    /// to write a key that was written by a transaction that committed
    /// after this transaction's start timestamp.
    committed_writes: RwLock<Vec<CommittedWriteSet>>,

    /// Maximum allowed concurrent transactions.
    max_concurrent: usize,
}

impl TransactionManager {
    /// Creates a new transaction manager with the specified limit.
    pub(crate) fn new(max_concurrent: usize) -> Self {
        Self {
            next_txn_id: AtomicU64::new(1), // 0 is reserved for IMPLICIT
            next_timestamp: AtomicU64::new(0),
            active: RwLock::new(HashMap::new()),
            committed_writes: RwLock::new(Vec::new()),
            max_concurrent,
        }
    }

    /// Allocates a new unique transaction ID (lock-free).
    pub(crate) fn allocate_txn_id(&self) -> TransactionId {
        TransactionId::from(
            self.next_txn_id.fetch_add(1, atomic::Ordering::Relaxed),
        )
    }

    /// Gets a new timestamp for snapshot isolation (lock-free).
    pub(crate) fn current_timestamp(&self) -> TransactionTimestamp {
        TransactionTimestamp::from(
            self.next_timestamp.fetch_add(1, atomic::Ordering::Relaxed),
        )
    }

    /// Registers a new transaction as active. Returns
    /// `TooManyConcurrentTransactions` if the limit is reached.
    pub(crate) async fn register(
        &self,
        metadata: TransactionMetadata,
    ) -> crate::error::Result<()> {
        let mut active = self.active.write().await;

        if active.len() >= self.max_concurrent {
            Err(StorageError::TooManyConcurrentTransactions {
                limit: self.max_concurrent,
            })
        } else {
            active.insert(metadata.id, metadata);
            Ok(())
        }
    }

    /// Marks a transaction as completed (committed).
    pub(crate) async fn complete(
        &self,
        txn_id: TransactionId,
    ) -> crate::error::Result<()> {
        let mut active = self.active.write().await;
        active.remove(&txn_id);
        Ok(())
    }

    /// Marks a transaction as aborted.
    pub(crate) async fn abort(
        &self,
        txn_id: TransactionId,
    ) -> crate::error::Result<()> {
        let mut active = self.active.write().await;
        active.remove(&txn_id);
        Ok(())
    }

    /// Checks if a transaction is currently active.
    pub(crate) async fn is_active(&self, txn_id: TransactionId) -> bool {
        let active = self.active.read().await;
        active.contains_key(&txn_id)
    }

    /// Validates that there are no write-write conflicts with other transactions.
    ///
    /// For snapshot isolation, a conflict occurs when this transaction tries
    /// to write a key that was written by another transaction that committed
    /// AFTER this transaction started.
    ///
    /// # First-Committer-Wins Rule
    ///
    /// If transaction A starts, then transaction B starts, both write to key X,
    /// and B commits first, then A will fail validation because B committed
    /// after A's start timestamp.
    pub(crate) async fn validate_no_conflicts(
        &self,
        txn_id: TransactionId,
        start_ts: TransactionTimestamp,
        write_set: &HashSet<(Name, Key)>,
    ) -> crate::error::Result<()> {
        let committed = self.committed_writes.read().await;

        // Check if any transaction that committed after our start timestamp
        // wrote to keys that we're trying to write (write-write conflict)
        committed
            .iter()
            .filter(|cws| cws.commit_ts > start_ts)
            .try_for_each(|cws| {
                let conflict =
                    write_set.iter().find(|key| cws.keys.contains(key));
                match conflict {
                    Some((name, key)) => Err(StorageError::WriteConflict {
                        txn_id: *txn_id,
                        name: name.clone(),
                        key: key.clone(),
                    }),
                    None => Ok(()),
                }
            })
    }

    /// Records a transaction's write set upon successful commit.
    ///
    /// This is called after validation passes but before the transaction
    /// is removed from the active set. Other transactions that started
    /// before this commit will check against this write set.
    pub(crate) async fn record_commit(
        &self,
        write_set: HashSet<(Name, Key)>,
    ) -> crate::error::Result<TransactionTimestamp> {
        let commit_ts = self.current_timestamp();

        // Only record if there were actual writes
        if !write_set.is_empty() {
            let mut committed = self.committed_writes.write().await;
            committed.push(CommittedWriteSet {
                commit_ts,
                keys: write_set,
            });
        }

        Ok(commit_ts)
    }

    /// Atomically validates a transaction's write set and reserves a commit slot.
    ///
    /// This combines validation and recording under a single write lock to
    /// prevent race conditions where two transactions both pass validation
    /// before either records their commit.
    ///
    /// Returns the commit timestamp and an index into `committed_writes` where
    /// the commit was recorded. If the commit needs to be rolled back (e.g.,
    /// apply_writes fails), call `rollback_commit` with this index.
    ///
    /// # First-Committer-Wins Rule
    ///
    /// If transaction A starts, then transaction B starts, both write to key X,
    /// and B commits first, then A will fail validation because B's commit
    /// will be recorded before A can validate.
    pub(crate) async fn validate_and_record(
        &self,
        txn_id: TransactionId,
        start_ts: TransactionTimestamp,
        write_set: HashSet<(Name, Key)>,
        conflict_strategy: ConflictStrategy,
    ) -> crate::error::Result<TransactionTimestamp> {
        // Pre-allocate commit timestamp before taking the write lock
        // to avoid nested lock acquisition
        let commit_ts = self.current_timestamp();

        // Early exit if nothing to validate/record
        if write_set.is_empty() {
            Ok(commit_ts)
        } else {
            // Take exclusive lock for atomic validation + recording
            let mut committed = self.committed_writes.write().await;

            // Validate: check for write-write conflicts with transactions
            // that committed after our start timestamp.
            // Skip validation for Overwrite strategy (last-write-wins).
            if conflict_strategy != ConflictStrategy::Overwrite {
                committed
                    .iter()
                    .filter(|cws| cws.commit_ts > start_ts)
                    .try_for_each(|cws| {
                        write_set
                            .iter()
                            .find(|key| cws.keys.contains(key))
                            .map_or(Ok(()), |(name, key)| {
                                Err(StorageError::WriteConflict {
                                    txn_id: *txn_id,
                                    name: name.clone(),
                                    key: key.clone(),
                                })
                            })
                    })?;
            }

            // Record immediately (still holding lock)
            committed.push(CommittedWriteSet {
                commit_ts,
                keys: write_set,
            });

            Ok(commit_ts)
        }
    }

    /// Cleans up old committed write sets that are no longer needed.
    ///
    /// A committed write set can be removed once all transactions that
    /// started before the commit have finished.
    pub(crate) async fn cleanup_old_commits(&self) {
        let active = self.active.read().await;

        // Find the oldest active transaction's start timestamp
        let oldest_start = active.values().map(|m| m.start_timestamp).min();

        drop(active);

        // Remove committed write sets older than the oldest active transaction
        if let Some(oldest) = oldest_start {
            let mut committed = self.committed_writes.write().await;
            committed.retain(|cws| cws.commit_ts >= oldest);
        } else {
            // No active transactions, clear all committed write sets
            let mut committed = self.committed_writes.write().await;
            committed.clear();
        }
    }

    /// Returns the number of currently active transactions.
    pub(crate) async fn active_count(&self) -> usize {
        self.active.read().await.len()
    }
}

impl Default for TransactionManager {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CONCURRENT_TRANSACTIONS)
    }
}

/// Strategy for handling transaction conflicts at commit time.
///
/// Defines how the system should respond when a transaction conflict
/// is detected during commit.
///
/// # Examples
///
/// ```
/// use rumps_storage::ConflictStrategy;
///
/// // Default is Abort
/// assert_eq!(ConflictStrategy::default(), ConflictStrategy::Abort);
///
/// // Overwrite bypasses conflict detection entirely
/// let overwrite = ConflictStrategy::Overwrite;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ConflictStrategy {
    /// Abort the transaction on conflict (default).
    #[default]
    Abort,
    /// Last-write-wins: bypass conflict detection entirely.
    Overwrite,
}

/// Builder for creating and configuring transactions.
///
/// Created via [`Database::build_transaction()`]. Provides a fluent API for
/// configuring transaction properties before execution.
///
/// # Retry Semantics
///
/// When `.retries(n)` is configured, the **commit phase** (not the entire
/// closure) is retried on retriable errors like `WriteConflict`. The closure
/// runs exactly once; only the final commit is retried.
///
/// For write-write conflicts with already-committed transactions, retries
/// will still fail (the conflict is permanent for that snapshot). For
/// transient errors, retries may help.
///
/// # Examples
///
/// ```
/// # tokio_test::block_on(async {
/// use rumps_storage::{Database, ConflictStrategy};
/// use rumps_types::{global, key, value};
///
/// let db = Database::in_memory()?;
///
/// // Simple transaction
/// db.build_transaction()
///     .conflict(ConflictStrategy::Overwrite)
///     .timeout(5000)
///     .begin(|txn| async move {
///         txn.set(&global!("DATA"), &key![1], value!("test")).await?;
///         Ok(())
///     })
///     .await?;
///
/// // With commit retries
/// db.build_transaction()
///     .retries(3)
///     .begin(|txn| async move {
///         txn.set(&global!("DATA"), &key![2], value!("retry")).await?;
///         Ok(())
///     })
///     .await?;
/// # Ok::<(), rumps_storage::Error>(())
/// # });
/// ```
///
/// [`Database::build_transaction()`]: crate::Database::build_transaction
#[derive(Clone)]
pub struct TransactionBuilder {
    db: Database,
    isolation: IsolationLevel,
    conflict_strategy: ConflictStrategy,
    timeout: Option<u64>,
    retry_count: u32,
}

impl fmt::Debug for TransactionBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransactionBuilder")
            .field("db", &"<Database>")
            .field("isolation", &self.isolation)
            .field("conflict_strategy", &self.conflict_strategy)
            .field("timeout", &self.timeout)
            .field("retry_count", &self.retry_count)
            .finish()
    }
}

/// Write operation types for the transaction write buffer.
///
/// Tracks different types of write operations that have been buffered
/// but not yet committed to the database.
#[derive(Debug, Clone)]
pub(crate) enum WriteOp {
    /// SET operation with new value.
    Set(NodeData),
    /// DELETE single key.
    Delete,
    /// KILL entire subtree.
    KillSubtree,
    /// KILL of the subtree at the key, followed by a SET of the key itself.
    KillSet(Value),
}

impl WriteOp {
    /// Returns the value this write leaves at its own key.
    fn value(&self) -> Option<Value> {
        match self {
            Self::Set(d) => d.value.clone(),
            Self::KillSet(v) => Some(v.clone()),
            Self::Delete | Self::KillSubtree => None,
        }
    }
}

/// The writes a transaction has buffered for one name.
///
/// A kill removes every write it supersedes, so a write still buffered
/// was made after every kill that covers it, and the buffer holds at most
/// one operation per key.
#[derive(Debug, Default)]
struct Writes {
    /// The buffered operations, in key order.
    ops: BTreeMap<Key, WriteOp>,
    /// The keys of the buffered kills, `KillSubtree` and `KillSet`, that no
    /// other buffered kill covers.
    ///
    /// These kills are disjoint, so the kill covering a key, if any, is the
    /// greatest one at or below it. A kill buffered under another one hides
    /// nothing more, so it is kept in `ops` but not here.
    kills: BTreeSet<Key>,
}

impl Writes {
    /// Returns the buffered kill that covers `key`: a kill of `key` itself
    /// or of one of its prefixes.
    fn covering(&self, key: &Key) -> Option<&Key> {
        self.kills
            .range::<Key, _>((Bound::Unbounded, Bound::Included(key)))
            .next_back()
            .filter(|c| key.starts_with(c))
    }

    /// Buffers a set of `key`. A set of a killed key keeps the kill, as a
    /// `KillSet`, so the subtree the kill hid stays hidden.
    fn set(&mut self, key: &Key, val: Value) {
        match self.ops.entry(key.clone()) {
            btree_map::Entry::Occupied(mut e) => {
                let op = match e.get() {
                    WriteOp::KillSubtree | WriteOp::KillSet(_) => {
                        WriteOp::KillSet(val)
                    }
                    WriteOp::Set(_) | WriteOp::Delete => {
                        WriteOp::Set(NodeData::with_value(val))
                    }
                };
                e.insert(op);
            }
            btree_map::Entry::Vacant(e) => {
                e.insert(WriteOp::Set(NodeData::with_value(val)));
            }
        }
    }

    /// Buffers a kill of `key`, removing every write it supersedes.
    ///
    /// The writes at `key` and beneath it form one contiguous range of
    /// `ops`, ending at the last key that starts with `key`, so the removal
    /// is a range removal. `key.prefix_upper_bound()` does not bound that
    /// range: when the last subscript of `key` has no successor, keys that
    /// are not descendants of `key` sort below it.
    fn kill(&mut self, key: &Key) {
        let outer = self.covering(key).is_none_or(|c| c == key);

        let last = self
            .ops
            .range::<Key, _>(key..)
            .take_while(|(k, _)| k.starts_with(key))
            .last()
            .map(|(k, _)| k.clone());
        if let Some(l) = last {
            self.ops.extract_if(key..=&l, |_, _| true).for_each(drop);
        }

        let last = self
            .kills
            .range::<Key, _>(key..)
            .take_while(|k| k.starts_with(key))
            .last()
            .cloned();
        if let Some(l) = last {
            self.kills.extract_if(key..=&l, |_| true).for_each(drop);
        }

        if outer {
            self.kills.insert(key.clone());
        }
        self.ops.insert(key.clone(), WriteOp::KillSubtree);
    }
}

/// Snapshot represents a consistent view of the database at a point in time.
///
/// Used for implementing snapshot isolation - each transaction sees
/// the database as it existed at the start of the transaction.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    /// The timestamp at which this snapshot was taken.
    pub(crate) timestamp: TransactionTimestamp,
    /// Root nodes at snapshot time (name → root mapping).
    ///
    /// In practice, this might reference:
    /// - Immutable B-tree roots at this timestamp (MVCC)
    /// - Or a copy-on-write data structure
    /// - Or version chains with timestamps
    pub(crate) roots: HashMap<Name, NodeId>,
}

/// An old B-tree root that was replaced by a COW commit and is
/// pending garbage collection.
///
/// After a transaction commits and swaps a global's root via CAS,
/// the previous root becomes a GC candidate. It is safe to reclaim
/// (deallocate the nodes reachable exclusively from `root`) once
/// `epoch` is strictly less than the minimum epoch of all active
/// snapshots.
#[derive(Debug, Clone)]
pub(crate) struct GcCandidate {
    /// The global whose root was replaced.
    pub(crate) name: Name,
    /// The old root `NodeId` that was superseded.
    pub(crate) root: NodeId,
    /// The epoch at which the replacement occurred.
    pub(crate) epoch: Epoch,
}

impl TransactionBuilder {
    /// Creates a new builder for the given database.
    pub(crate) fn new(db: Database) -> Self {
        Self {
            db,
            isolation: IsolationLevel::SnapshotIsolation,
            conflict_strategy: ConflictStrategy::Abort,
            timeout: None,
            retry_count: 0,
        }
    }

    /// Sets the isolation level for the transaction.
    pub fn isolation(mut self, lvl: IsolationLevel) -> Self {
        self.isolation = lvl;
        self
    }

    /// Sets the conflict resolution strategy.
    pub fn conflict(mut self, strategy: ConflictStrategy) -> Self {
        self.conflict_strategy = strategy;
        self
    }

    /// Sets a timeout in milliseconds for the transaction.
    pub fn timeout(mut self, ms: u64) -> Self {
        self.timeout = Some(ms);
        self
    }

    /// Sets the number of times to retry the commit on retriable errors.
    ///
    /// When configured, only the **commit phase** is retried; the closure
    /// runs exactly once. See the [struct-level docs](Self) for details.
    pub fn retries(mut self, cnt: u32) -> Self {
        self.retry_count = cnt;
        self
    }

    /// Begins a transaction and executes the given function.
    ///
    /// The transaction auto-commits if the closure returns `Ok`, and
    /// auto-rollbacks if it returns `Err`.
    ///
    /// If a timeout was configured via [`timeout()`], the entire transaction
    /// (including the user closure) will be cancelled if it exceeds the limit.
    ///
    /// [`timeout()`]: Self::timeout
    pub async fn begin<F, Fut, R>(self, f: F) -> Result<R>
    where
        F: FnOnce(Transaction) -> Fut,
        Fut: future::Future<Output = Result<R>>,
    {
        let ms = self.timeout;
        let retries = self.retry_count;
        let txn = self.start().await?;
        let t = txn.clone();
        txn.timed(ms, async {
            match f(t.clone()).await {
                Ok(result) => t
                    .commit_with_retry(retries)
                    .await
                    .map(|()| result)
                    .map_err(Error::from),
                Err(e) => {
                    let _ = t.rollback().await;
                    Err(e)
                }
            }
        })
        .await
    }

    /// Creates and initializes a new transaction with the configured settings.
    ///
    /// This is the low-level method used internally by [`begin`]. It returns
    /// a `Transaction` that must be manually committed or rolled back.
    ///
    /// When using `start()` directly, commit retries are NOT automatic.
    /// Use [`Transaction::commit_with_retry`] if you need retry behavior.
    ///
    /// [`begin`]: Self::begin
    pub async fn start(self) -> Result<Transaction> {
        let db = &self.db;

        // Allocate unique transaction ID from manager
        let id = db.txn_manager.allocate_txn_id();

        // Get current timestamp for snapshot isolation
        let start_ts = db.txn_manager.current_timestamp();

        // Register transaction with manager
        let metadata = TransactionMetadata::new(id, start_ts);
        db.txn_manager.register(metadata).await?;

        // Take snapshot of current database state
        let snapshot = Arc::new(Snapshot {
            timestamp: start_ts,
            roots: HashMap::new(),
        });

        // Calculate timeout deadline
        let timeout = self
            .timeout
            .map(|ms| Instant::now() + Duration::from_millis(ms));

        Ok(Transaction {
            id,
            state: Arc::new(RwLock::new(TransactionState::Active)),
            start_timestamp: start_ts,
            db: self.db,
            isolation: self.isolation,
            conflict_strategy: self.conflict_strategy,
            timeout,
            retry_count: self.retry_count,
            writes: Arc::new(RwLock::new(BTreeMap::new())),
            snapshot,
            start_time: Instant::now(),
            owner: true,
        })
    }
}

/// A database transaction providing ACID guarantees.
///
/// Transactions buffer all writes in memory and provide snapshot isolation
/// for reads. Changes are only visible to other transactions after commit.
///
/// # Usage
///
/// Transactions are typically created and managed through `Database::transaction()`:
///
/// ```
/// # tokio_test::block_on(async {
/// use rumps_storage::Database;
/// use rumps_types::{global, key, Value};
///
/// let db = Database::in_memory()?;
///
/// db.transaction(|txn| async move {
///     txn.set(&global!("DATA"), &key![1], Value::from("hello")).await?;
///
///     // Reads within transaction see buffered writes
///     let val = txn.get(&global!("DATA"), &key![1]).await?;
///     assert_eq!(val, Some(Value::from("hello")));
///
///     Ok(()) // Auto-commits on Ok
/// }).await?;
///
/// // After commit, values are visible outside the transaction
/// let val = db.get(&global!("DATA"), &key![1]).await?;
/// assert_eq!(val, Some(Value::from("hello")));
/// # Ok::<(), rumps_storage::Error>(())
/// # });
/// ```
pub struct Transaction {
    // Identity & Lifecycle
    id: TransactionId,
    state: Arc<RwLock<TransactionState>>,
    start_timestamp: TransactionTimestamp,

    // Database Reference
    db: Database,

    // Configuration (from builder)
    isolation: IsolationLevel,
    conflict_strategy: ConflictStrategy,
    timeout: Option<Instant>,
    retry_count: u32,

    // Write Buffering, per name
    writes: Arc<RwLock<BTreeMap<Name, Writes>>>,

    // Snapshot Data
    snapshot: Arc<Snapshot>,

    start_time: Instant,

    /// Whether this instance is the original (owning) handle. Only the owner
    /// aborts the transaction on drop; clones are passive references. This
    /// prevents the `Drop` impl from aborting a still-active transaction when
    /// a clone handed to a closure is dropped before the owner commits.
    owner: bool,
}

impl Clone for Transaction {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            state: Arc::clone(&self.state),
            start_timestamp: self.start_timestamp,
            db: self.db.clone(),
            isolation: self.isolation,
            conflict_strategy: self.conflict_strategy,
            timeout: self.timeout,
            retry_count: self.retry_count,
            writes: Arc::clone(&self.writes),
            snapshot: Arc::clone(&self.snapshot),
            start_time: self.start_time,
            owner: false,
        }
    }
}

// Public API
impl Transaction {
    /// Returns the configured retry count for this transaction.
    pub fn retry_count(&self) -> u32 {
        self.retry_count
    }

    /// Wraps an async operation in a timeout.
    ///
    /// If `ms` is `Some`, the future is wrapped in `tokio::time::timeout`.
    /// If `ms` is `None`, the future runs without a timeout.
    ///
    /// This is primarily exposed for the query layer (`rumps-query`), which
    /// uses [`TransactionBuilder::start`] and needs manual timeout handling.
    /// Users of [`TransactionBuilder::begin`] get timeout handling automatically.
    pub async fn timed<F, T, E>(
        &self,
        ms: Option<u64>,
        f: F,
    ) -> std::result::Result<T, E>
    where
        F: future::Future<Output = std::result::Result<T, E>>,
        E: From<StorageError>,
    {
        match ms {
            Some(ms) => tokio::time::timeout(Duration::from_millis(ms), f)
                .await
                .unwrap_or_else(|_| {
                    Err(StorageError::TransactionTimeout { ms }.into())
                }),
            None => f.await,
        }
    }

    /// Gets a value from the database within this transaction's context.
    ///
    /// Checks the write buffer for pending changes, then delegates to the
    /// database if not found in the buffer.
    ///
    /// # Transaction Semantics
    ///
    /// - A buffered write at `key` answers the read: a `Set` or `KillSet`
    ///   with its value, a `Delete` or `KillSubtree` with `None`
    /// - Otherwise the snapshot entry is hidden when a kill of `key` or of
    ///   one of its prefixes is buffered
    pub async fn get(&self, name: &Name, key: &Key) -> Result<Option<Value>> {
        let buffered = self.writes.read().await.get(name).and_then(|w| {
            w.ops
                .get(key)
                .map(WriteOp::value)
                .or_else(|| w.covering(key).map(|_| None))
        });

        match buffered {
            Some(v) => Ok(v),
            None => self.db.get(name, key).await,
        }
    }

    /// Sets a value in the transaction's write buffer.
    ///
    /// A set of a key killed in this transaction keeps the kill, so the
    /// descendants it removed stay removed. The change is not visible to
    /// other transactions until commit.
    pub async fn set(&self, name: &Name, key: &Key, val: Value) -> Result<()> {
        self.writes
            .write()
            .await
            .entry(name.clone())
            .or_default()
            .set(key, val);
        Ok(())
    }

    /// Atomically increments a numeric value at the given path.
    ///
    /// If the key does not exist, it is treated as `Value::Integer(0)`.
    /// Returns the new value after incrementing. Non-numeric values
    /// produce a `WrongValueType` error.
    pub async fn increment(
        &self,
        name: &Name,
        key: &Key,
        by: Increment,
    ) -> Result<Value> {
        let cur = self.get(name, key).await?;
        let val = cur.unwrap_or(Value::Integer(0));
        let new = val.increment(&by)?;
        self.set(name, key, new.clone()).await?;
        Ok(new)
    }

    /// Sets multiple values in the transaction's write buffer with a single lock.
    ///
    /// More efficient than calling `set` multiple times when inserting
    /// many key-value pairs, as it only acquires the write lock once.
    pub(crate) async fn set_many(
        &self,
        name: &Name,
        pairs: &[(Key, Value)],
    ) -> Result<()> {
        let mut writes = self.writes.write().await;
        let w = writes.entry(name.clone()).or_default();
        pairs.iter().for_each(|(k, v)| w.set(k, v.clone()));
        Ok(())
    }

    /// Kills a key and all its descendants in the transaction's write buffer.
    ///
    /// Every write this kill supersedes, buffered at `key` or beneath it, is
    /// removed first, so the buffer only ever holds writes that were made
    /// after the kills covering them.
    ///
    /// The deletion is not visible to other transactions until commit.
    pub async fn kill(&self, name: &Name, key: &Key) -> Result<()> {
        self.writes
            .write()
            .await
            .entry(name.clone())
            .or_default()
            .kill(key);
        Ok(())
    }

    /// Checks the data status of a node within this transaction's context.
    ///
    /// The status is read from the first two entries with a value at or
    /// beneath `key` in the merged view of `collect`, so it agrees with
    /// every other read: a buffered kill hides the snapshot entries under
    /// it, a buffered `Delete` hides only the snapshot value at its own key,
    /// and a buffered `Set` or `KillSet` contributes its key.
    pub async fn data(&self, name: &Name, key: &Key) -> Result<DataStatus> {
        let found: Vec<Key> = self
            .merged(name, Scan::forward(key.clone()..), None)
            .await
            .try_take_while(|(k, _)| future::ready(Ok(k.starts_with(key))))
            .try_filter_map(|(k, v)| future::ready(Ok(v.map(|_| k))))
            .take(2)
            .try_collect()
            .await?;

        let has_val = found.first().is_some_and(|k| k == key);
        let has_desc = found.iter().any(|k| k != key);

        Ok(match (has_val, has_desc) {
            (true, true) => DataStatus::Both,
            (true, false) => DataStatus::HasValue,
            (false, true) => DataStatus::HasDescendants,
            (false, false) => DataStatus::NoData,
        })
    }

    /// Returns the next full key in lexicographic order (MUMPS `$QUERY`).
    ///
    /// Unlike `$ORDER` which returns the next subscript at a specific level,
    /// `$QUERY` returns the complete path to the next node with a value.
    ///
    /// This is the first entry with a value after `after` in the merged
    /// view of `collect`.
    pub async fn query(
        &self,
        name: &Name,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        let start =
            after.map_or(Bound::Unbounded, |a| Bound::Excluded(a.clone()));
        self.merged(name, Scan::forward((start, Bound::Unbounded)), None)
            .await
            .try_filter_map(|(k, v)| future::ready(Ok(v.map(|_| k))))
            .try_next()
            .await
    }

    /// Returns the next subscript at a specific level (MUMPS `$ORDER`).
    ///
    /// Unlike `$QUERY` which returns the full key path, `$ORDER` returns just
    /// the next subscript value at the level defined by `prefix`.
    ///
    /// This is the subscript of the first entry with a value under `prefix`
    /// in the merged view of `collect`, after `prefix + [after]` and all of
    /// its descendants.
    pub async fn order(
        &self,
        name: &Name,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        let (scan, past) = match after {
            None => (
                Scan::forward((
                    Bound::Excluded(prefix.clone()),
                    Bound::Unbounded,
                )),
                None,
            ),
            Some(s) => {
                let mut k = prefix.clone();
                k.push(s.clone());
                (Scan::forward(..), Some(k))
            }
        };

        Ok(self
            .merged(name, scan, past)
            .await
            .try_take_while(|(k, _)| future::ready(Ok(k.starts_with(prefix))))
            .try_filter_map(|(k, v)| future::ready(Ok(v.map(|_| k))))
            .try_next()
            .await?
            .and_then(|k| k.get(prefix.len()).cloned()))
    }

    /// Creates a stream of `(Key, Option<Value>)` entries within this
    /// transaction's context.
    ///
    /// The stream merges the writes buffered for `name` with the snapshot.
    /// A buffered write at a key replaces the snapshot entry there, and a
    /// buffered kill hides the snapshot entries under its key without
    /// reading them: the snapshot is reopened after the killed subtree.
    ///
    /// While any write is buffered for `name`, the stream holds a read
    /// guard of the write buffer until it is dropped, so buffering a write
    /// in the same transaction blocks until then.
    pub async fn collect<'a>(
        &'a self,
        name: &'a Name,
        scan: impl Into<Scan>,
    ) -> Result<
        impl futures::stream::Stream<Item = Result<(Key, Option<Value>)>>
        + Send
        + 'a,
    > {
        Ok(self.merged(name, scan.into(), None).await)
    }
}

// Internal methods
impl Transaction {
    /// Commits the transaction, applying all buffered writes to the database.
    ///
    /// This validates the transaction for conflicts, logs all of its writes
    /// to globals in one WAL batch, applies them through the database layer,
    /// and flushes to disk.
    ///
    /// # Commit Protocol (Phase 4: Concurrent Transaction Commits)
    ///
    /// 1. Build write set from buffered writes
    /// 2. Atomically validate + record (brief serialization point)
    /// 3. Append the WAL records of every write to a global, followed by
    ///    `TxnCommit`, with one `append_batch`
    /// 4. Apply writes in parallel (grouped by Name)
    /// 5. Flush (group commit batches concurrent flushes)
    ///
    /// The atomic validate+record step prevents race conditions where two
    /// transactions both pass validation before either records their commit.
    ///
    /// Fails if the transaction has already been committed/aborted, or if
    /// conflict detection rejects it.
    pub async fn commit(self) -> crate::error::Result<()> {
        // Check transaction state
        {
            let state = self.state.read().await;
            match *state {
                TransactionState::Active => {}
                TransactionState::Committed => {
                    Self::err("Transaction already committed")?
                }
                TransactionState::Aborted => {
                    Self::err("Transaction already aborted")?
                }
            }
        }

        // Build write set for conflict detection
        let write_set: HashSet<(Name, Key)> = {
            let writes = self.writes.read().await;
            writes
                .iter()
                .flat_map(|(n, w)| w.ops.keys().map(|k| (n.clone(), k.clone())))
                .collect()
        };

        // Atomically validate and record (brief serialization point).
        // This prevents race conditions where two transactions both pass
        // validation before either records their commit.
        self.db
            .txn_manager
            .validate_and_record(
                self.id,
                self.start_timestamp,
                write_set,
                self.conflict_strategy,
            )
            .await?;

        // Apply all buffered writes using transaction-aware methods.
        // Group by Name to avoid concurrent modifications to the same B-tree.
        // Writes within each Name are applied sequentially; different Names run in parallel.
        //
        // Drain the write buffer to take ownership without cloning. This is safe
        // because commit is terminal; the buffer is never accessed after commit.
        let by_name: BTreeMap<Name, BTreeMap<Key, WriteOp>> = {
            let mut writes = self.writes.write().await;
            mem::take(&mut *writes)
                .into_iter()
                .map(|(n, w)| (n, w.ops))
                .collect()
        };

        let db = self.db.clone();
        let txn_id = self.id;
        let start_ts = self.start_timestamp;

        // Log every write to a global, then `TxnCommit`, as one batch before
        // applying any of them. A `KillSet` is a `Kill` followed by a `Set`
        // of its key, the order in which it is applied.
        let global_ops = || {
            by_name
                .iter()
                .filter(|(n, _)| matches!(n, Name::Global(_)))
                .flat_map(|(n, ops)| ops.iter().map(move |(k, op)| (n, k, op)))
        };
        // One record per write, two for a `KillSet`, plus the `TxnCommit`
        let n_recs = global_ops()
            .map(|(_, _, op)| match op {
                WriteOp::KillSet(_) => 2,
                WriteOp::Set(_) | WriteOp::Delete | WriteOp::KillSubtree => 1,
            })
            .sum::<usize>();
        let wrote_global = n_recs > 0;
        let buf = Vec::with_capacity(n_recs + usize::from(wrote_global));
        let mut recs = global_ops().try_fold(buf, |mut recs, (n, k, op)| {
            let (kill, val) = match op {
                WriteOp::Set(data) => {
                    let val = data.value.clone().ok_or_else(|| {
                        StorageError::InvalidConfiguration(
                            "Set operation has no value".into(),
                        )
                    })?;
                    (false, Some(val))
                }
                WriteOp::KillSubtree | WriteOp::Delete => (true, None),
                WriteOp::KillSet(val) => (true, Some(val.clone())),
            };
            recs.extend(kill.then(|| WalRecord::Kill {
                txn_id,
                name: n.clone(),
                key: k.clone(),
            }));
            recs.extend(val.map(|value| WalRecord::Set {
                txn_id,
                name: n.clone(),
                key: k.clone(),
                value,
            }));
            Ok::<_, StorageError>(recs)
        })?;
        recs.extend(wrote_global.then_some(WalRecord::TxnCommit { txn_id }));
        self.db.wal_append_batch(recs).await?;

        // Process each Name's writes sequentially, but run Names in parallel
        stream::iter(by_name.into_iter())
            .map(|(name, ops)| {
                let db = db.clone();
                async move {
                    // Sequential within this Name (same B-tree)
                    let name = Arc::new(name);
                    stream::iter(ops.into_iter().map(Ok))
                        .try_for_each(|(key, write_op)| {
                            let db = db.clone();
                            let name = Arc::clone(&name);
                            async move {
                                match write_op {
                                    WriteOp::Set(data) => {
                                        let val = data.value.ok_or_else(|| {
                                            StorageError::InvalidConfiguration(
                                                "Set operation has no value".into(),
                                            )
                                        })?;
                                        db.set_with_txn(&name, &key, val, txn_id, start_ts)
                                            .await
                                    }
                                    WriteOp::KillSubtree | WriteOp::Delete => {
                                        db.kill_with_txn(&name, &key, txn_id, start_ts).await
                                    }
                                    // The kill first, then the value it
                                    // leaves at its own key
                                    WriteOp::KillSet(val) => {
                                        db.kill_with_txn(&name, &key, txn_id, start_ts)
                                            .await?;
                                        db.set_with_txn(&name, &key, val, txn_id, start_ts)
                                            .await
                                    }
                                }
                            }
                        })
                        .await
                }
            })
            .buffer_unordered(16)
            .try_for_each(|()| future::ready(Ok(())))
            .await?;

        // Sync the WAL as the sync mode requires and flush (group commit
        // batches concurrent flushes)
        self.db.flush().await?;

        // Unregister transaction from manager and cleanup old commits
        self.db.txn_manager.complete(self.id).await?;
        self.db.txn_manager.cleanup_old_commits().await;

        // Update state to Committed
        {
            let mut state = self.state.write().await;
            *state = TransactionState::Committed;
        }

        Ok(())
    }

    /// Commits the transaction with retries on retriable errors.
    ///
    /// Like [`commit`](Self::commit), but retries the commit on retriable
    /// errors (e.g., `WriteConflict`, `TransactionTimeout`) up to the
    /// specified number of times.
    ///
    /// Since `Transaction` is `Clone` with shared `Arc` state, cloning for
    /// each retry attempt is cheap and shares the same underlying buffers.
    pub(crate) async fn commit_with_retry(
        self,
        retries: u32,
    ) -> crate::error::Result<()> {
        let mut cur = Some(self);
        let mut left = retries;
        let mut out = Ok(());
        while let Some(tx) = cur.take() {
            let t = tx.clone();
            out = match tx.commit().await {
                Err(e) if e.is_retriable() && left > 0 => {
                    left -= 1;
                    cur = Some(t);
                    Ok(())
                }
                r => r,
            };
        }
        out
    }

    /// Rolls back the transaction, discarding all buffered writes.
    ///
    /// This is automatically called when a transaction is dropped without
    /// being committed.
    pub async fn rollback(self) -> crate::error::Result<()> {
        // Check transaction state
        {
            let state = self.state.read().await;
            match *state {
                TransactionState::Active => {}
                TransactionState::Committed => {
                    Self::err("Cannot rollback committed transaction")?
                }
                TransactionState::Aborted => {
                    // Already aborted, this is a no-op
                    {}
                }
            }
        }

        // Discard all buffered writes
        {
            let mut writes = self.writes.write().await;
            writes.clear();
        }

        // Unregister transaction from manager
        self.db.txn_manager.abort(self.id).await?;

        // Update state to Aborted
        {
            let mut state = self.state.write().await;
            *state = TransactionState::Aborted;
        }

        Ok(())
    }

    /// Finishes the transaction based on the result: commits on `Ok`, rolls
    /// back on `Err`.
    ///
    /// This is a convenience method for the common pattern of executing a body
    /// and then committing or rolling back based on whether it succeeded.
    pub async fn finish<T, E>(
        self,
        result: std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<crate::error::StorageError>,
    {
        match result {
            Ok(val) => {
                self.commit_with_retry(0).await?;
                Ok(val)
            }
            Err(e) => {
                let _ = self.rollback().await;
                Err(e)
            }
        }
    }

    /// Finishes a transaction with commit retries.
    ///
    /// Like [`finish`](Self::finish), but retries the commit on retriable
    /// errors up to the specified number of times.
    pub async fn finish_with_retry<T, E>(
        self,
        result: std::result::Result<T, E>,
        retries: u32,
    ) -> std::result::Result<T, E>
    where
        E: From<crate::error::StorageError>,
    {
        match result {
            Ok(val) => {
                self.commit_with_retry(retries).await?;
                Ok(val)
            }
            Err(e) => {
                let _ = self.rollback().await;
                Err(e)
            }
        }
    }

    /// Helper to create an error.
    fn err<T>(msg: &str) -> crate::error::Result<T> {
        Err(StorageError::InvalidConfiguration(msg.into()))
    }

    /// Merges the writes buffered for `name` with the snapshot over `scan`;
    /// every transaction read is built on it.
    ///
    /// A forward scan with `past` set starts after `past` and all of its
    /// descendants instead of at its start bound.
    async fn merged<'a>(
        &'a self,
        name: &'a Name,
        scan: Scan,
        past: Option<Key>,
    ) -> BoxStream<'a, Result<(Key, Option<Value>)>> {
        let guard = Arc::clone(&self.writes).read_owned().await;
        let writes = OwnedRwLockReadGuard::try_map(guard, |w| w.get(name)).ok();
        let dir = scan.dir();
        let bounds = scan.bounds().clone();
        let snapshot = SnapshotState::open(
            &self.db,
            name,
            dir,
            bounds.clone(),
            past.clone(),
        )
        .await;

        let mut state = MergeState {
            db: &self.db,
            name,
            writes,
            bounds,
            dir,
            past,
            last: None,
            buffered: None,
            snapshot,
        };
        state.advance_buffered();

        stream::unfold(state, |mut s| async move {
            s.next().await.map(|item| (item, s))
        })
        .boxed()
    }
}

/// Only the owning handle aborts on drop; clones are passive. See the
/// `Clone` impl and the `owner` field.
impl Drop for Transaction {
    fn drop(&mut self) {
        if self.owner
            && self
                .state
                .try_read()
                .is_ok_and(|s| *s == TransactionState::Active)
        {
            if let Ok(mut s) = self.state.try_write() {
                *s = TransactionState::Aborted;
            }
            let mgr = self.db.txn_manager.clone();
            let id = self.id;
            tokio::spawn(async move {
                let _ = mgr.abort(id).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tests from rumps-types/src/transaction.rs

    #[test]
    fn test_transaction_id_creation() {
        let id1 = TransactionId::from(1);
        let id2 = TransactionId::from(2);

        assert_eq!(u64::from(id1), 1);
        assert_eq!(u64::from(id2), 2);
        assert!(id1 < id2);
    }

    #[test]
    fn test_transaction_id_from_u64() {
        let id: TransactionId = 42u64.into();
        assert_eq!(u64::from(id), 42);
    }

    #[test]
    fn test_transaction_id_display() {
        let id = TransactionId::from(123);
        assert_eq!(id.to_string(), "Txn(123)");
    }

    #[test]
    fn test_transaction_id_ordering() {
        let ids: Vec<TransactionId> = vec![5, 1, 3, 2, 4]
            .into_iter()
            .map(TransactionId::from)
            .collect();

        let mut sorted = ids.clone();
        sorted.sort();

        let expected: Vec<TransactionId> =
            (1..=5).map(TransactionId::from).collect();
        assert_eq!(sorted, expected);
    }

    #[test]
    fn test_transaction_state_checks() {
        let active = TransactionState::Active;
        assert!(active.is_active());
        assert!(!active.is_committed());
        assert!(!active.is_aborted());
        assert!(!active.is_terminal());

        let committed = TransactionState::Committed;
        assert!(!committed.is_active());
        assert!(committed.is_committed());
        assert!(!committed.is_aborted());
        assert!(committed.is_terminal());

        let aborted = TransactionState::Aborted;
        assert!(!aborted.is_active());
        assert!(!aborted.is_committed());
        assert!(aborted.is_aborted());
        assert!(aborted.is_terminal());
    }

    #[test]
    fn test_transaction_state_display() {
        assert_eq!(TransactionState::Active.to_string(), "Active");
        assert_eq!(TransactionState::Committed.to_string(), "Committed");
        assert_eq!(TransactionState::Aborted.to_string(), "Aborted");
    }

    #[test]
    fn test_transaction_timestamp_creation() {
        let ts1 = TransactionTimestamp::from(100);
        let ts2 = TransactionTimestamp::from(200);

        assert_eq!(u64::from(ts1), 100);
        assert_eq!(u64::from(ts2), 200);
        assert!(ts1 < ts2);
    }

    #[test]
    fn test_transaction_timestamp_increment() {
        let ts1 = TransactionTimestamp::from(100);
        let ts2 = ts1.increment();
        let ts3 = ts2.increment();

        assert_eq!(u64::from(ts1), 100);
        assert_eq!(u64::from(ts2), 101);
        assert_eq!(u64::from(ts3), 102);
    }

    #[test]
    fn test_transaction_timestamp_increment_overflow() {
        let ts = TransactionTimestamp::from(u64::MAX);
        let next = ts.increment();
        // Should saturate at max value
        assert_eq!(u64::from(next), u64::MAX);
    }

    #[test]
    fn test_transaction_timestamp_display() {
        let ts = TransactionTimestamp::from(999);
        assert_eq!(ts.to_string(), "TS(999)");
    }

    #[test]
    fn test_transaction_timestamp_ordering() {
        let timestamps: Vec<TransactionTimestamp> = vec![50, 10, 30, 20, 40]
            .into_iter()
            .map(TransactionTimestamp::from)
            .collect();

        let mut sorted = timestamps.clone();
        sorted.sort();

        let expected: Vec<TransactionTimestamp> = vec![10, 20, 30, 40, 50]
            .into_iter()
            .map(TransactionTimestamp::from)
            .collect();
        assert_eq!(sorted, expected);
    }

    #[test]
    fn test_isolation_level_default() {
        let level = IsolationLevel::default();
        assert_eq!(level, IsolationLevel::SnapshotIsolation);
    }

    #[test]
    fn test_isolation_level_display() {
        let level = IsolationLevel::SnapshotIsolation;
        assert_eq!(level.to_string(), "SnapshotIsolation");
    }

    #[test]
    fn test_transaction_metadata_creation() {
        let id = TransactionId::from(1);
        let start_ts = TransactionTimestamp::from(100);
        let metadata = TransactionMetadata::new(id, start_ts);

        assert_eq!(metadata.id, id);
        assert_eq!(metadata.state, TransactionState::Active);
        assert_eq!(metadata.start_timestamp, start_ts);
        assert_eq!(metadata.commit_timestamp, None);
        assert_eq!(metadata.isolation_level, IsolationLevel::SnapshotIsolation);
    }

    #[test]
    fn test_transaction_metadata_commit() {
        let id = TransactionId::from(1);
        let start_ts = TransactionTimestamp::from(100);
        let commit_ts = TransactionTimestamp::from(150);

        let metadata = TransactionMetadata::new(id, start_ts);
        let committed = metadata.commit(commit_ts);

        assert_eq!(committed.state, TransactionState::Committed);
        assert_eq!(committed.commit_timestamp, Some(commit_ts));
        assert!(committed.state.is_terminal());
    }

    #[test]
    fn test_transaction_metadata_abort() {
        let id = TransactionId::from(1);
        let start_ts = TransactionTimestamp::from(100);

        let metadata = TransactionMetadata::new(id, start_ts);
        let aborted = metadata.abort();

        assert_eq!(aborted.state, TransactionState::Aborted);
        assert_eq!(aborted.commit_timestamp, None);
        assert!(aborted.state.is_terminal());
    }

    #[test]
    fn test_transaction_metadata_duration() {
        let id = TransactionId::from(1);
        let start_ts = TransactionTimestamp::from(100);
        let commit_ts = TransactionTimestamp::from(150);

        let metadata = TransactionMetadata::new(id, start_ts);

        // No duration for active transaction
        assert_eq!(metadata.duration(), None);

        // Duration available after commit
        let committed = metadata.clone().commit(commit_ts);
        assert_eq!(committed.duration(), Some(50));

        // No duration for aborted transaction
        let aborted = metadata.abort();
        assert_eq!(aborted.duration(), None);
    }

    #[test]
    fn test_transaction_metadata_display() {
        let id = TransactionId::from(1);
        let start_ts = TransactionTimestamp::from(100);
        let metadata = TransactionMetadata::new(id, start_ts);

        let display = metadata.to_string();
        assert!(display.contains("id: Txn(1)"));
        assert!(display.contains("state: Active"));
        assert!(display.contains("start: TS(100)"));
        assert!(display.contains("commit: None"));
        assert!(display.contains("isolation: SnapshotIsolation"));
    }

    #[test]
    fn test_serialization_roundtrip() {
        // Test TransactionId
        let id = TransactionId::from(42);
        let serialized = bincode::serialize(&id).unwrap();
        let deserialized: TransactionId =
            bincode::deserialize(&serialized).unwrap();
        assert_eq!(id, deserialized);

        // Test TransactionState
        let state = TransactionState::Committed;
        let serialized = bincode::serialize(&state).unwrap();
        let deserialized: TransactionState =
            bincode::deserialize(&serialized).unwrap();
        assert_eq!(state, deserialized);

        // Test TransactionTimestamp
        let ts = TransactionTimestamp::from(999);
        let serialized = bincode::serialize(&ts).unwrap();
        let deserialized: TransactionTimestamp =
            bincode::deserialize(&serialized).unwrap();
        assert_eq!(ts, deserialized);

        // Test IsolationLevel
        let level = IsolationLevel::SnapshotIsolation;
        let serialized = bincode::serialize(&level).unwrap();
        let deserialized: IsolationLevel =
            bincode::deserialize(&serialized).unwrap();
        assert_eq!(level, deserialized);

        // Test TransactionMetadata
        let metadata = TransactionMetadata::new(
            TransactionId::from(1),
            TransactionTimestamp::from(100),
        );
        let serialized = bincode::serialize(&metadata).unwrap();
        let deserialized: TransactionMetadata =
            bincode::deserialize(&serialized).unwrap();
        assert_eq!(metadata, deserialized);
    }

    #[test]
    fn test_edge_cases() {
        // Test with zero values
        let id_zero = TransactionId::from(0);
        assert_eq!(u64::from(id_zero), 0);

        let ts_zero = TransactionTimestamp::from(0);
        assert_eq!(u64::from(ts_zero), 0);

        // Test with max values
        let id_max = TransactionId::from(u64::MAX);
        assert_eq!(u64::from(id_max), u64::MAX);

        let ts_max = TransactionTimestamp::from(u64::MAX);
        assert_eq!(u64::from(ts_max), u64::MAX);

        // Test increment at max doesn't panic (uses saturating_add)
        let ts_overflow = ts_max.increment();
        assert_eq!(u64::from(ts_overflow), u64::MAX);
    }

    #[test]
    fn test_transaction_id_hash() {
        use std::collections::HashMap;

        let id1 = TransactionId::from(1);
        let id2 = TransactionId::from(2);
        let id1_copy = TransactionId::from(1);

        let mut map = HashMap::new();
        map.insert(id1, "txn1");
        map.insert(id2, "txn2");

        assert_eq!(map.get(&id1_copy), Some(&"txn1"));
        assert_eq!(map.get(&id2), Some(&"txn2"));
    }

    // Tests from rumps-storage/src/transaction.rs

    #[test]
    fn test_transaction_context_creation() {
        let id = TransactionId::from(1);
        let ts = TransactionTimestamp::from(100);
        let ctx = TransactionContext::new(id, ts);

        assert_eq!(ctx.id, id);
        assert_eq!(ctx.start_timestamp, ts);
        assert_eq!(ctx.isolation_level, IsolationLevel::SnapshotIsolation);
    }

    /// Tests for `Transaction::order` ($ORDER semantics).
    mod order_tests {
        use rumps_types::{Subscript, global, key, value};

        use crate::Database;

        #[tokio::test]
        async fn buffered_set_visible() {
            let db = Database::in_memory().unwrap();
            let name = global!("TEST");

            db.transaction(|txn| async move {
                // Buffer some writes (not yet committed)
                txn.set(&name, &key![1, "A"], value!(1)).await?;
                txn.set(&name, &key![1, "B"], value!(2)).await?;
                txn.set(&name, &key![2, "C"], value!(3)).await?;

                // order at root level should see buffered subscripts
                let sub = txn.order(&name, &key![], None).await?;
                assert_eq!(sub, Some(Subscript::from(1)));

                let sub = txn
                    .order(&name, &key![], Some(&Subscript::from(1)))
                    .await?;
                assert_eq!(sub, Some(Subscript::from(2)));

                let sub = txn
                    .order(&name, &key![], Some(&Subscript::from(2)))
                    .await?;
                assert!(sub.is_none());

                // order at nested level
                let sub = txn.order(&name, &key![1], None).await?;
                assert_eq!(sub, Some(Subscript::from("A")));

                let sub = txn
                    .order(&name, &key![1], Some(&Subscript::from("A")))
                    .await?;
                assert_eq!(sub, Some(Subscript::from("B")));

                Ok(())
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn buffered_kill_skipped() {
            let db = Database::in_memory().unwrap();
            let name = global!("TEST");

            // First commit some data
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1, "A"], value!(1)).await?;
                    txn.set(&n, &key![1, "B"], value!(2)).await?;
                    txn.set(&n, &key![1, "C"], value!(3)).await?;
                    Ok(())
                }
            })
            .await
            .unwrap();

            // Now kill "B" in a new transaction and verify order skips it
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.kill(&n, &key![1, "B"]).await?;

                    // Should skip "B"
                    let sub = txn.order(&n, &key![1], None).await?;
                    assert_eq!(sub, Some(Subscript::from("A")));

                    let sub = txn
                        .order(&n, &key![1], Some(&Subscript::from("A")))
                        .await?;
                    assert_eq!(sub, Some(Subscript::from("C"))); // "B" skipped

                    let sub = txn
                        .order(&n, &key![1], Some(&Subscript::from("C")))
                        .await?;
                    assert!(sub.is_none());

                    Ok(())
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn kill_subtree_excluded() {
            let db = Database::in_memory().unwrap();
            let name = global!("TEST");

            // Commit data under multiple subscripts
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1, "X"], value!(1)).await?;
                    txn.set(&n, &key![2, "Y"], value!(2)).await?;
                    txn.set(&n, &key![3, "Z"], value!(3)).await?;
                    Ok(())
                }
            })
            .await
            .unwrap();

            // Kill subscript 2's subtree
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.kill(&n, &key![2]).await?;

                    // order should skip subscript 2
                    let sub = txn.order(&n, &key![], None).await?;
                    assert_eq!(sub, Some(Subscript::from(1)));

                    let sub = txn
                        .order(&n, &key![], Some(&Subscript::from(1)))
                        .await?;
                    assert_eq!(sub, Some(Subscript::from(3))); // 2 skipped

                    Ok(())
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn merged_snapshot_and_buffer() {
            let db = Database::in_memory().unwrap();
            let name = global!("TEST");

            // Commit some data
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1], value!(1)).await?;
                    txn.set(&n, &key![3], value!(3)).await?;
                    txn.set(&n, &key![5], value!(5)).await?;
                    Ok(())
                }
            })
            .await
            .unwrap();

            // Buffer additional writes; verify merged iteration
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    // Add subscript 2 and 4 in buffer
                    txn.set(&n, &key![2], value!(2)).await?;
                    txn.set(&n, &key![4], value!(4)).await?;

                    // Should iterate 1, 2, 3, 4, 5 in order
                    let sub = txn.order(&n, &key![], None).await?;
                    assert_eq!(sub, Some(Subscript::from(1))); // snapshot

                    let sub = txn
                        .order(&n, &key![], Some(&Subscript::from(1)))
                        .await?;
                    assert_eq!(sub, Some(Subscript::from(2))); // buffer

                    let sub = txn
                        .order(&n, &key![], Some(&Subscript::from(2)))
                        .await?;
                    assert_eq!(sub, Some(Subscript::from(3))); // snapshot

                    let sub = txn
                        .order(&n, &key![], Some(&Subscript::from(3)))
                        .await?;
                    assert_eq!(sub, Some(Subscript::from(4))); // buffer

                    let sub = txn
                        .order(&n, &key![], Some(&Subscript::from(4)))
                        .await?;
                    assert_eq!(sub, Some(Subscript::from(5))); // snapshot

                    let sub = txn
                        .order(&n, &key![], Some(&Subscript::from(5)))
                        .await?;
                    assert!(sub.is_none());

                    Ok(())
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn empty_returns_none() {
            let db = Database::in_memory().unwrap();
            let name = global!("TEST");

            db.transaction(|txn| async move {
                let sub = txn.order(&name, &key![], None).await?;
                assert!(sub.is_none());

                let sub = txn.order(&name, &key![1, 2, 3], None).await?;
                assert!(sub.is_none());

                Ok(())
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn buffer_overrides_snapshot() {
            let db = Database::in_memory().unwrap();
            let name = global!("TEST");

            // Commit [1, "A"]
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1, "A"], value!(1)).await?;
                    Ok(())
                }
            })
            .await
            .unwrap();

            // Kill [1, "A"] in buffer, add [1, "B"]
            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.kill(&n, &key![1, "A"]).await?;
                    txn.set(&n, &key![1, "B"], value!(2)).await?;

                    // First subscript should be "B", not "A"
                    let sub = txn.order(&n, &key![1], None).await?;
                    assert_eq!(sub, Some(Subscript::from("B")));

                    let sub = txn
                        .order(&n, &key![1], Some(&Subscript::from("B")))
                        .await?;
                    assert!(sub.is_none());

                    Ok(())
                }
            })
            .await
            .unwrap();
        }
    }

    /// Tests for `Transaction::increment`.
    mod increment_tests {
        use rumps_types::{Increment, global, key, value};

        use crate::Database;

        #[tokio::test]
        async fn nonexistent_defaults_to_zero() {
            let db = Database::in_memory().unwrap();
            let name = global!("CTR");

            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    let v = txn
                        .increment(&n, &key![1], Increment::from(5i64))
                        .await?;
                    assert_eq!(v, value!(5));
                    Ok(())
                }
            })
            .await
            .unwrap();

            let v = db.get(&name, &key![1]).await.unwrap();
            assert_eq!(v, Some(value!(5)));
        }

        #[tokio::test]
        async fn increment_existing_integer() {
            let db = Database::in_memory().unwrap();
            let name = global!("CTR");

            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1], value!(10)).await?;
                    let v = txn
                        .increment(&n, &key![1], Increment::from(7i64))
                        .await?;
                    assert_eq!(v, value!(17));
                    Ok(())
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn increment_promotes_to_double() {
            let db = Database::in_memory().unwrap();
            let name = global!("CTR");

            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1], value!(10)).await?;
                    let v = txn
                        .increment(&n, &key![1], Increment::from(0.5))
                        .await?;
                    assert_eq!(v, value!(10.5));
                    Ok(())
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn increment_negative_delta() {
            let db = Database::in_memory().unwrap();
            let name = global!("CTR");

            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1], value!(10)).await?;
                    let v = txn
                        .increment(&n, &key![1], Increment::from(-3i64))
                        .await?;
                    assert_eq!(v, value!(7));
                    Ok(())
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn increment_zero_delta() {
            let db = Database::in_memory().unwrap();
            let name = global!("CTR");

            db.transaction(|txn| {
                let n = name.clone();
                async move {
                    txn.set(&n, &key![1], value!(42)).await?;
                    let v = txn
                        .increment(&n, &key![1], Increment::from(0i64))
                        .await?;
                    assert_eq!(v, value!(42));
                    Ok(())
                }
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn increment_non_numeric_errors() {
            let db = Database::in_memory().unwrap();
            let name = global!("CTR");

            let r = db
                .transaction(|txn| {
                    let n = name.clone();
                    async move {
                        txn.set(&n, &key![1], value!("hello")).await?;
                        txn.increment(&n, &key![1], Increment::from(1i64))
                            .await?;
                        Ok(())
                    }
                })
                .await;

            assert!(r.is_err());
        }
    }

    mod merge_direction {
        use std::future;
        use std::ops::Bound;

        use futures::TryStreamExt;
        use rumps_types::{Bounds, Key, Scan, Value, global, key, value};

        use crate::Database;

        async fn setup_db(vals: &[i64]) -> Database {
            let db = Database::in_memory().unwrap();
            let name = global!("T");
            let pairs: Vec<(Key, Value)> =
                vals.iter().map(|&v| (key![v], value!(v))).collect();
            let n = name.clone();
            db.transaction(move |txn| async move {
                let mut it = pairs.into_iter();
                while let Some((k, v)) = it.next() {
                    txn.set(&n, &k, v).await?;
                }
                Ok(())
            })
            .await
            .unwrap();
            db
        }

        async fn collect_keys<S: Into<Scan>>(
            db: &Database,
            scan: S,
        ) -> Vec<Key> {
            let name = global!("T");
            db.transaction(|txn| async move {
                let keys: Vec<Key> = txn
                    .collect(&name, scan)
                    .await?
                    .try_filter_map(|(k, v)| future::ready(Ok(v.map(|_| k))))
                    .try_collect()
                    .await?;
                Ok(keys)
            })
            .await
            .unwrap()
        }

        #[tokio::test]
        async fn forward_half_open_range() {
            let db = setup_db(&(1..=10).collect::<Vec<_>>()).await;
            let keys = collect_keys(&db, Scan::forward(key![3]..key![7])).await;
            let expect: Vec<Key> = (3..7).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn forward_closed_range() {
            let db = setup_db(&(1..=10).collect::<Vec<_>>()).await;
            let keys =
                collect_keys(&db, Scan::forward(key![3]..=key![7])).await;
            let expect: Vec<Key> = (3..=7).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn reverse_unbounded() {
            let db = setup_db(&(1..=10).collect::<Vec<_>>()).await;
            let keys = collect_keys(&db, Scan::reverse(..)).await;
            let expect: Vec<Key> = (1..=10).rev().map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn reverse_half_open_range() {
            let db = setup_db(&(1..=10).collect::<Vec<_>>()).await;
            let keys = collect_keys(&db, Scan::reverse(key![3]..key![7])).await;
            let expect: Vec<Key> = (3..7).rev().map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn reverse_closed_range() {
            let db = setup_db(&(1..=10).collect::<Vec<_>>()).await;
            let keys =
                collect_keys(&db, Scan::reverse(key![3]..=key![7])).await;
            let expect: Vec<Key> = (3..=7).rev().map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn reverse_buffered_sets() {
            let db = setup_db(&[1, 3, 5, 7, 9]).await;
            let name = global!("T");
            let keys: Vec<Key> = db
                .transaction(|txn| async move {
                    txn.set(&name, &key![4], value!(4)).await?;
                    txn.set(&name, &key![6], value!(6)).await?;
                    let keys: Vec<Key> = txn
                        .collect(&name, Scan::reverse(..))
                        .await?
                        .try_filter_map(|(k, v)| {
                            future::ready(Ok(v.map(|_| k)))
                        })
                        .try_collect()
                        .await?;
                    Ok(keys)
                })
                .await
                .unwrap();
            let expect: Vec<Key> =
                [9, 7, 6, 5, 4, 3, 1].iter().map(|&i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn reverse_buffered_kills() {
            let db = setup_db(&(1..=5).collect::<Vec<_>>()).await;
            let name = global!("T");
            let keys: Vec<Key> = db
                .transaction(|txn| async move {
                    txn.kill(&name, &key![3]).await?;
                    let keys: Vec<Key> = txn
                        .collect(&name, Scan::reverse(..))
                        .await?
                        .try_filter_map(|(k, v)| {
                            future::ready(Ok(v.map(|_| k)))
                        })
                        .try_collect()
                        .await?;
                    Ok(keys)
                })
                .await
                .unwrap();
            let expect: Vec<Key> =
                [5, 4, 2, 1].iter().map(|&i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn reverse_buffered_set_overrides_snapshot() {
            let db = setup_db(&(1..=5).collect::<Vec<_>>()).await;
            let name = global!("T");
            let vals: Vec<(Key, Value)> = db
                .transaction(|txn| async move {
                    txn.set(&name, &key![3], value!(99)).await?;
                    let vs: Vec<(Key, Value)> = txn
                        .collect(&name, Scan::reverse(..))
                        .await?
                        .try_filter_map(|(k, v)| {
                            future::ready(Ok(v.map(|val| (k, val))))
                        })
                        .try_collect()
                        .await?;
                    Ok(vs)
                })
                .await
                .unwrap();
            assert_eq!(vals.len(), 5);
            let entry = vals.iter().find(|(k, _)| k == &key![3]).unwrap();
            assert_eq!(entry.1, value!(99));
        }

        #[tokio::test]
        async fn forward_excluded_start_straddle() {
            let db = setup_db(&[2, 4, 6, 8, 10]).await;
            let name = global!("T");
            let keys: Vec<Key> = db
                .transaction(|txn| async move {
                    // Buffer writes at and around the excluded bound
                    txn.set(&name, &key![3], value!(3)).await?;
                    txn.set(&name, &key![4], value!(44)).await?;
                    txn.set(&name, &key![5], value!(5)).await?;
                    let scan = Scan::forward(Bounds::new(
                        Bound::Excluded(key![4]),
                        Bound::Excluded(key![9]),
                    ));
                    let keys: Vec<Key> = txn
                        .collect(&name, scan)
                        .await?
                        .try_filter_map(|(k, v)| {
                            future::ready(Ok(v.map(|_| k)))
                        })
                        .try_collect()
                        .await?;
                    Ok(keys)
                })
                .await
                .unwrap();
            // key![3] is below excluded start, key![4] is excluded,
            // key![5] through key![8] are in range, key![10] is out
            let expect: Vec<Key> = [5, 6, 8].iter().map(|&i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn reverse_bounded_with_buffered_straddle() {
            let db = setup_db(&[2, 4, 6, 8, 10]).await;
            let name = global!("T");
            let keys: Vec<Key> = db
                .transaction(|txn| async move {
                    txn.set(&name, &key![3], value!(3)).await?;
                    txn.set(&name, &key![7], value!(7)).await?;
                    txn.set(&name, &key![11], value!(11)).await?;
                    let keys: Vec<Key> = txn
                        .collect(&name, Scan::reverse(key![3]..=key![8]))
                        .await?
                        .try_filter_map(|(k, v)| {
                            future::ready(Ok(v.map(|_| k)))
                        })
                        .try_collect()
                        .await?;
                    Ok(keys)
                })
                .await
                .unwrap();
            // In [3, 8] descending: 8, 7, 6, 4, 3
            let expect: Vec<Key> =
                [8, 7, 6, 4, 3].iter().map(|&i| key![i]).collect();
            assert_eq!(keys, expect);
        }
    }

    /// Tests for kill ordering within the write buffer: a kill removes the
    /// writes it supersedes, and reads hide the snapshot entries it covers.
    mod kill_ordering {
        use std::future;

        use futures::TryStreamExt;
        use rumps_types::{
            DataStatus, Key, Name, Scan, Subscript, Value, global, key, value,
        };

        use crate::transaction::WriteOp;
        use crate::{Database, Transaction};

        /// A database holding `^A{1,"y"}`, `^A{1,2,9}` and `^A{3,"z"}`.
        async fn seeded() -> Database {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            db.transaction(|txn| async move {
                txn.set(&name, &key![1, "y"], value!(2)).await?;
                txn.set(&name, &key![1, 2, 9], value!(9)).await?;
                txn.set(&name, &key![3, "z"], value!(3)).await?;
                Ok(())
            })
            .await
            .unwrap();
            db
        }

        /// Every entry of `name` with a value that `txn` sees over `scan`.
        async fn txn_entries(
            txn: &Transaction,
            name: &Name,
            scan: Scan,
        ) -> Vec<(Key, Value)> {
            txn.collect(name, scan)
                .await
                .unwrap()
                .try_filter_map(|(k, v)| {
                    future::ready(Ok(v.map(|val| (k, val))))
                })
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
        }

        /// Every committed entry of `name` with a value.
        async fn db_entries(db: &Database, name: &Name) -> Vec<(Key, Value)> {
            db.collect(name, Scan::forward(..))
                .await
                .unwrap()
                .try_filter_map(|(k, v)| {
                    future::ready(Ok(v.map(|val| (k, val))))
                })
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
        }

        /// Every buffered key of `txn`, by name.
        async fn buffered(txn: &Transaction) -> Vec<(Name, Key)> {
            txn.writes
                .read()
                .await
                .iter()
                .flat_map(|(n, w)| w.ops.keys().map(|k| (n.clone(), k.clone())))
                .collect()
        }

        #[tokio::test]
        async fn set_then_kill() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.set(&name, &key![1, "x"], value!(1)).await.unwrap();
            txn.kill(&name, &key![1]).await.unwrap();

            assert_eq!(txn.get(&name, &key![1, "x"]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, 2, 9]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn.query(&name, None).await.unwrap(),
                Some(key![3, "z"])
            );
            assert_eq!(
                txn.order(&name, &key![], None).await.unwrap(),
                Some(Subscript::from(3))
            );
            assert_eq!(txn.order(&name, &key![1], None).await.unwrap(), None);
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![3, "z"], value!(3))]
            );

            txn.commit().await.unwrap();

            assert_eq!(db.get(&name, &key![1, "x"]).await.unwrap(), None);
            assert_eq!(db.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(db.get(&name, &key![1, 2, 9]).await.unwrap(), None);
            assert_eq!(
                db.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                db.query(&name, None).await.unwrap(),
                Some(key![3, "z"])
            );
            assert_eq!(
                db_entries(&db, &name).await,
                vec![(key![3, "z"], value!(3))]
            );
        }

        #[tokio::test]
        async fn kill_then_set() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.set(&name, &key![1, "x"], value!(1)).await.unwrap();

            assert_eq!(
                txn.get(&name, &key![1, "x"]).await.unwrap(),
                Some(value!(1))
            );
            assert_eq!(txn.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, 2, 9]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::HasDescendants
            );
            assert_eq!(
                txn.query(&name, None).await.unwrap(),
                Some(key![1, "x"])
            );
            assert_eq!(
                txn.query(&name, Some(&key![1, "x"])).await.unwrap(),
                Some(key![3, "z"])
            );
            assert_eq!(
                txn.order(&name, &key![1], None).await.unwrap(),
                Some(Subscript::from("x"))
            );
            assert_eq!(
                txn.order(&name, &key![1], Some(&Subscript::from("x")))
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![1, "x"], value!(1)), (key![3, "z"], value!(3))]
            );

            txn.commit().await.unwrap();

            assert_eq!(
                db.get(&name, &key![1, "x"]).await.unwrap(),
                Some(value!(1))
            );
            assert_eq!(db.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(db.get(&name, &key![1, 2, 9]).await.unwrap(), None);
            assert_eq!(
                db.query(&name, None).await.unwrap(),
                Some(key![1, "x"])
            );
            assert_eq!(
                db_entries(&db, &name).await,
                vec![(key![1, "x"], value!(1)), (key![3, "z"], value!(3))]
            );
        }

        #[tokio::test]
        async fn nested_kills() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1, 2]).await.unwrap();
            txn.set(&name, &key![1, 2, 3], value!(1)).await.unwrap();
            txn.kill(&name, &key![1]).await.unwrap();

            assert_eq!(txn.get(&name, &key![1, 2, 3]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, 2, 9]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn.data(&name, &key![1, 2]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn.query(&name, None).await.unwrap(),
                Some(key![3, "z"])
            );
            assert_eq!(
                txn.order(&name, &key![], None).await.unwrap(),
                Some(Subscript::from(3))
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![3, "z"], value!(3))]
            );

            txn.commit().await.unwrap();

            assert_eq!(db.get(&name, &key![1, 2, 3]).await.unwrap(), None);
            assert_eq!(
                db.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                db.query(&name, None).await.unwrap(),
                Some(key![3, "z"])
            );
            assert_eq!(
                db_entries(&db, &name).await,
                vec![(key![3, "z"], value!(3))]
            );
        }

        #[tokio::test]
        async fn kill_then_set_then_kill() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.set(&name, &key![1, "x"], value!(1)).await.unwrap();
            txn.kill(&name, &key![1, "x"]).await.unwrap();

            assert_eq!(txn.get(&name, &key![1, "x"]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn.query(&name, None).await.unwrap(),
                Some(key![3, "z"])
            );
            assert_eq!(txn.order(&name, &key![1], None).await.unwrap(), None);
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![3, "z"], value!(3))]
            );

            txn.commit().await.unwrap();

            assert_eq!(db.get(&name, &key![1, "x"]).await.unwrap(), None);
            assert_eq!(
                db.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                db_entries(&db, &name).await,
                vec![(key![3, "z"], value!(3))]
            );
        }

        /// A kill removes the buffered writes at and beneath its key, and
        /// leaves every other buffered write, including those of other
        /// globals, in place.
        #[tokio::test]
        async fn kill_removes_only_its_own_range() {
            let db = Database::in_memory().unwrap();
            let a = global!("A");
            let b = global!("B");
            let txn = db.txn().await.unwrap();

            txn.set(&a, &key![1, "x"], value!(1)).await.unwrap();
            txn.set(&a, &key![1, 2, 3], value!(2)).await.unwrap();
            txn.set(&a, &key![2, "keep"], value!(3)).await.unwrap();
            txn.set(&b, &key![1, "x"], value!(4)).await.unwrap();

            txn.kill(&a, &key![1, 2]).await.unwrap();
            txn.kill(&a, &key![1]).await.unwrap();

            assert_eq!(
                buffered(&txn).await,
                vec![
                    (a.clone(), key![1]),
                    (a.clone(), key![2, "keep"]),
                    (b.clone(), key![1, "x"]),
                ]
            );
        }

        /// Killing a whole global removes its buffered writes and hides its
        /// whole snapshot, and leaves other globals alone; a write made
        /// after the kill is visible.
        #[tokio::test]
        async fn killing_a_whole_global() {
            let db = seeded().await;
            let a = global!("A");
            let b = global!("B");
            let txn = db.txn().await.unwrap();

            txn.set(&a, &key![1], value!(1)).await.unwrap();
            txn.set(&a, &key![2, "x"], value!(2)).await.unwrap();
            txn.set(&b, &key![1], value!(3)).await.unwrap();

            txn.kill(&a, &key![]).await.unwrap();

            assert_eq!(
                buffered(&txn).await,
                vec![(a.clone(), key![]), (b.clone(), key![1])]
            );

            txn.set(&a, &key![5], value!(5)).await.unwrap();

            assert_eq!(txn.get(&a, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(
                txn.data(&a, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(txn.query(&a, None).await.unwrap(), Some(key![5]));
            assert_eq!(
                txn.order(&a, &key![], None).await.unwrap(),
                Some(Subscript::from(5))
            );
            assert_eq!(
                txn_entries(&txn, &a, Scan::forward(..)).await,
                vec![(key![5], value!(5))]
            );
            assert_eq!(
                txn_entries(&txn, &a, Scan::reverse(..)).await,
                vec![(key![5], value!(5))]
            );
            assert_eq!(
                txn_entries(&txn, &b, Scan::forward(..)).await,
                vec![(key![1], value!(3))]
            );

            txn.commit().await.unwrap();

            assert_eq!(db_entries(&db, &a).await, vec![(key![5], value!(5))]);
        }

        /// A kill of a key hides the snapshot entry at that key as well as
        /// the entries beneath it.
        #[tokio::test]
        async fn kill_hides_its_own_key() {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![1], value!(1)).await?;
                txn.set(&n, &key![1, "y"], value!(2)).await?;
                Ok(())
            })
            .await
            .unwrap();

            let txn = db.txn().await.unwrap();
            txn.kill(&name, &key![1]).await.unwrap();

            assert_eq!(txn.get(&name, &key![1]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(txn.query(&name, None).await.unwrap(), None);
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![]
            );
        }

        /// A buffered `Delete` hides the snapshot value at its own key and
        /// nothing beneath it. Nothing constructs one until `delete` is
        /// exposed, so this buffers it directly.
        #[tokio::test]
        async fn delete_hides_only_its_own_key() {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![1], value!(1)).await?;
                txn.set(&n, &key![1, "y"], value!(2)).await?;
                txn.set(&n, &key![3, "z"], value!(3)).await?;
                Ok(())
            })
            .await
            .unwrap();

            let txn = db.txn().await.unwrap();
            buffer_delete(&txn, &name, key![1]).await;

            assert_eq!(txn.get(&name, &key![1]).await.unwrap(), None);
            assert_eq!(
                txn.get(&name, &key![1, "y"]).await.unwrap(),
                Some(value!(2))
            );
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::HasDescendants
            );
            assert_eq!(
                txn.query(&name, None).await.unwrap(),
                Some(key![1, "y"])
            );
            assert_eq!(
                txn.order(&name, &key![], None).await.unwrap(),
                Some(Subscript::from(1))
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![1, "y"], value!(2)), (key![3, "z"], value!(3))]
            );
        }

        /// Buffers a `Delete` directly, since nothing constructs one until
        /// `delete` is exposed.
        async fn buffer_delete(txn: &Transaction, name: &Name, key: Key) {
            txn.writes
                .write()
                .await
                .entry(name.clone())
                .or_default()
                .ops
                .insert(key, WriteOp::Delete);
        }

        /// A kill of a key's only descendant leaves the key with no data,
        /// so `data` and `order` agree with `query` and `collect`.
        #[tokio::test]
        async fn kill_of_the_only_descendant() {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![1, "y"], value!(1)).await?;
                txn.set(&n, &key![2], value!(2)).await?;
                Ok(())
            })
            .await
            .unwrap();

            let txn = db.txn().await.unwrap();
            txn.kill(&name, &key![1, "y"]).await.unwrap();

            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn.order(&name, &key![], None).await.unwrap(),
                Some(Subscript::from(2))
            );
            assert_eq!(txn.query(&name, None).await.unwrap(), Some(key![2]));

            txn.commit().await.unwrap();

            assert_eq!(
                db.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                db.order(&name, &key![], None).await.unwrap(),
                Some(Subscript::from(2))
            );
        }

        /// A delete of a key's only descendant leaves the key with no data.
        #[tokio::test]
        async fn delete_of_the_only_descendant() {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![1, "y"], value!(1)).await?;
                txn.set(&n, &key![2], value!(2)).await?;
                Ok(())
            })
            .await
            .unwrap();

            let txn = db.txn().await.unwrap();
            buffer_delete(&txn, &name, key![1, "y"]).await;

            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn.order(&name, &key![], None).await.unwrap(),
                Some(Subscript::from(2))
            );
            assert_eq!(txn.query(&name, None).await.unwrap(), Some(key![2]));
        }

        /// A set of a killed key keeps the kill: the key takes the value
        /// and its old descendants stay removed, inside the transaction
        /// and after commit.
        #[tokio::test]
        async fn kill_then_set_of_the_same_key() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.set(&name, &key![1], value!(5)).await.unwrap();

            assert!(matches!(
                txn.writes
                    .read()
                    .await
                    .get(&name)
                    .and_then(|w| w.ops.get(&key![1])),
                Some(WriteOp::KillSet(_))
            ));
            assert_eq!(
                txn.get(&name, &key![1]).await.unwrap(),
                Some(value!(5))
            );
            assert_eq!(txn.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(txn.get(&name, &key![1, 2, 9]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::HasValue
            );
            assert_eq!(txn.query(&name, None).await.unwrap(), Some(key![1]));
            assert_eq!(
                txn.query(&name, Some(&key![1])).await.unwrap(),
                Some(key![3, "z"])
            );
            assert_eq!(txn.order(&name, &key![1], None).await.unwrap(), None);
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![1], value!(5)), (key![3, "z"], value!(3))]
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::reverse(..)).await,
                vec![(key![3, "z"], value!(3)), (key![1], value!(5))]
            );

            txn.commit().await.unwrap();

            assert_eq!(db.get(&name, &key![1]).await.unwrap(), Some(value!(5)));
            assert_eq!(db.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(
                db_entries(&db, &name).await,
                vec![(key![1], value!(5)), (key![3, "z"], value!(3))]
            );
        }

        /// Kill, set of the same key, then a set beneath it: the commit
        /// applies the kill, then both sets.
        #[tokio::test]
        async fn kill_then_set_of_the_same_key_then_set_beneath() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.set(&name, &key![1], value!(5)).await.unwrap();
            txn.set(&name, &key![1, "x"], value!(1)).await.unwrap();

            let expect = vec![
                (key![1], value!(5)),
                (key![1, "x"], value!(1)),
                (key![3, "z"], value!(3)),
            ];
            assert_eq!(txn.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::Both
            );
            assert_eq!(
                txn.order(&name, &key![1], None).await.unwrap(),
                Some(Subscript::from("x"))
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                expect
            );

            txn.commit().await.unwrap();

            assert_eq!(db.get(&name, &key![1, "y"]).await.unwrap(), None);
            assert_eq!(db_entries(&db, &name).await, expect);
        }

        /// Kill, set and kill again of the same key leaves nothing under
        /// it.
        #[tokio::test]
        async fn kill_set_kill_of_the_same_key() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.set(&name, &key![1], value!(5)).await.unwrap();
            txn.kill(&name, &key![1]).await.unwrap();

            assert_eq!(txn.get(&name, &key![1]).await.unwrap(), None);
            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![3, "z"], value!(3))]
            );

            txn.commit().await.unwrap();

            assert_eq!(
                db_entries(&db, &name).await,
                vec![(key![3, "z"], value!(3))]
            );
        }

        /// A kill under another buffered kill is buffered, but only the
        /// outer kill is indexed; a set of the inner key keeps its kill.
        #[tokio::test]
        async fn kill_under_a_kill() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.kill(&name, &key![1, 2]).await.unwrap();

            {
                let writes = txn.writes.read().await;
                let w = writes.get(&name).unwrap();
                assert_eq!(
                    w.ops.keys().cloned().collect::<Vec<_>>(),
                    vec![key![1], key![1, 2]]
                );
                assert_eq!(
                    w.kills.iter().cloned().collect::<Vec<_>>(),
                    vec![key![1]]
                );
            }

            txn.set(&name, &key![1, 2], value!(7)).await.unwrap();

            assert_eq!(
                txn.get(&name, &key![1, 2]).await.unwrap(),
                Some(value!(7))
            );
            assert_eq!(txn.get(&name, &key![1, 2, 9]).await.unwrap(), None);
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                vec![(key![1, 2], value!(7)), (key![3, "z"], value!(3))]
            );

            txn.commit().await.unwrap();

            assert_eq!(
                db_entries(&db, &name).await,
                vec![(key![1, 2], value!(7)), (key![3, "z"], value!(3))]
            );
        }

        /// A reverse `collect` hides the entries under a kill and keeps the
        /// writes made after it.
        #[tokio::test]
        async fn reverse_collect() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.set(&name, &key![1, "x"], value!(1)).await.unwrap();

            assert_eq!(
                txn_entries(&txn, &name, Scan::reverse(..)).await,
                vec![(key![3, "z"], value!(3)), (key![1, "x"], value!(1))]
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::reverse(..=key![1, "z"])).await,
                vec![(key![1, "x"], value!(1))]
            );
        }

        /// A kill outside the scan bounds still hides the entries inside
        /// them, in both directions.
        #[tokio::test]
        async fn bounded_collect_inside_a_kill() {
            let db = seeded().await;
            let name = global!("A");
            let txn = db.txn().await.unwrap();

            txn.kill(&name, &key![1]).await.unwrap();
            txn.set(&name, &key![1, "x"], value!(1)).await.unwrap();

            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(key![1, "a"]..)).await,
                vec![(key![1, "x"], value!(1)), (key![3, "z"], value!(3))]
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(key![1, 3]..)).await,
                vec![(key![1, "x"], value!(1)), (key![3, "z"], value!(3))]
            );
            assert_eq!(
                txn_entries(
                    &txn,
                    &name,
                    Scan::reverse(key![1, "a"]..=key![1, "z"])
                )
                .await,
                vec![(key![1, "x"], value!(1))]
            );
        }

        /// A kill of a key whose last subscript has no successor removes
        /// only its own subtree, from the buffer and from every read, and
        /// not the siblings that `prefix_upper_bound` would cover.
        #[tokio::test]
        async fn kill_of_a_key_ending_at_a_ceiling() {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![1, true], value!(1)).await?;
                txn.set(&n, &key![1, true, "a"], value!(2)).await?;
                txn.set(&n, &key![1, 5], value!(3)).await?;
                txn.set(&n, &key![1, "s"], value!(4)).await?;
                Ok(())
            })
            .await
            .unwrap();

            let txn = db.txn().await.unwrap();
            txn.set(&name, &key![1, true, "b"], value!(5))
                .await
                .unwrap();
            txn.set(&name, &key![1, 7], value!(6)).await.unwrap();
            txn.kill(&name, &key![1, true]).await.unwrap();

            assert_eq!(
                buffered(&txn).await,
                vec![(name.clone(), key![1, true]), (name.clone(), key![1, 7])]
            );

            let expect = vec![
                (key![1, 5], value!(3)),
                (key![1, 7], value!(6)),
                (key![1, "s"], value!(4)),
            ];
            assert_eq!(
                txn.get(&name, &key![1, true, "a"]).await.unwrap(),
                None
            );
            assert_eq!(
                txn.get(&name, &key![1, 5]).await.unwrap(),
                Some(value!(3))
            );
            assert_eq!(
                txn.data(&name, &key![1, true]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(
                txn.order(&name, &key![1], None).await.unwrap(),
                Some(Subscript::from(5))
            );
            assert_eq!(txn.query(&name, None).await.unwrap(), Some(key![1, 5]));
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await,
                expect
            );
            assert_eq!(
                txn_entries(&txn, &name, Scan::reverse(..)).await,
                expect.iter().rev().cloned().collect::<Vec<_>>()
            );

            txn.commit().await.unwrap();

            assert_eq!(db_entries(&db, &name).await, expect);
        }

        /// `order` steps over a whole subtree of the previous subscript,
        /// and over subscripts whose every entry is killed.
        #[tokio::test]
        async fn order_skips_killed_subscripts() {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![1, "a"], value!(1)).await?;
                txn.set(&n, &key![1, "b"], value!(1)).await?;
                txn.set(&n, &key![2, "a"], value!(2)).await?;
                txn.set(&n, &key![3], value!(3)).await?;
                Ok(())
            })
            .await
            .unwrap();

            let txn = db.txn().await.unwrap();
            txn.kill(&name, &key![2, "a"]).await.unwrap();

            assert_eq!(
                txn.order(&name, &key![], None).await.unwrap(),
                Some(Subscript::from(1))
            );
            assert_eq!(
                txn.order(&name, &key![], Some(&Subscript::from(1)))
                    .await
                    .unwrap(),
                Some(Subscript::from(3))
            );
            assert_eq!(
                txn.order(&name, &key![], Some(&Subscript::from(3)))
                    .await
                    .unwrap(),
                None
            );
            assert_eq!(
                txn.order(&name, &key![1], Some(&Subscript::from("a")))
                    .await
                    .unwrap(),
                Some(Subscript::from("b"))
            );
        }

        /// Reads under a kill of a large subtree read at most the first
        /// killed entry each scan reaches, counted by the cursors'
        /// `entries_read`.
        #[cfg(feature = "debug")]
        #[tokio::test]
        async fn reads_skip_a_large_killed_subtree() {
            let db = Database::in_memory().unwrap();
            let name = global!("A");
            let n = name.clone();
            let pairs: Vec<(Key, Value)> =
                (0..100_000_i64).map(|i| (key![1, i], value!(i))).collect();
            db.transaction(|txn| async move {
                txn.set(&n, &key![0], value!(0)).await?;
                txn.set_many(&n, &pairs).await?;
                txn.set(&n, &key![2], value!(2)).await?;
                Ok(())
            })
            .await
            .unwrap();

            let txn = db.txn().await.unwrap();

            // Without a kill, a scan reads every entry
            let mut last = db.debug().await.btree.entries_read;
            let mut spent = async || {
                let now = db.debug().await.btree.entries_read;
                let d = now - last;
                last = now;
                d
            };
            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(..)).await.len(),
                100_002
            );
            assert!(spent().await >= 100_002);

            txn.kill(&name, &key![1]).await.unwrap();
            assert_eq!(spent().await, 0);

            assert_eq!(
                txn.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert!(spent().await <= 3);

            assert_eq!(
                txn.data(&name, &key![1, 500]).await.unwrap(),
                DataStatus::NoData
            );
            assert!(spent().await <= 3);

            assert_eq!(
                txn.query(&name, Some(&key![0])).await.unwrap(),
                Some(key![2])
            );
            assert!(spent().await <= 3);

            assert_eq!(
                txn.order(&name, &key![], Some(&Subscript::from(0)))
                    .await
                    .unwrap(),
                Some(Subscript::from(2))
            );
            assert!(spent().await <= 3);

            assert_eq!(txn.order(&name, &key![1], None).await.unwrap(), None);
            assert!(spent().await <= 3);

            let both = vec![(key![0], value!(0)), (key![2], value!(2))];
            assert_eq!(txn_entries(&txn, &name, Scan::forward(..)).await, both);
            assert!(spent().await <= 4);

            assert_eq!(
                txn_entries(&txn, &name, Scan::reverse(..)).await,
                both.iter().rev().cloned().collect::<Vec<_>>()
            );
            assert!(spent().await <= 4);

            assert_eq!(
                txn_entries(&txn, &name, Scan::forward(key![1, 500]..)).await,
                vec![(key![2], value!(2))]
            );
            assert!(spent().await <= 3);
        }
    }
}
