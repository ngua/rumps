//! Database layer for RUMPS.
//!
//! The [`Database`] struct provides the main entry point for interacting with
//! RUMPS storage. It supports two namespaces—persistent **globals** (`^NAME`)
//! and ephemeral **locals** (`NAME`)—and requires explicit transactions for
//! writes to globals.
//!
//! # Quick Start
//!
//! ```
//! # tokio_test::block_on(async {
//! use rumps_storage::Database;
//! use rumps_types::{global, local, key, Value};
//!
//! // Create an in-memory database (no disk I/O)
//! let db = Database::in_memory().await?;
//!
//! // Locals can be set directly (no transaction needed)
//! db.set(&local!("TEMP"), &key![1, "NAME"], Value::from("Alice")).await?;
//!
//! // Read back the value
//! let val = db.get(&local!("TEMP"), &key![1, "NAME"]).await?;
//! assert_eq!(val, Some(Value::from("Alice")));
//!
//! // Globals require transactions
//! db.transaction(|txn| async move {
//!     txn.set(&global!("PATIENT"), &key![123, "NAME"], Value::from("Bob")).await?;
//!     txn.set(&global!("PATIENT"), &key![123, "AGE"], Value::from(42)).await?;
//!     Ok(())
//! }).await?;
//!
//! // Read from global (no transaction needed for reads)
//! let name = db.get(&global!("PATIENT"), &key![123, "NAME"]).await?;
//! assert_eq!(name, Some(Value::from("Bob")));
//! # Ok::<(), rumps_storage::Error>(())
//! # });
//! ```
//!
//! # Persistence
//!
//! For disk-backed storage, use [`Database::create()`] for new databases
//! or [`Database::open()`] for existing ones. The path should be a directory;
//! the database stores `data.db` and a `wal/` subdirectory inside it.
//!
//! ```no_run
//! # tokio_test::block_on(async {
//! use rumps_storage::Database;
//!
//! // Path is a directory (created if it doesn't exist)
//! let db = Database::create("./my_data").await?;
//!
//! // Later, reopen the same directory
//! let db = Database::open("./my_data").await?;
//! # Ok::<(), rumps_storage::Error>(())
//! # });
//! ```
//!
//! # Advanced Configuration
//!
//! Use [`DatabaseBuilder`] for fine-grained control over cache size, WAL
//! settings, and B-tree parameters:
//!
//! ```no_run
//! # tokio_test::block_on(async {
//! use rumps_storage::{Database, SyncMode};
//!
//! let db = Database::builder()
//!     .cache_size(4096)              // 4096 pages (~16 MiB)
//!     .sync_mode(SyncMode::Immediate)
//!     .min_degree(5)
//!     .create("./data")
//!     .await?;
//! # Ok::<(), rumps_storage::Error>(())
//! # });
//! ```
//!
//! # Two Namespaces
//!
//! - **Globals** (`^NAME`): Persistent, backed by disk storage. All writes
//!   MUST occur within a transaction.
//! - **Locals** (`NAME`): Ephemeral, memory-only. Can be modified directly
//!   without transactions.
//!
//! # Architecture Details
//!
//! Internally, `Database` maps variable names ([`Name`]) to B-tree root
//! [`NodeId`]s. The B-tree itself operates purely on `NodeId`s, with no
//! knowledge of variable names.
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────────────┐
//! │  Database                       BTree                                   │
//! │  ────────                       ─────                                   │
//! │  current: ArcSwap<Version>      nodes: HashMap<NodeId, Node>            │
//! │  (built from registry at open)  (no names, no roots!)                   │
//! │                                                                         │
//! │         │                              │                                │
//! │         │ lookup/create root           │ load/save nodes                │
//! │         ▼                              ▼                                │
//! │    ┌─────────┐                   ┌───────────┐                          │
//! │    │ NodeId  │ ───────────────── │  BTree    │                          │
//! │    └─────────┘                   │  *_at()   │                          │
//! │                                  └───────────┘                          │
//! └─────────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! [`Name`]: rumps_types::Name

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{self, AtomicBool};
use std::{fs, mem};

use arc_swap::ArcSwap;
use fs2::FileExt;
use futures::stream::{self, BoxStream, Stream, StreamExt, TryStreamExt};
use imbl::OrdMap;
use rumps_types::{
    DataStatus, Increment, Key, Name, Result, Scan, Subscript, Value,
};
use tokio::sync::{Mutex, mpsc};

use crate::btree::{ApplyCtx, BTree, BTreeBuilder, BTreeStats, Garbage, Op};
use crate::engine::{
    Disk, MetadataPage, Opened, SafeReconfiguration, StorageConfig,
    StorageMetadata, Superblock,
};
use crate::error::StorageError;
use crate::node::NodeId;
use crate::page::{self, DirtyPageStats};
use crate::sequencer::Sequencer;
use crate::transaction::{
    Transaction, TransactionBuilder, TransactionId, TransactionManager,
    TransactionTimestamp,
};
use crate::version::{
    Backlog, Chain, Publication, Reclaimer, Version, VersionStats,
};
use crate::wal::{
    CommittedOp, PendingAppend, SyncMode, WalOp, WalRecord, WalSequence,
};

/// Database providing namespace management over a B-tree.
///
/// `Database` maps variable names (`Name::Global` and `Name::Local`) to
/// B-tree root `NodeId`s. The B-tree itself operates only on `NodeId`s,
/// with no knowledge of variable names or the registry.
///
/// # Two Namespaces
///
/// - **Globals** (`^NAME`): Persistent, backed by disk storage. Their roots
///   are read from the registry when the database opens.
/// - **Locals** (`NAME`): Ephemeral, memory-only. Created on first access,
///   discarded when the database closes.
///
/// # Cloning
///
/// `Database`s can be cloned very cheaply as all fields are `Arc`s or are
/// themselves cheaply cloned.
///
/// # Thread Safety
///
/// `Database` is designed for shared access via `Arc<Database>`. The root
/// of each name's tree is read from the current version without a lock,
/// and replaced by publishing a new version under the publication mutex.
#[derive(Clone)]
pub struct Database {
    /// The current version, which maps each name with a nonempty tree to
    /// its root.
    ///
    /// Built from the registry at open, so a global absent from it has an
    /// empty tree; replaced by a new version whenever a root changes, only
    /// through `publication`.
    current: Arc<ArcSwap<Version>>,

    /// The sequencer, which orders commits and hands out their timestamps,
    /// starting after the timestamp of the initial version.
    ///
    /// Every path that takes it holds `publication` already and never the
    /// reverse, so the two cannot deadlock.
    pub(crate) sequencer: Arc<Mutex<Sequencer>>,

    /// The publication mutex: the only way to replace `current`.
    ///
    /// Every change of a root holds it from reading the root it starts
    /// from to publishing the version that follows: a commit across its
    /// validation, WAL append, applies and publication, and a write to a
    /// local outside a transaction across its read, apply and publication.
    /// Each publication therefore builds on the version before it, so no
    /// change of a root is lost to a concurrent one, and the versions form
    /// one chain in timestamp order.
    pub(crate) publication: Arc<Mutex<Publication>>,

    /// The underlying B-tree (operates on `NodeId`s only).
    btree: Arc<BTree>,

    /// The `Disk` that persists globals, or `None` for an in-memory
    /// database.
    ///
    /// When `Some`, globals are persisted to disk, and the registry holds
    /// their roots.
    storage: Option<Arc<Disk>>,

    /// Transaction manager for coordinating concurrent transactions.
    pub(crate) txn_manager: Arc<TransactionManager>,

    /// Whether [`close()`] has been called.
    ///
    /// Used by `Drop` to avoid redundant cleanup. Uses `AtomicBool`
    /// so it can be checked synchronously in `Drop` without locking.
    ///
    /// [`close()`]: Self::close
    closed: Arc<AtomicBool>,
}

// Public API
impl Database {
    /// Returns a builder for advanced configuration.
    ///
    /// For most use cases, prefer [`in_memory()`], [`create()`], or [`open()`].
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    ///
    /// let db = Database::builder()
    ///     .min_degree(5)
    ///     .in_memory().await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    ///
    /// [`in_memory()`]: Self::in_memory
    /// [`create()`]: Self::create
    /// [`open()`]: Self::open
    pub fn builder() -> DatabaseBuilder {
        DatabaseBuilder::default()
    }

    /// Creates a new in-memory database.
    ///
    /// This database has no persistent storage - all data exists only in
    /// memory and is discarded when the database is dropped. Useful for
    /// caching, temporary workspaces, or testing.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, key, Value};
    ///
    /// let db = Database::in_memory().await?;
    ///
    /// // Use as a cache for computed values
    /// db.set(&local!("CACHE"), &key!["user", 123], Value::from("cached_data")).await?;
    ///
    /// let val = db.get(&local!("CACHE"), &key!["user", 123]).await?;
    /// assert_eq!(val, Some(Value::from("cached_data")));
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn in_memory() -> Result<Self> {
        Ok(Self::with_btree(
            Arc::new(BTreeBuilder::default().build()?),
            Arc::new(TransactionManager::default()),
        )
        .await?)
    }

    /// Creates a new persistent database in the specified directory.
    ///
    /// Initializes a new database with disk-backed storage and default
    /// configuration. Globals will be persisted to disk, while locals
    /// remain in-memory only.
    ///
    /// The path should be a directory (created if it doesn't exist).
    /// The database will create `data.db` and a `wal/` subdirectory inside it.
    ///
    /// The default configuration is persisted to the database's metadata,
    /// so subsequent calls to [`open()`] will restore the same settings.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{global, key, Value};
    ///
    /// // Path is a directory, not a file
    /// let db = Database::create("./my_data").await?;
    ///
    /// // Globals are persisted to disk
    /// db.transaction(|txn| async move {
    ///     txn.set(&global!("CONFIG"), &key!["version"], Value::from(1)).await?;
    ///     Ok(())
    /// }).await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    ///
    /// [`open()`]: Self::open
    pub async fn create(path: impl AsRef<Path>) -> Result<Self> {
        let cfg = StorageConfig::default();
        let deg = 3u16; // default min_degree
        let storage =
            Arc::new(Disk::create(path.as_ref(), cfg, deg, None).await?);

        let btree = Arc::new(
            BTreeBuilder::default()
                .storage(Arc::clone(&storage))
                .min_degree(deg as usize)
                .build()?,
        );

        let publ = Self::initial(&btree, OrdMap::new()).await;
        Ok(Self {
            current: publ.readers(),
            sequencer: Arc::new(Mutex::new(Sequencer::new(publ.current().ts))),
            publication: Arc::new(Mutex::new(publ)),
            btree,
            storage: Some(storage),
            txn_manager: Arc::new(TransactionManager::default()),
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Opens an existing persistent database from the specified directory.
    ///
    /// Loads the database from disk, runs WAL recovery, and replays committed
    /// operations. The root of every global is read from the registry here.
    ///
    /// The path should be a directory containing `data.db` (created by
    /// [`create()`]). The configuration is restored from the database's
    /// stored metadata, so no configuration parameters are needed.
    ///
    /// [`create()`]: Self::create
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{global, key};
    ///
    /// // Path is a directory, not a file
    /// let db = Database::open("./my_data").await?;
    ///
    /// // Read previously stored data
    /// let version = db.get(&global!("CONFIG"), &key!["version"]).await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_override(path).open().await
    }

    /// Executes a function within a transaction context.
    ///
    /// The transaction auto-commits if the closure returns `Ok`, and
    /// auto-rollbacks if it returns `Err`.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{global, key, Value};
    ///
    /// let db = Database::in_memory().await?;
    ///
    /// db.transaction(|txn| async move {
    ///     txn.set(&global!("PATIENT"), &key![123, "NAME"], Value::from("Bob")).await?;
    ///     txn.set(&global!("PATIENT"), &key![123, "AGE"], Value::from(42)).await?;
    ///     Ok(())
    /// }).await?;
    ///
    /// // Values are visible after commit
    /// let name = db.get(&global!("PATIENT"), &key![123, "NAME"]).await?;
    /// assert_eq!(name, Some(Value::from("Bob")));
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn transaction<F, Fut, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(Transaction) -> Fut,
        Fut: Future<Output = Result<R>>,
    {
        self.build_transaction().begin(f).await
    }

    /// Starts a transaction and returns the handle directly (RAII-style).
    ///
    /// The caller is responsible for calling [`Transaction::commit()`] or
    /// [`Transaction::rollback()`]. If dropped without either, the
    /// transaction is aborted.
    ///
    /// Shorthand for `self.build_transaction().start().await`.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{global, key, Value};
    ///
    /// let db = Database::in_memory().await?;
    ///
    /// let txn = db.txn().await?;
    /// txn.set(&global!("DATA"), &key![1], Value::from("hello")).await?;
    /// txn.commit().await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn txn(&self) -> Result<Transaction> {
        self.build_transaction().start().await
    }

    /// Creates a transaction builder for custom configuration.
    ///
    /// Returns a [`TransactionBuilder`] that provides a fluent API for
    /// configuring and executing transactions.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::{Database, ConflictStrategy};
    /// use rumps_types::{global, key, value};
    ///
    /// let db = Database::in_memory().await?;
    ///
    /// db.build_transaction()
    ///     .timeout(5000)
    ///     .retries(3)
    ///     .conflict(ConflictStrategy::Overwrite)
    ///     .begin(|txn| async move {
    ///         txn.set(&global!("DATA"), &key![1], value!("test")).await?;
    ///         Ok(())
    ///     })
    ///     .await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub fn build_transaction(&self) -> TransactionBuilder {
        TransactionBuilder::new(self.clone())
    }

    /// Opens an existing database with config overrides for this session.
    ///
    /// Returns a builder that allows overriding safe config fields before
    /// opening. Overrides are NOT persisted; subsequent opens without
    /// overrides use the original stored config.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # tokio_test::block_on(async {
    /// use rumps_storage::{Database, SyncMode};
    ///
    /// // Open with Relaxed mode for batch import
    /// let db = Database::open_override("./data")
    ///     .sync_mode(SyncMode::Relaxed)
    ///     .open()
    ///     .await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub fn open_override(path: impl AsRef<Path>) -> DatabaseOverride {
        DatabaseOverride::new(path.as_ref().to_path_buf())
    }

    /// Reconfigures a closed database's persistent settings.
    ///
    /// Returns a builder that allows changing safe config fields. Unlike
    /// [`open_override`], changes made here ARE persisted to the database's
    /// metadata page and will affect all subsequent opens.
    ///
    /// The database must be closed before calling `apply()`. If the database
    /// is open (by this or another process), `apply()` will fail with
    /// [`StorageError::DatabaseLocked`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # tokio_test::block_on(async {
    /// use rumps_storage::{Database, SyncMode};
    ///
    /// // Permanently change sync mode and cache size
    /// Database::reconfigure("./data")
    ///     .sync_mode(SyncMode::Immediate)
    ///     .cache_size(4096)
    ///     .apply()?;
    ///
    /// // All future opens use new config
    /// let db = Database::open("./data").await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    ///
    /// [`open_override`]: Self::open_override
    /// [`StorageError::DatabaseLocked`]: crate::StorageError::DatabaseLocked
    pub fn reconfigure(path: impl AsRef<Path>) -> DatabaseReconfigure {
        DatabaseReconfigure::new(path.as_ref().to_path_buf())
    }

    /// Closes the database, flushing all data and releasing resources.
    ///
    /// This method consumes `self` to ensure the database cannot be used
    /// after closing. All pending writes are flushed to disk before closing.
    ///
    /// Note that calling this explicitly is essentially the same as `drop`ping
    /// the DB; once the DB is closed, it's `Drop` implementation will not
    /// run (to avoid rundundancy)
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    ///
    /// let db = Database::create("./my_data").await?;
    /// // ... use database ...
    /// db.close().await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn close(self) -> crate::error::Result<()> {
        // Mark as closed so Drop doesn't do redundant work.
        self.closed.store(true, atomic::Ordering::Release);

        self.flush().await?;

        if let Some(storage) = self.storage.as_ref() {
            storage.shutdown_sync_task();
        }

        Ok(())
    }

    /// Writes an uncompressed tar archive of the database directory.
    ///
    /// Flushes all dirty pages before archiving to ensure a consistent
    /// snapshot. On load, WAL recovery replays any in-flight transactions.
    ///
    /// Pages are already individually LZ4-compressed on disk, so the
    /// archive is not compressed further.
    ///
    /// # Consistency
    ///
    /// Callers must not call [`flush`] or [`close`] concurrently with
    /// `dump`; doing so may modify the data file while the archive is
    /// being written. Concurrent transactions are safe: their writes
    /// land in the WAL, which is replayed on [`load`] + [`open`].
    ///
    /// [`flush`]: Self::flush
    /// [`close`]: Self::close
    /// [`load`]: Self::load
    /// [`open`]: Self::open
    ///
    /// # Errors
    ///
    /// Returns an error if the database is in-memory (no data directory).
    pub async fn dump(&self, dest: impl AsRef<Path>) -> Result<()> {
        let storage = self.storage.as_ref().ok_or_else(|| {
            StorageError::InvalidOperation(
                "cannot dump an in-memory database".into(),
            )
        })?;

        self.flush().await?;

        let src = storage.data_dir().to_path_buf();
        let dest = dest.as_ref().to_path_buf();

        tokio::task::spawn_blocking(move || Self::dump_blocking(&src, &dest))
            .await
            .map_err(|e| {
                StorageError::InvalidOperation(format!("dump task: {e}"))
            })??;

        Ok(())
    }

    /// Extracts a tar archive produced by [`dump`] into `dest`.
    ///
    /// The archive is validated against path traversal and symlink attacks
    /// before extraction. The `dest` directory is created if it does not
    /// exist.
    ///
    /// This does not open the database; call [`open`] or [`open_override`]
    /// on `dest` afterwards.
    ///
    /// [`dump`]: Self::dump
    /// [`open`]: Self::open
    /// [`open_override`]: Self::open_override
    pub async fn load(
        archive: impl AsRef<Path>,
        dest: impl AsRef<Path>,
    ) -> Result<()> {
        let archive = archive.as_ref().to_path_buf();
        let dest = dest.as_ref().to_path_buf();

        tokio::task::spawn_blocking(move || {
            Self::load_blocking(&archive, &dest)
        })
        .await
        .map_err(|e| {
            StorageError::InvalidOperation(format!("load task: {e}"))
        })??;

        Ok(())
    }

    /// Sets a value in the database.
    ///
    /// **Note**: Writes to globals require a transaction. Use `db.transaction()`
    /// or create a `Transaction` manually. Direct calls for globals will error.
    ///
    /// For locals (in-memory only), this modifies the B-tree directly.
    ///
    /// # Errors
    ///
    /// Returns `GlobalRequiresTransaction` if attempting to write to a global
    /// variable without a transaction.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, global, key, Value};
    ///
    /// let db = Database::in_memory().await?;
    ///
    /// // For locals (no transaction needed):
    /// db.set(&local!("TEMP"), &key![1], Value::from("test")).await?;
    ///
    /// // For globals (use transaction):
    /// db.transaction(|txn| async move {
    ///     txn.set(&global!("PATIENT"), &key![123], Value::from("Bob")).await?;
    ///     Ok(())
    /// }).await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn set(&self, name: &Name, key: &Key, val: Value) -> Result<()> {
        // Globals require transactions
        if matches!(name, Name::Global(_)) {
            Err(StorageError::GlobalRequiresTransaction.into())
        } else {
            // Locals can be modified directly (no WAL, no persistence). The
            // publication is held from reading the root to publishing the
            // new one, so that no concurrent change of the root is lost
            let mut publ = self.publication.lock().await;
            let root = self.ensure_root(&mut publ, name).await?;

            let new_root = self.btree.set_at(root, key, val).await?;

            if new_root != root {
                self.update_root(&mut publ, name, new_root).await?;
            }

            Ok(())
        }
    }

    /// Atomically increments a numeric value at the given path.
    ///
    /// The read-modify-write is performed under the publication mutex, held
    /// by every change of a root, so concurrent increments on the same local
    /// are serialized.
    ///
    /// If the key does not exist, it is treated as `Value::Integer(0)`.
    /// Returns the new value after incrementing.
    ///
    /// **Note**: Writes to globals require a transaction. Direct calls for
    /// globals will error with `GlobalRequiresTransaction`.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, key, value, Increment};
    ///
    /// let db = Database::in_memory().await?;
    ///
    /// // Increment a nonexistent key (defaults to `0`)
    /// let v = db.increment(&local!("CTR"), &key![1], Increment::from(5i64)).await?;
    /// assert_eq!(v, value!(5));
    ///
    /// // Increment again
    /// let v = db.increment(&local!("CTR"), &key![1], Increment::from(3i64)).await?;
    /// assert_eq!(v, value!(8));
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn increment(
        &self,
        name: &Name,
        key: &Key,
        by: Increment,
    ) -> Result<Value> {
        if matches!(name, Name::Global(_)) {
            Err(StorageError::GlobalRequiresTransaction.into())
        } else {
            // Held until the new root is published, so that a concurrent
            // increment cannot read the value this one replaces. It is the
            // publication, which every commit holds as well, so the wait is
            // bounded by whichever commit holds it rather than by this
            // read-modify-write, which is in memory and short-lived.
            let mut publ = self.publication.lock().await;

            let root = self.ensure_root(&mut publ, name).await?;

            let cur = self.btree.get_at(root, key).await?;
            let val = cur.unwrap_or(Value::Integer(0));
            let new = val.increment(&by)?;

            let new_root = self.btree.set_at(root, key, new.clone()).await?;

            if new_root != root {
                self.update_root(&mut publ, name, new_root).await?;
            }

            Ok(new)
        }
    }

    /// Gets a value from the database (read-only, no WAL logging).
    ///
    /// Returns `None` if the variable or key doesn't exist.
    ///
    /// Reads only the version that is current when the call starts; a
    /// commit published while the call runs is not seen.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, key, Value};
    ///
    /// let db = Database::in_memory().await?;
    /// db.set(&local!("DATA"), &key![1, "NAME"], Value::from("Alice")).await?;
    ///
    /// let name = db.get(&local!("DATA"), &key![1, "NAME"]).await?;
    /// assert_eq!(name, Some(Value::from("Alice")));
    ///
    /// let missing = db.get(&local!("DATA"), &key![999]).await?;
    /// assert_eq!(missing, None);
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn get(&self, name: &Name, key: &Key) -> Result<Option<Value>> {
        self.get_from(&self.pin(), name, key).await
    }

    /// Deletes a key and all its descendants from the database.
    ///
    /// **Note**: Writes to globals require a transaction. Use `db.transaction()`
    /// or create a `Transaction` manually. Direct calls for globals will error.
    ///
    /// For locals (in-memory only), this deletes from the B-tree directly.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, global, key, Value};
    ///
    /// let db = Database::in_memory().await?;
    ///
    /// // Set some local data
    /// db.set(&local!("TEMP"), &key![1, "A"], Value::from("a")).await?;
    /// db.set(&local!("TEMP"), &key![1, "B"], Value::from("b")).await?;
    ///
    /// // Kill the subtree under `[1]`
    /// db.kill(&local!("TEMP"), &key![1]).await?;
    ///
    /// // All descendants are gone
    /// let val = db.get(&local!("TEMP"), &key![1, "A"]).await?;
    /// assert_eq!(val, None);
    ///
    /// // For globals, use a transaction:
    /// db.transaction(|txn| async move {
    ///     txn.kill(&global!("DATA"), &key![1]).await?;
    ///     Ok(())
    /// }).await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn kill(
        &self,
        name: &Name,
        key: &Key,
    ) -> crate::error::Result<()> {
        if matches!(name, Name::Global(_)) {
            Err(StorageError::GlobalRequiresTransaction)
        } else {
            // Held from reading the root to publishing the new one, as in
            // `Database::set`
            let mut publ = self.publication.lock().await;
            let opt_root = publ.current().root(name);
            match opt_root {
                None => Ok(()),
                Some(root) => {
                    let opt_new_root = self.btree.kill_at(root, key).await?;

                    match opt_new_root {
                        Some(new_root) if new_root != root => {
                            self.update_root(&mut publ, name, new_root).await
                        }
                        None => self.remove_root(&mut publ, name).await,
                        _ => Ok(()),
                    }
                }
            }
        }
    }

    /// Checks the data status of a node (MUMPS `$DATA`).
    ///
    /// Returns information about whether a node has a value and/or descendants.
    /// Read-only operation - no WAL logging.
    ///
    /// Reads only the version that is current when the call starts; a
    /// commit published while the call runs is not seen.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, key, Value, DataStatus};
    ///
    /// let db = Database::in_memory().await?;
    /// db.set(&local!("DATA"), &key![1, "A"], Value::from("val")).await?;
    ///
    /// // Key `[1]` has descendants but no value
    /// let status = db.data(&local!("DATA"), &key![1]).await?;
    /// assert_eq!(status, DataStatus::HasDescendants);
    ///
    /// // Key `[1, "A"]` has a value
    /// let status = db.data(&local!("DATA"), &key![1, "A"]).await?;
    /// assert_eq!(status, DataStatus::HasValue);
    ///
    /// // Non-existent key
    /// let status = db.data(&local!("DATA"), &key![999]).await?;
    /// assert_eq!(status, DataStatus::NoData);
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn data(&self, name: &Name, key: &Key) -> Result<DataStatus> {
        let pin = self.pin();
        Ok(match pin.root(name) {
            Some(root) => self.btree.data_at(root, key).await?,
            None => DataStatus::NoData,
        })
    }

    /// Returns the next full key in lexicographic order (MUMPS `$QUERY`).
    ///
    /// Unlike `$ORDER` which returns the next subscript at a specific level,
    /// `$QUERY` returns the complete path to the next node with a value.
    ///
    /// Pass `None` as `after` to get the first key. Returns `None` when
    /// there are no more keys. Read-only operation; no WAL logging.
    ///
    /// Reads only the version that is current when the call starts; a
    /// commit published while the call runs is not seen.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, key, Value};
    ///
    /// let db = Database::in_memory().await?;
    /// db.set(&local!("DATA"), &key![1], Value::from("a")).await?;
    /// db.set(&local!("DATA"), &key![2], Value::from("b")).await?;
    /// db.set(&local!("DATA"), &key![10], Value::from("c")).await?;
    ///
    /// // Get first key
    /// let first = db.query(&local!("DATA"), None).await?;
    /// assert_eq!(first, Some(key![1]));
    ///
    /// // Get next key after `[1]`
    /// let next = db.query(&local!("DATA"), Some(&key![1])).await?;
    /// assert_eq!(next, Some(key![2]));
    ///
    /// // Numeric ordering: `2 < 10`
    /// let next = db.query(&local!("DATA"), Some(&key![2])).await?;
    /// assert_eq!(next, Some(key![10]));
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn query(
        &self,
        name: &Name,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        let pin = self.pin();
        Ok(match pin.root(name) {
            Some(root) => self.btree.query_at(root, after).await?,
            None => None,
        })
    }

    /// Returns the next subscript at a specific level (MUMPS `$ORDER`).
    ///
    /// Given a prefix key and an optional subscript to start after, returns
    /// the next subscript that exists at the level `prefix.len()`.
    ///
    /// Pass `None` as `after` to get the first subscript. Returns `None` when
    /// there are no more subscripts at that level. Read-only operation; no WAL
    /// logging.
    ///
    /// Reads only the version that is current when the call starts; a
    /// commit published while the call runs is not seen.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, key, Value, Subscript};
    ///
    /// let db = Database::in_memory().await?;
    /// db.set(&local!("DATA"), &key![1, "A"], Value::from("a")).await?;
    /// db.set(&local!("DATA"), &key![1, "B"], Value::from("b")).await?;
    /// db.set(&local!("DATA"), &key![2, "C"], Value::from("c")).await?;
    ///
    /// // Get first subscript at root level
    /// let first = db.order(&local!("DATA"), &key![], None).await?;
    /// assert_eq!(first, Some(Subscript::from(1)));
    ///
    /// // Get next subscript at root level after `1`
    /// let next = db.order(&local!("DATA"), &key![], Some(&Subscript::from(1))).await?;
    /// assert_eq!(next, Some(Subscript::from(2)));
    ///
    /// // Get first subscript under `[1]`
    /// let sub = db.order(&local!("DATA"), &key![1], None).await?;
    /// assert_eq!(sub, Some(Subscript::from("A")));
    ///
    /// // No more subscripts at root after `2`
    /// let none = db.order(&local!("DATA"), &key![], Some(&Subscript::from(2))).await?;
    /// assert_eq!(none, None);
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn order(
        &self,
        name: &Name,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        let pin = self.pin();
        Ok(match pin.root(name) {
            Some(root) => self.btree.order_at(root, prefix, after).await?,
            None => None,
        })
    }

    /// Returns a list of all global variable names in the database.
    ///
    /// For persistent databases, this returns globals from the registry.
    /// For in-memory databases, this returns globals from the current version.
    /// Names are returned in sorted order.
    pub async fn list_globals(&self) -> Vec<String> {
        match self.storage.as_ref() {
            Some(s) => s
                .registry_entries()
                .await
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
            None => self
                .current
                .load()
                .roots
                .keys()
                .filter_map(|n| match n {
                    Name::Global(g) => Some(g.to_string()),
                    Name::Local(_) => None,
                })
                .collect(),
        }
    }

    /// Creates a stream of entries from the tree (RUMPS `$COLLECT`).
    ///
    /// This is a RUMPS extension providing stream-based iteration.
    /// Returns a stream of `(Key, Value)` pairs, one for each key that has a
    /// value; a key that only has descendants yields no pair. Use standard
    /// stream combinators (`.filter()`, `.map()`, etc.) for filtering and
    /// transformation. Read-only operation; no WAL logging.
    ///
    /// The stream reads only the version that was current when it was
    /// created, however many commits are published while it is open. It
    /// keeps that version alive until it ends or is dropped, whichever
    /// comes first, so a stream kept open but not polled holds back the
    /// reclamation of everything committed since.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    /// use rumps_types::{local, key, Scan, Value};
    /// use futures::TryStreamExt;
    ///
    /// let db = Database::in_memory().await?;
    /// let name = local!("DATA");
    /// db.set(&name, &key![1, "A"], Value::from("x")).await?;
    /// db.set(&name, &key![1, "B"], Value::from("y")).await?;
    /// db.set(&name, &key![2, "A"], Value::from("z")).await?;
    ///
    /// // `{1}` and `{2}` have descendants but no value, so they are skipped
    /// let results: Vec<_> = db.collect(&name, Scan::forward(..)).await?
    ///     .try_collect()
    ///     .await?;
    /// assert_eq!(results.len(), 3);
    /// assert_eq!(results[0], (key![1, "A"], Value::from("x")));
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn collect(
        &self,
        name: &Name,
        scan: impl Into<Scan>,
    ) -> Result<impl Stream<Item = Result<(Key, Value)>> + Send + '_> {
        Ok(self.entries(self.pin(), name, scan.into(), None))
    }

    /// Creates a stream of the entries of `name` in `pin` over `scan`; the
    /// stream owns `pin` until it ends or is dropped. A name whose tree is
    /// empty in `pin` yields an empty stream and releases `pin` at once,
    /// since it has no node to keep alive.
    ///
    /// A forward scan with `past` set starts after `past` and all of its
    /// descendants instead of at its start bound. No bound on a `Scan` can
    /// express that start when the last subscript of `past` has no
    /// successor, so transaction reads use it to step over a killed subtree
    /// without reading any of its entries.
    pub(crate) fn entries(
        &self,
        pin: Arc<Version>,
        name: &Name,
        scan: Scan,
        past: Option<Key>,
    ) -> BoxStream<'_, Result<(Key, Value)>> {
        match pin.root(name) {
            Some(root) => self
                .btree
                .entries_at(pin, root, scan, past)
                .err_into()
                .boxed(),
            None => stream::empty().boxed(),
        }
    }

    /// Returns diagnostic statistics for the database.
    ///
    /// Use this method for debugging and monitoring. The returned
    /// [`DatabaseStats`] aggregates statistics from all components.
    ///
    /// **Note**: The `btree` field requires the `debug` feature to be enabled.
    /// Without it, B-tree stats (node count, key count, splits, merges, etc.)
    /// will be zeros. Other fields (`root_count`, `versions`, `dirty`,
    /// `storage`, `active_txns`, `in_memory`) are always available.
    ///
    /// # Examples
    ///
    /// ```
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    ///
    /// let db = Database::in_memory().await?;
    /// let stats = db.debug().await;
    ///
    /// assert!(stats.in_memory);
    /// assert_eq!(stats.active_txns, 0);
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub async fn debug(&self) -> DatabaseStats {
        let dirty = match &self.storage {
            Some(s) => Some(s.dirty_stats().await),
            None => None,
        };
        let storage = match &self.storage {
            Some(s) => Some(s.metadata().await),
            None => None,
        };
        DatabaseStats {
            root_count: self.root_count(),
            versions: self.current.load().stats(),
            btree: self.btree.stats().await,
            dirty,
            storage,
            active_txns: self.txn_manager.active_count().await,
            in_memory: self.storage.is_none(),
        }
    }
}

// Internal methods
impl Database {
    fn dump_blocking(src: &Path, dest: &Path) -> crate::error::Result<()> {
        let out = fs::File::create(dest).map_err(|e| StorageError::Io {
            op: "create archive".into(),
            path: dest.to_path_buf(),
            source: e,
        })?;

        let mut ar = tar::Builder::new(out);

        ar.append_path_with_name(
            src.join(Disk::DATA_FILE_NAME),
            Disk::DATA_FILE_NAME,
        )
        .map_err(|e| StorageError::Io {
            op: "archive data file".into(),
            path: src.join(Disk::DATA_FILE_NAME),
            source: e,
        })?;

        let wal_dir = src.join(Disk::WAL_DIR_NAME);
        if wal_dir.is_dir() {
            ar.append_dir_all(Disk::WAL_DIR_NAME, &wal_dir)
                .map_err(|e| StorageError::Io {
                    op: "archive wal directory".into(),
                    path: wal_dir,
                    source: e,
                })?;
        }

        ar.finish().map_err(|e| StorageError::Io {
            op: "finish archive".into(),
            path: dest.to_path_buf(),
            source: e,
        })?;

        Ok(())
    }

    fn load_blocking(archive: &Path, dest: &Path) -> crate::error::Result<()> {
        fs::create_dir_all(dest).map_err(|e| StorageError::Io {
            op: "create destination".into(),
            path: dest.to_path_buf(),
            source: e,
        })?;

        let canon = dest.canonicalize().map_err(|e| StorageError::Io {
            op: "canonicalize destination".into(),
            path: dest.to_path_buf(),
            source: e,
        })?;

        let file = fs::File::open(archive).map_err(|e| StorageError::Io {
            op: "open archive".into(),
            path: archive.to_path_buf(),
            source: e,
        })?;

        let mut ar = tar::Archive::new(file);

        ar.entries()
            .map_err(|e| StorageError::Io {
                op: "read archive entries".into(),
                path: archive.to_path_buf(),
                source: e,
            })?
            .try_for_each(|entry| {
                let mut entry = entry.map_err(|e| StorageError::Io {
                    op: "read archive entry".into(),
                    path: archive.to_path_buf(),
                    source: e,
                })?;

                let kind = entry.header().entry_type();
                if !kind.is_file() && !kind.is_dir() {
                    Err(StorageError::InvalidOperation(format!(
                        "archive contains unsupported entry type: {:?}",
                        kind,
                    )))?;
                }

                let rel = entry.path().map_err(|e| StorageError::Io {
                    op: "read entry path".into(),
                    path: archive.to_path_buf(),
                    source: e,
                })?;

                let target = canon.join(&rel);
                let resolved = normalize_path(&target);

                if !resolved.starts_with(&canon) {
                    Err(StorageError::InvalidOperation(format!(
                        "archive path escapes destination: {}",
                        rel.display()
                    )))?;
                }

                if kind.is_dir() {
                    fs::create_dir_all(&resolved).map_err(|e| {
                        StorageError::Io {
                            op: "create directory".into(),
                            path: resolved.clone(),
                            source: e,
                        }
                    })?;
                } else {
                    resolved
                        .parent()
                        .map(fs::create_dir_all)
                        .transpose()
                        .map_err(|e| StorageError::Io {
                            op: "create parent directory".into(),
                            path: resolved.clone(),
                            source: e,
                        })?;

                    // Re-canonicalize the parent after `create_dir_all`
                    // to catch pre-existing symlinks in `dest` that
                    // lexical normalization cannot detect.
                    if let Some(parent) = resolved.parent() {
                        let real = parent.canonicalize().map_err(|e| {
                            StorageError::Io {
                                op: "canonicalize parent".into(),
                                path: parent.to_path_buf(),
                                source: e,
                            }
                        })?;

                        if !real.starts_with(&canon) {
                            Err(StorageError::InvalidOperation(format!(
                                "resolved path escapes destination: {}",
                                rel.display()
                            )))?;
                        }
                    }

                    let mut out = fs::File::create(&resolved).map_err(|e| {
                        StorageError::Io {
                            op: "create file".into(),
                            path: resolved.clone(),
                            source: e,
                        }
                    })?;

                    io::copy(&mut entry, &mut out).map_err(|e| {
                        StorageError::Io {
                            op: "extract file".into(),
                            path: resolved,
                            source: e,
                        }
                    })?;
                }

                Ok(())
            })
    }

    /// Applies `ops`, one transaction's operations on `name`, in one
    /// `BTree::apply` to the tree of `name` in the version current under
    /// `publ`, and ends the apply, which moves the nodes it owns into the
    /// node cache. Returns the root the apply left and the garbage it
    /// retired, without publishing either: `Database::publish` does, once
    /// every name of the transaction is applied, so that no reader sees
    /// part of it.
    ///
    /// `Transaction::commit` calls it once per name it writes, after logging
    /// the writes, and recovery once per name of each transaction it
    /// replays; unlike `Database::set`, it writes globals.
    pub(crate) async fn apply(
        &self,
        publ: &Publication,
        name: Name,
        ops: impl IntoIterator<Item = (Key, Op)>,
    ) -> crate::error::Result<Applied> {
        let mut ctx = ApplyCtx::default();
        let root = publ.current().root(&name);
        let root = self.btree.apply(root, ops, &mut ctx).await?;
        let garbage = ctx.finish(&self.btree).await?;
        Ok(Applied {
            name,
            root,
            garbage,
        })
    }

    /// Hands `recs` to the WAL as one contiguous batch, without waiting for
    /// it to be written, and returns the handle that waits for it and yields
    /// the sequence of its last record.
    ///
    /// Batches are written in the order their sends complete, so a commit
    /// calls this under the sequencer, which then fixes log order to
    /// timestamp order.
    ///
    /// Does nothing and returns `None` when `recs` is empty or the database
    /// is in memory.
    pub(crate) async fn wal_send_batch(
        &self,
        recs: Vec<WalRecord>,
    ) -> crate::error::Result<Option<PendingAppend>> {
        match self.storage.as_ref() {
            Some(storage) if !recs.is_empty() => {
                storage.wal_send_batch(recs).await.map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Flushes all dirty pages and metadata to disk.
    ///
    /// For persistent databases, this syncs the WAL and flushes dirty pages.
    /// For in-memory databases, this is a no-op.
    pub(crate) async fn flush(&self) -> crate::error::Result<()> {
        if let Some(storage) = self.storage.as_ref() {
            storage.wal_sync_if_needed().await?;
            let bt = &self.btree;
            storage
                .flush_with_resolver(|nid| bt.resolve_node(nid))
                .await?;
        }
        Ok(())
    }

    /// Returns the underlying B-tree.
    fn btree(&self) -> Arc<BTree> {
        Arc::clone(&self.btree)
    }

    /// Creates a database with a custom B-tree.
    ///
    /// Useful for testing with specific B-tree configurations. It is
    /// `async` because the reclaimer it starts needs a runtime.
    async fn with_btree(
        btree: Arc<BTree>,
        txn_manager: Arc<TransactionManager>,
    ) -> crate::error::Result<Self> {
        let publ = Self::initial(&btree, OrdMap::new()).await;
        Ok(Self {
            current: publ.readers(),
            sequencer: Arc::new(Mutex::new(Sequencer::new(publ.current().ts))),
            publication: Arc::new(Mutex::new(publ)),
            btree,
            storage: None,
            txn_manager,
            closed: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Replays `redo`, the committed operations `Disk::open` read from the
    /// WAL, into the tree, in log order.
    ///
    /// This is called during `open()` to bring the database to a consistent
    /// state after a crash or unclean shutdown.
    ///
    /// Each transaction is replayed with one `Database::apply` per name it
    /// wrote, as `Transaction::commit` applied it, and published as one
    /// version at a timestamp of its own, carrying the WAL position of the
    /// last record replayed into it. A commit logs its records as one
    /// contiguous batch, so the records of a transaction form one run of
    /// the log; a transaction whose records were not contiguous would only
    /// take one apply per name and one version per run, each still in log
    /// order.
    async fn recover(
        &self,
        redo: Vec<CommittedOp>,
    ) -> crate::error::Result<()> {
        // The operations of one run of a transaction's records, by name, each
        // name's in log order
        struct Run {
            txn_id: TransactionId,
            /// The WAL position of the run's last record so far, which the
            /// version the run publishes carries.
            seq: WalSequence,
            ops: BTreeMap<Name, Vec<(Key, Op)>>,
        }

        let runs = redo.into_iter().fold(Vec::<Run>::new(), |mut runs, c| {
            let (name, key, op) = match c.op {
                WalOp::Set { name, key, value } => (name, key, Op::Set(value)),
                WalOp::Kill { name, key } => (name, key, Op::Kill),
            };
            match runs.last_mut() {
                Some(r) if r.txn_id == c.txn_id => {
                    r.seq = c.seq;
                    r.ops.entry(name).or_default().push((key, op));
                }
                _ => runs.push(Run {
                    txn_id: c.txn_id,
                    seq: c.seq,
                    ops: BTreeMap::from([(name, vec![(key, op)])]),
                }),
            }
            runs
        });

        let mut publ = self.publication.lock().await;
        stream::iter(runs.into_iter().map(Ok))
            .try_fold(&mut *publ, |publ, r| async move {
                let seq = r.seq;
                let applied = stream::iter(r.ops.into_iter().map(Ok))
                    .and_then(|(name, ops)| self.apply(publ, name, ops))
                    .try_collect()
                    .await?;
                let ts = self.sequencer.lock().await.next_ts();
                self.publish(publ, ts, Some(seq), applied).await?;
                Ok(publ)
            })
            .await
            .map(drop)
    }

    /// The publication of a database whose names have the trees rooted at
    /// `roots` in `btree`, at timestamp `0`, on a chain whose garbage goes
    /// to a new reclaimer of `btree`.
    ///
    /// Every commit has a newer timestamp, since the `Sequencer` built from
    /// it hands out timestamps from `1`.
    async fn initial(
        btree: &Arc<BTree>,
        roots: OrdMap<Name, NodeId>,
    ) -> Publication {
        let ts = TransactionTimestamp::from(0);
        let chain = Arc::new(Chain::new(Self::reclaimer(btree).await, ts));
        Publication::new(Version::new(ts, None, roots, chain))
    }

    /// Starts the background reclaimer of `btree`, and returns the chain's
    /// half of it: the sender that feeds it the garbage of each released
    /// version, and the backlog of what it has not freed yet.
    ///
    /// The reclaimer frees garbage one item at a time, in the order it
    /// arrives, with `BTree::reclaim`, counting each item off as it goes,
    /// and ends once the sender and every clone of it are dropped, which
    /// happens when every version of the chain is. It holds `btree`
    /// weakly, so that it does not keep the storage, and the lock on its
    /// directory, alive after the last handle to the database is dropped;
    /// garbage released after that needs no freeing. A failure to free an
    /// item leaks its pages and is reported on `stderr`, since no caller
    /// is waiting for it.
    ///
    /// It is `async` because it spawns, which needs a runtime.
    async fn reclaimer(btree: &Arc<BTree>) -> Reclaimer {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let backlog = Arc::new(Backlog::default());
        let reclaim = Reclaimer::new(tx, Arc::clone(&backlog));
        let bt = Arc::downgrade(btree);
        tokio::spawn(
            stream::poll_fn(move |cx| rx.poll_recv(cx))
                .flat_map(stream::iter)
                .for_each(move |g| {
                    let bt = bt.upgrade();
                    let backlog = Arc::clone(&backlog);
                    async move {
                        if let Some(bt) = bt {
                            bt.reclaim(g).await.unwrap_or_else(|e| {
                                eprintln!("rumps: failed to reclaim {g:?}: {e}")
                            })
                        }
                        // The item has left the queue either way: freed,
                        // leaked by the failure above, or dropped because
                        // the tree it belonged to is already gone
                        backlog.free(&g);
                    }
                }),
        );
        reclaim
    }

    /// Pins the current version: no node reachable from it is freed until
    /// the returned `Arc` and every clone of it are dropped.
    ///
    /// One atomic load, with no lock and no work per name.
    pub(crate) fn pin(&self) -> Arc<Version> {
        self.current.load_full()
    }

    /// Gets the value of `name` at `key` in `pin`.
    pub(crate) async fn get_from(
        &self,
        pin: &Version,
        name: &Name,
        key: &Key,
    ) -> Result<Option<Value>> {
        Ok(match pin.root(name) {
            Some(root) => self.btree.get_at(root, key).await?,
            None => None,
        })
    }

    /// Publishes, under `publ`, the version that follows the current one at
    /// timestamp `ts` and WAL position `seq`, or the current version's when
    /// `seq` is `None`. In it, each name of `applied` has the root its apply
    /// left, or no root when the apply emptied its tree, and the version it
    /// supersedes receives the garbage of every apply in `applied`.
    ///
    /// Once the version is published, the registry follows the root of
    /// each persistent global in `applied`.
    pub(crate) async fn publish(
        &self,
        publ: &mut Publication,
        ts: TransactionTimestamp,
        seq: Option<WalSequence>,
        mut applied: Vec<Applied>,
    ) -> crate::error::Result<()> {
        let garbage = applied
            .iter_mut()
            .flat_map(|a| mem::take(&mut a.garbage))
            .collect();
        publ.publish(
            ts,
            seq,
            |roots| {
                applied.iter().for_each(|a| match a.root {
                    Some(r) => {
                        roots.insert(a.name.clone(), r);
                    }
                    None => {
                        roots.remove(&a.name);
                    }
                })
            },
            garbage,
        )?;

        stream::iter(applied.into_iter().map(Ok))
            .try_for_each(|a| async move {
                match (a.name, self.storage.as_ref(), a.root) {
                    (Name::Global(g), Some(s), Some(r)) => {
                        s.registry_insert(g.to_string(), page::PageId::from(r))
                            .await
                    }
                    (Name::Global(g), Some(s), None) => {
                        s.registry_remove(&g).await
                    }
                    _ => Ok(()),
                }
            })
            .await
    }

    /// The root of the tree of `name` in the current version, or `None`
    /// when its tree is empty.
    fn get_root(&self, name: &Name) -> Option<NodeId> {
        self.current.load().root(name)
    }

    /// Gets or creates the root of the tree of `name` under `publ`.
    ///
    /// When `name` has no tree, creates an empty one and publishes it with
    /// `update_root`, so a `set` or `increment` that creates a name
    /// publishes twice, once for the empty tree and once for the write, and
    /// a reader can pin the version in between, in which the name exists
    /// with an empty tree. Task `6.10` removes both, along with this method,
    /// when a write to a local becomes an implicit commit whose
    /// `BTree::apply` creates the tree from `None`.
    async fn ensure_root(
        &self,
        publ: &mut Publication,
        name: &Name,
    ) -> crate::error::Result<NodeId> {
        match publ.current().root(name) {
            Some(root) => Ok(root),
            None => {
                let root = self.btree.create_tree().await?;
                self.update_root(publ, name, root).await.map(|()| root)
            }
        }
    }

    /// Publishes, under `publ`, a version in which `name` has no tree, at a
    /// timestamp of its own; for a persistent global, also removes it from
    /// the registry.
    ///
    /// This does NOT delete the tree's nodes; use `delete_tree()` on the
    /// B-tree for that. This only removes the mapping from `name` to its
    /// root.
    async fn remove_root(
        &self,
        publ: &mut Publication,
        name: &Name,
    ) -> crate::error::Result<()> {
        let ts = self.sequencer.lock().await.next_ts();
        let applied = Applied {
            name: name.clone(),
            root: None,
            garbage: Vec::new(),
        };
        self.publish(publ, ts, None, vec![applied]).await
    }

    /// Publishes, under `publ`, a version in which `new_root` is the root of
    /// the tree of `name`, at a timestamp of its own; for a persistent
    /// global, also records it in the registry.
    ///
    /// Called after operations that change the tree structure (splits,
    /// merges) which may result in a new root `NodeId`.
    async fn update_root(
        &self,
        publ: &mut Publication,
        name: &Name,
        new_root: NodeId,
    ) -> crate::error::Result<()> {
        let ts = self.sequencer.lock().await.next_ts();
        let applied = Applied {
            name: name.clone(),
            root: Some(new_root),
            garbage: Vec::new(),
        };
        self.publish(publ, ts, None, vec![applied]).await
    }

    /// Returns the number of names with a root in the current version.
    fn root_count(&self) -> usize {
        self.current.load().roots.len()
    }
}

/// What applying one name's operations left: the root of the name's tree
/// after the apply, or `None` when the apply emptied it, and the nodes the
/// apply retired, which stay allocated until no reader can reach them.
///
/// `Database::publish` installs both, for every name of a commit at once.
#[derive(Debug)]
pub(crate) struct Applied {
    /// The name whose tree was applied to.
    name: Name,
    /// The root the apply left, or `None` for an empty tree.
    root: Option<NodeId>,
    /// The nodes the apply retired.
    garbage: Vec<Garbage>,
}

/// Automatic cleanup on drop.
///
/// When the last `Database` handle to a storage engine is dropped, this
/// implementation flushes all pending writes to disk. This provides a
/// safety net for cleanup, similar to how dropping a file handle closes it.
///
/// # How it works
///
/// - Skips cleanup if [`close()`] was already called
/// - Uses `Arc::strong_count` to detect if this is the last handle
/// - Uses `tokio::task::block_in_place` to safely block on async I/O
/// - Errors are printed to stderr (no panic in drop)
///
/// # Explicit close
///
/// For proper error handling, call [`close()`] explicitly. The `Drop`
/// impl is a best-effort fallback, not a replacement for explicit cleanup.
///
/// [`close()`]: Self::close
impl Drop for Database {
    fn drop(&mut self) {
        // Skip if `Self::close` was already called
        let already_closed = self.closed.load(atomic::Ordering::Acquire);

        if !already_closed {
            // Only flush if we're the last `Database` handle to this storage.
            self.storage
                .as_ref()
                .filter(|s| Arc::strong_count(s) == 1)
                .into_iter()
                .for_each(|storage| {
                    let bt = &self.btree;
                    let result = tokio::runtime::Handle::try_current()
                        .map_err(|e| {
                            StorageError::InvalidOperation(e.to_string())
                        })
                        .and_then(|handle| {
                            tokio::task::block_in_place(|| {
                                handle.block_on(async {
                                    storage.wal_sync_if_needed().await?;
                                    storage
                                        .flush_with_resolver(|nid| {
                                            bt.resolve_node(nid)
                                        })
                                        .await
                                })
                            })
                        });

                    if let Err(e) = result {
                        eprintln!(
                            "rumps: failed to flush database on drop: {e}"
                        );
                    }
                    storage.shutdown_sync_task();
                });
        }
    }
}

/// Diagnostic statistics for a [`Database`].
///
/// Aggregates statistics from the B-tree, page cache, storage engine, and
/// transaction manager. Use [`Database::debug()`] to obtain this.
#[derive(Debug, Clone)]
pub struct DatabaseStats {
    /// Number of names (globals + locals) with a nonempty tree in the
    /// current version.
    ///
    /// For a persistent database this counts every global in the registry
    /// from the moment it opens, not only the ones accessed since.
    pub root_count: usize,
    /// Published versions, the oldest pin and the garbage it holds back.
    pub versions: VersionStats,
    /// B-tree statistics (requires `debug` feature; zeros otherwise).
    pub btree: BTreeStats,
    /// Dirty page statistics (persistent DBs only).
    pub dirty: Option<DirtyPageStats>,
    /// Storage metadata (persistent DBs only).
    pub storage: Option<StorageMetadata>,
    /// Number of active transactions.
    pub active_txns: usize,
    /// Whether this is an in-memory database.
    pub in_memory: bool,
}

/// Builder for creating [`Database`] instances with custom configuration.
///
/// For most use cases, prefer the simple constructors:
/// - [`Database::in_memory()`] - ephemeral in-memory database
/// - [`Database::create()`] - new persistent database with defaults
/// - [`Database::open()`] - open existing persistent database
///
/// Use the builder for advanced configuration when **creating** a database:
///
/// ```no_run
/// # tokio_test::block_on(async {
/// use rumps_storage::{Database, SyncMode};
///
/// let db = Database::builder()
///     .cache_size(4096)              // 4096 pages (~16 MiB)
///     .sync_mode(SyncMode::Immediate)
///     .min_degree(5)                 // B-tree branching factor
///     .create("./data")
///     .await?;
///
/// // Later, just open - config is restored automatically
/// let db = Database::open("./data").await?;
/// # Ok::<(), rumps_storage::Error>(())
/// # });
/// ```
///
/// For in-memory databases with custom B-tree settings:
///
/// ```
/// # tokio_test::block_on(async {
/// use rumps_storage::Database;
///
/// let db = Database::builder()
///     .min_degree(5)
///     .in_memory().await?;
/// # Ok::<(), rumps_storage::Error>(())
/// # });
/// ```
///
/// # Configuration Persistence
///
/// All configuration is persisted to the database's metadata page when
/// creating. On reopen via [`Database::open()`], the stored configuration
/// is restored automatically.
///
/// # Why No `open()` Method?
///
/// The builder intentionally only has [`create()`] and [`in_memory()`].
/// Since all configuration is persisted at creation time and restored
/// automatically on open, there's no need to specify config when opening.
/// Use [`Database::open()`] directly to open an existing database.
///
/// [`create()`]: Self::create
/// [`in_memory()`]: Self::in_memory
#[derive(Debug, Clone, Default)]
pub struct DatabaseBuilder {
    storage_config: StorageConfig,
    min_degree: Option<usize>,
    max_memory_bytes: Option<usize>,
}

impl DatabaseBuilder {
    /// Sets the page cache size in pages.
    ///
    /// Default: `1024` pages (~4 MiB at 4KB page size).
    pub fn cache_size(mut self, pages: usize) -> Self {
        self.storage_config.cache_size = pages;
        self
    }

    /// Sets maximum database size in pages.
    ///
    /// `None` means unlimited growth. Default: `None`.
    pub fn max_pages(mut self, pages: u64) -> Self {
        self.storage_config.max_pages = Some(pages);
        self
    }

    /// Sets WAL sync mode.
    ///
    /// Default: [`SyncMode::OnCommit`].
    pub fn sync_mode(mut self, mode: SyncMode) -> Self {
        self.storage_config.wal_config.sync_mode = mode;
        self
    }

    /// Sets WAL file rotation size in bytes.
    ///
    /// Default: `64` MiB.
    pub fn wal_max_file_size(mut self, bytes: u64) -> Self {
        self.storage_config.wal_config.max_file_size = bytes;
        self
    }

    /// Sets B-tree minimum degree (branching factor).
    ///
    /// Nodes contain `t-1` to `2t-1` keys. Default: `3`.
    pub fn min_degree(mut self, deg: usize) -> Self {
        self.min_degree = Some(deg);
        self
    }

    /// Sets memory limit for in-memory operations.
    ///
    /// Default: unlimited.
    pub fn max_memory_bytes(mut self, bytes: usize) -> Self {
        self.max_memory_bytes = Some(bytes);
        self
    }

    /// Creates a new in-memory database with these settings.
    ///
    /// In-memory databases ignore storage configuration (cache size, WAL, etc.)
    /// but respect B-tree settings (`min_degree`, `max_memory_bytes`).
    pub async fn in_memory(self) -> Result<Database> {
        let mut builder = BTreeBuilder::default();
        if let Some(deg) = self.min_degree {
            builder = builder.min_degree(deg);
        }
        if let Some(bytes) = self.max_memory_bytes {
            builder = builder.max_memory_bytes(bytes);
        }
        Ok(Database::with_btree(
            Arc::new(builder.build()?),
            Arc::new(TransactionManager::default()),
        )
        .await?)
    }

    /// Creates a new persistent database in the specified directory.
    ///
    /// The path should be a directory (created if it doesn't exist).
    /// All configuration is persisted to the database's metadata page,
    /// so subsequent calls to [`Database::open()`] will restore the same
    /// configuration without needing to specify it again.
    pub async fn create(self, path: impl AsRef<Path>) -> Result<Database> {
        let deg = self.min_degree.unwrap_or(3) as u16;
        let storage = Arc::new(
            Disk::create(
                path.as_ref(),
                self.storage_config,
                deg,
                self.max_memory_bytes,
            )
            .await?,
        );

        let mut builder = BTreeBuilder::default()
            .storage(Arc::clone(&storage))
            .min_degree(deg as usize);
        if let Some(bytes) = self.max_memory_bytes {
            builder = builder.max_memory_bytes(bytes);
        }

        let btree = Arc::new(builder.build()?);

        let publ = Database::initial(&btree, OrdMap::new()).await;
        Ok(Database {
            current: publ.readers(),
            sequencer: Arc::new(Mutex::new(Sequencer::new(publ.current().ts))),
            publication: Arc::new(Mutex::new(publ)),
            btree,
            storage: Some(storage),
            txn_manager: Arc::new(TransactionManager::default()),
            closed: Arc::new(AtomicBool::new(false)),
        })
    }
}

/// Builder for opening a database with config overrides.
///
/// Created via [`Database::open_override`]. Overrides are applied at open time
/// but NOT persisted; subsequent opens without overrides use the stored config.
///
/// # Examples
///
/// ```no_run
/// # tokio_test::block_on(async {
/// use rumps_storage::{Database, SyncMode};
///
/// // Open with overridden sync mode for this session only
/// let db = Database::open_override("./data")
///     .sync_mode(SyncMode::Relaxed)
///     .cache_size(8192)
///     .open()
///     .await?;
///
/// // Next `Database::open("./data")` uses original stored config
/// # Ok::<(), rumps_storage::Error>(())
/// # });
/// ```
pub struct DatabaseOverride {
    path: PathBuf,
    config: SafeReconfiguration,
}

impl DatabaseOverride {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            config: SafeReconfiguration::default(),
        }
    }
}

impl DatabaseOverride {
    /// Sets the page cache size override.
    pub fn cache_size(mut self, pages: usize) -> Self {
        self.config.cache_size = Some(pages);
        self
    }

    /// Sets the WAL sync mode override.
    pub fn sync_mode(mut self, mode: SyncMode) -> Self {
        self.config.sync_mode = Some(mode);
        self
    }

    /// Sets the WAL file rotation size override.
    pub fn wal_max_file_size(mut self, bytes: u64) -> Self {
        self.config.wal_max_file_size = Some(bytes);
        self
    }

    /// Opens the database with the configured overrides.
    ///
    /// Reads stored config from metadata, applies overrides, then opens.
    /// Overrides are NOT persisted.
    pub async fn open(self) -> Result<Database> {
        let Opened { disk, redo } =
            Disk::open_with_overrides(&self.path, self.config).await?;
        let storage = Arc::new(disk);

        let deg = storage.min_degree().await as usize;
        let mut builder = BTreeBuilder::default()
            .storage(Arc::clone(&storage))
            .min_degree(deg);
        if let Some(bytes) = storage.max_memory_bytes().await {
            builder = builder.max_memory_bytes(bytes);
        }

        let btree = Arc::new(builder.build()?);

        let roots = storage
            .registry_entries()
            .await
            .into_iter()
            .map(|(g, pid)| (Name::Global(g.into()), NodeId::from(pid)))
            .collect();

        let publ = Database::initial(&btree, roots).await;
        let db = Database {
            current: publ.readers(),
            sequencer: Arc::new(Mutex::new(Sequencer::new(publ.current().ts))),
            publication: Arc::new(Mutex::new(publ)),
            btree,
            storage: Some(Arc::clone(&storage)),
            txn_manager: Arc::new(TransactionManager::default()),
            closed: Arc::new(AtomicBool::new(false)),
        };

        db.recover(redo).await?;

        Ok(db)
    }
}

/// Builder for reconfiguring a closed database's persistent settings.
///
/// Created via [`Database::reconfigure`]. Unlike [`Database::open_override`],
/// changes made here ARE persisted to the database's metadata page and will be
/// used by all subsequent opens.
///
/// The database must be closed before reconfiguring. If another process has
/// the database open, `apply()` will fail with [`StorageError::DatabaseLocked`].
///
/// # Examples
///
/// ```no_run
/// # tokio_test::block_on(async {
/// use rumps_storage::{Database, SyncMode};
///
/// // Permanently change sync mode
/// Database::reconfigure("./data")
///     .sync_mode(SyncMode::Immediate)
///     .cache_size(4096)
///     .apply()?;
///
/// // All future opens use new config
/// let db = Database::open("./data").await?;
/// # Ok::<(), rumps_storage::Error>(())
/// # });
/// ```
///
/// [`StorageError::DatabaseLocked`]: crate::StorageError::DatabaseLocked
pub struct DatabaseReconfigure {
    path: PathBuf,
    config: SafeReconfiguration,
}

// Make struct fields and construction internal-only; the struct is public
// but can only be created via `Database::reconfigure()`.
impl DatabaseReconfigure {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            config: SafeReconfiguration::default(),
        }
    }
}

impl DatabaseReconfigure {
    /// Sets the page cache size (number of pages).
    pub fn cache_size(mut self, pages: usize) -> Self {
        self.config.cache_size = Some(pages);
        self
    }

    /// Sets the WAL sync mode.
    pub fn sync_mode(mut self, mode: SyncMode) -> Self {
        self.config.sync_mode = Some(mode);
        self
    }

    /// Sets the WAL file rotation size in bytes.
    pub fn wal_max_file_size(mut self, bytes: u64) -> Self {
        self.config.wal_max_file_size = Some(bytes);
        self
    }

    /// Converts this reconfiguration into a full rebuild operation.
    ///
    /// Unlike `apply()`, a rebuild copies data to a new database file,
    /// allowing unsafe config changes like `min_degree` that affect
    /// B-tree node layout.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # tokio_test::block_on(async {
    /// use rumps_storage::Database;
    ///
    /// let out = Database::reconfigure("./data")
    ///     .cache_size(4096)  // safe change
    ///     .rebuild()
    ///     .min_degree(5)     // unsafe change; requires rebuild
    ///     .output("./data_new")
    ///     .apply()
    ///     .await?;
    /// # Ok::<(), rumps_storage::Error>(())
    /// # });
    /// ```
    pub fn rebuild(self) -> DatabaseRebuild {
        let mut rb = DatabaseRebuild::new(self.path);
        rb.safe = self.config;
        rb
    }

    /// Applies the configuration changes to the database.
    ///
    /// This method:
    /// 1. Acquires an exclusive lock on the database
    /// 2. Reads the existing metadata
    /// 3. Applies the configured changes
    /// 4. Writes the updated metadata back
    /// 5. Syncs to disk for durability
    ///
    /// Fails if the database is currently open or the directory doesn't exist.
    pub fn apply(self) -> crate::error::Result<()> {
        if !self.path.exists() {
            Err(StorageError::InvalidOperation(format!(
                "database directory does not exist: {}",
                self.path.display()
            )))?;
        }

        let lock_path = self.path.join("db.lock");

        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| StorageError::Io {
                op: "open lock file".into(),
                path: lock_path.clone(),
                source: e,
            })?;

        lock_file.try_lock_exclusive().map_err(|_| {
            StorageError::DatabaseLocked {
                path: self.path.clone(),
            }
        })?;

        let data_path = self.path.join("data.db");

        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&data_path)
            .map_err(|e| StorageError::Io {
                op: "open data file".into(),
                path: data_path.clone(),
                source: e,
            })?;

        let mut sb_buf = vec![0u8; page::PAGE_SIZE];

        file.seek(SeekFrom::Start(0))
            .map_err(|e| StorageError::Io {
                op: "seek to superblock".into(),
                path: data_path.clone(),
                source: e,
            })?;

        file.read_exact(&mut sb_buf).map_err(|e| StorageError::Io {
            op: "read superblock".into(),
            path: data_path.clone(),
            source: e,
        })?;

        let superblock = Superblock::deserialize(&sb_buf)?;

        let meta_pid = superblock.metadata_root.ok_or_else(|| {
            StorageError::InvalidOperation(
                "database has no metadata page".into(),
            )
        })?;

        let mut meta_buf = vec![0u8; page::PAGE_SIZE];

        file.seek(SeekFrom::Start(meta_pid.byte_offset()))
            .map_err(|e| StorageError::Io {
                op: "seek to metadata".into(),
                path: data_path.clone(),
                source: e,
            })?;
        file.read_exact(&mut meta_buf)
            .map_err(|e| StorageError::Io {
                op: "read metadata".into(),
                path: data_path.clone(),
                source: e,
            })?;

        let mut metadata = MetadataPage::deserialize(&meta_buf)?;

        metadata.validate_runtime()?;

        if let Some(cs) = self.config.cache_size {
            metadata.cache_size = cs as u64;
        }
        if let Some(sm) = self.config.sync_mode {
            let (mode, interval) = sm.to_raw();
            metadata.sync_mode = mode;
            metadata.sync_interval_ms = interval;
        }
        if let Some(ws) = self.config.wal_max_file_size {
            metadata.wal_max_file_size = ws;
        }

        let new_meta = metadata.serialize();

        file.seek(SeekFrom::Start(meta_pid.byte_offset()))
            .map_err(|e| StorageError::Io {
                op: "seek to metadata for write".into(),
                path: data_path.clone(),
                source: e,
            })?;

        file.write_all(&new_meta).map_err(|e| StorageError::Io {
            op: "write metadata".into(),
            path: data_path.clone(),
            source: e,
        })?;

        file.sync_all().map_err(|e| StorageError::Io {
            op: "sync data file".into(),
            path: data_path,
            source: e,
        })?;

        Ok(())
    }
}

/// Builder for rebuilding a database with different configuration.
///
/// Created via [`DatabaseReconfigure::rebuild`]. Unlike [`DatabaseReconfigure`],
/// this allows changing ALL config fields (including unsafe ones like `min_degree`
/// that affect B-tree layout) by copying data to a new database file.
///
/// The source database is opened read-only, and data is streamed to the
/// destination without loading everything into memory.
///
/// # Examples
///
/// ```no_run
/// # tokio_test::block_on(async {
/// use rumps_storage::Database;
///
/// // Rebuild with different B-tree degree and limits
/// let out = Database::reconfigure("./data")
///     .rebuild()
///     .min_degree(5)
///     .max_pages(Some(10000))
///     .output("./data_new")
///     .apply()
///     .await?;
///
/// // Original "./data" unchanged; new database at `out`
/// let db = Database::open(&out).await?;
/// # Ok::<(), rumps_storage::Error>(())
/// # });
/// ```
pub struct DatabaseRebuild {
    src: PathBuf,
    output: Option<PathBuf>,
    // Safe config
    safe: SafeReconfiguration,
    // Unsafe config
    min_degree: Option<usize>,
    max_pages: Option<Option<u64>>,
    max_memory_bytes: Option<Option<usize>>,
    /// Entries per transaction batch during copy.
    batch_size: usize,
}

impl DatabaseRebuild {
    fn new(src: PathBuf) -> Self {
        Self {
            src,
            output: None,
            safe: SafeReconfiguration::default(),
            min_degree: None,
            max_pages: None,
            max_memory_bytes: None,
            batch_size: 1000,
        }
    }
}

impl DatabaseRebuild {
    /// Sets the page cache size (number of pages) for the rebuilt database.
    pub fn cache_size(mut self, pages: usize) -> Self {
        self.safe.cache_size = Some(pages);
        self
    }

    /// Sets the WAL sync mode for the rebuilt database.
    pub fn sync_mode(mut self, mode: SyncMode) -> Self {
        self.safe.sync_mode = Some(mode);
        self
    }

    /// Sets the WAL file rotation size for the rebuilt database.
    pub fn wal_max_file_size(mut self, bytes: u64) -> Self {
        self.safe.wal_max_file_size = Some(bytes);
        self
    }

    /// Sets the B-tree minimum degree (branching factor) for the rebuilt database.
    ///
    /// This is an unsafe config change that affects B-tree node structure.
    pub fn min_degree(mut self, deg: usize) -> Self {
        self.min_degree = Some(deg);
        self
    }

    /// Sets the maximum number of pages for the rebuilt database.
    ///
    /// `None` means unlimited. This is an unsafe config change.
    pub fn max_pages(mut self, pages: Option<u64>) -> Self {
        self.max_pages = Some(pages);
        self
    }

    /// Sets the memory limit for B-tree operations in the rebuilt database.
    ///
    /// `None` means unlimited. This is an unsafe config change.
    pub fn max_memory_bytes(mut self, bytes: Option<usize>) -> Self {
        self.max_memory_bytes = Some(bytes);
        self
    }

    /// Sets the destination path for the rebuilt database.
    ///
    /// **Required.** The output path must be different from the source.
    pub fn output(mut self, path: impl AsRef<Path>) -> Self {
        self.output = Some(path.as_ref().to_path_buf());
        self
    }

    /// Sets the number of entries to batch per transaction during copy.
    ///
    /// Lower values use less memory but may be slower. Default: `1000`.
    pub fn batch_size(mut self, n: usize) -> Self {
        self.batch_size = n;
        self
    }

    /// Applies the rebuild, copying data to the new database. Fails if no
    /// output path was specified or the output path already exists.
    pub async fn apply(self) -> Result<PathBuf> {
        let out = self.output.ok_or_else(|| {
            StorageError::InvalidOperation(
                "rebuild requires output path".into(),
            )
        })?;

        // Check output doesn't exist
        if out.exists() {
            Err(StorageError::InvalidOperation(format!(
                "output path already exists: {}",
                out.display()
            )))?;
        }

        // Open source with relaxed sync (read-only intent)
        let src_db = Database::open_override(&self.src)
            .sync_mode(SyncMode::Relaxed)
            .open()
            .await?;

        // Read source metadata to get defaults
        let src_storage = src_db.storage.as_ref().ok_or_else(|| {
            StorageError::InvalidOperation(
                "source must be a file-backed database".into(),
            )
        })?;
        let src_deg = src_storage.min_degree().await as usize;
        let src_mem = src_storage.max_memory_bytes().await;
        let src_cfg = src_storage.config();

        // Build destination config
        let mut builder = Database::builder();

        // Apply safe config (use source as fallback)
        builder = builder
            .cache_size(self.safe.cache_size.unwrap_or(src_cfg.cache_size));
        builder = builder.sync_mode(
            self.safe.sync_mode.unwrap_or(src_cfg.wal_config.sync_mode),
        );
        builder = builder.wal_max_file_size(
            self.safe
                .wal_max_file_size
                .unwrap_or(src_cfg.wal_config.max_file_size),
        );

        // Apply unsafe config
        builder = builder.min_degree(self.min_degree.unwrap_or(src_deg));

        match self.max_pages {
            Some(Some(p)) => builder = builder.max_pages(p),
            Some(None) => { /* unlimited; don't set */ }
            None => {
                if let Some(p) = src_cfg.max_pages {
                    builder = builder.max_pages(p);
                }
            }
        }

        match self.max_memory_bytes {
            Some(Some(b)) => builder = builder.max_memory_bytes(b),
            Some(None) => { /* unlimited; don't set */ }
            None => {
                if let Some(b) = src_mem {
                    builder = builder.max_memory_bytes(b);
                }
            }
        }

        // Create destination
        let dst_db = builder.create(&out).await?;

        // Copy all globals
        let globals = src_db.list_globals().await;
        let batch_sz = self.batch_size;

        // Process each global sequentially
        let copy_result = stream::iter(globals)
            .map(Ok::<_, rumps_types::Error>)
            .try_for_each(|gname| {
                let src = &src_db;
                let dst = &dst_db;
                async move { copy_global(src, dst, &gname, batch_sz).await }
            })
            .await;

        // Close both databases (regardless of copy result)
        let close_src = src_db.close().await;
        let close_dst = dst_db.close().await;

        // Propagate errors in order
        copy_result?;
        close_src?;
        close_dst?;

        Ok(out)
    }
}

/// Copies all entries from one global to another database in batches.
///
/// Uses `while let` iteration to process entries in chunks, avoiding
/// memory blowup on large globals.
async fn copy_global(
    src: &Database,
    dst: &Database,
    gname: &str,
    batch_sz: usize,
) -> Result<()> {
    let name = Name::Global(gname.into());
    let mut start: Option<Key> = None;

    // Process in batches using while-let (allowed per CLAUDE.md)
    while let Some(batch) =
        collect_batch(src, &name, start.as_ref(), batch_sz).await?
    {
        // Get last key for next iteration
        start = batch.last().map(|(k, _)| k.clone());

        // Insert batch into destination via transaction
        insert_batch(dst, &name, batch).await?;
    }

    Ok(())
}

/// Collects up to `batch_sz` entries from a global starting after `start`.
///
/// Returns `None` when there are no more entries.
async fn collect_batch(
    db: &Database,
    name: &Name,
    start: Option<&Key>,
    batch_sz: usize,
) -> Result<Option<Vec<(Key, Value)>>> {
    let entries: Vec<(Key, Value)> = db
        .collect(name, start)
        .await?
        .take(batch_sz)
        .try_collect()
        .await?;

    Ok((!entries.is_empty()).then_some(entries))
}

/// Helper to insert a batch of entries into a global via transaction.
async fn insert_batch(
    db: &Database,
    name: &Name,
    entries: Vec<(Key, Value)>,
) -> Result<()> {
    let name = name.clone();
    db.transaction(move |txn| async move {
        stream::iter(entries)
            .map(Ok::<_, rumps_types::Error>)
            .try_fold((), |(), (k, v)| {
                let txn = &txn;
                let nm = &name;
                async move { txn.set(nm, &k, v).await.map(|_| ()) }
            })
            .await
    })
    .await
}

/// Normalizes a path by resolving `.` and `..` components lexically,
/// without touching the filesystem.
fn normalize_path(p: &Path) -> PathBuf {
    p.components().fold(PathBuf::new(), |mut acc, c| {
        match c {
            Component::ParentDir => {
                acc.pop();
            }
            Component::CurDir => {}
            other => acc.push(other),
        }
        acc
    })
}

#[cfg(test)]
mod tests {
    use rumps_types::{global, local};

    use super::*;

    #[tokio::test]
    async fn in_memory_creates_empty_database() {
        let db = Database::in_memory().await.unwrap();
        assert_eq!(db.root_count(), 0);
    }

    mod reclaimer {
        use std::iter;
        use std::time::Duration;

        use futures::future;
        use rumps_types::{key, value};
        use tokio::{task, time};

        use super::*;
        use crate::btree::tests::tests::reachable;

        /// A reclaimer frees the garbage a version received when it is
        /// superseded only once the last pin of that version drops, and
        /// then frees every node the successor does not reach and counts
        /// each one off, leaving nothing pending.
        #[tokio::test]
        async fn frees_garbage_once_its_version_is_released() {
            let bt = Arc::new(BTreeBuilder::default().build().unwrap());
            let init = (0..100)
                .map(|i| (key![1, i], Op::Set(value!(i))))
                .chain(iter::once((key![2], Op::Set(value!(2)))));
            let mut ctx = ApplyCtx::default();
            let r0 = bt.apply(None, init, &mut ctx).await.unwrap().unwrap();
            ctx.finish(&bt).await.unwrap();

            let mut ctx = ApplyCtx::default();
            let r1 = bt
                .apply(Some(r0), [(key![1], Op::Kill)], &mut ctx)
                .await
                .unwrap()
                .unwrap();
            let g = ctx.finish(&bt).await.unwrap();
            let new = reachable(&bt, r1).await;
            let gone: Vec<NodeId> =
                reachable(&bt, r0).await.difference(&new).copied().collect();
            assert!(!gone.is_empty());

            let ts = TransactionTimestamp::from(0);
            let chain =
                Arc::new(Chain::new(Database::reclaimer(&bt).await, ts));
            let version = |ts: u64, r: NodeId| {
                Arc::new(Version::new(
                    TransactionTimestamp::from(ts),
                    None,
                    OrdMap::unit(global!("A"), r),
                    Arc::clone(&chain),
                ))
            };
            let v0 = version(0, r0);
            let v1 = version(1, r1);
            v0.supersede(Arc::clone(&v1), g).unwrap();

            // A reader still pins `v0`, so its garbage stays
            let pin = Arc::clone(&v0);
            drop(v0);
            stream::iter(0..10).for_each(|_| task::yield_now()).await;
            gone.iter().for_each(|&id| {
                assert!(bt.resolve_node(id).is_some(), "{id:?}");
            });
            assert_eq!(chain.pending(), 0, "released while `v0` was pinned");
            #[cfg(feature = "debug")]
            assert_eq!(bt.stats().await.node_count, new.len() + gone.len());

            drop(pin);
            time::timeout(
                Duration::from_secs(5),
                stream::repeat(())
                    .take_while(|_| {
                        future::ready(
                            chain.pending() != 0
                                || gone
                                    .iter()
                                    .any(|&id| bt.resolve_node(id).is_some()),
                        )
                    })
                    .for_each(|_| task::yield_now()),
            )
            .await
            .unwrap();
            new.iter().for_each(|&id| {
                assert!(bt.resolve_node(id).is_some(), "{id:?}");
            });
            assert_eq!(bt.node_count(), new.len());
            #[cfg(feature = "debug")]
            assert_eq!(bt.stats().await.node_count, new.len());
        }

        /// A `collect` stream held open while `1000` commits publish shows
        /// in `DatabaseStats` as an oldest pin `1000` commits behind that
        /// keeps every version since alive along with the nodes they
        /// retired, all of which go once the stream is dropped.
        #[tokio::test]
        async fn a_held_stream_is_visible() {
            const N: i64 = 1000;
            let k = N.unsigned_abs();
            let db = Database::in_memory().await.unwrap();
            let name = global!("A");
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![0], value!(0)).await
            })
            .await
            .unwrap();

            let idle = db.debug().await.versions;
            assert_eq!(idle.live, 1);
            assert_eq!(idle.lag, 0);

            let mut s = db.collect(&name, Scan::forward(..)).await.unwrap();
            assert_eq!(s.next().await.unwrap().unwrap(), (key![0], value!(0)));

            stream::iter(1..=N)
                .for_each(|i| {
                    let n = name.clone();
                    let db = &db;
                    async move {
                        db.transaction(|txn| async move {
                            txn.set(&n, &key![i], value!(i)).await
                        })
                        .await
                        .unwrap()
                    }
                })
                .await;

            let held = db.debug().await.versions;
            assert_eq!(held.live, k + 1);
            assert_eq!(held.oldest_ts, idle.oldest_ts);
            assert_eq!(held.lag, k);
            assert_ne!(held.unreclaimed_nodes, 0);

            drop(s);
            time::timeout(
                Duration::from_secs(5),
                stream::repeat(())
                    .then(|_| db.debug())
                    .take_while(|st| {
                        future::ready(
                            st.versions.unreclaimed_nodes != 0
                                || st.versions.unreclaimed_subtrees != 0,
                        )
                    })
                    .for_each(|_| task::yield_now()),
            )
            .await
            .unwrap();
            let freed = db.debug().await.versions;
            assert_eq!(freed.live, 1);
            assert_eq!(freed.lag, 0);
            assert_eq!(freed.oldest_ts, idle.oldest_ts + k);
        }
    }

    /// Reads through pinned versions: what transactions and streams see
    /// while later commits are published, and how long the nodes they can
    /// reach stay allocated.
    mod versions {
        use std::collections::HashSet;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::Duration;

        use futures::future;
        use rumps_types::{key, value};
        use tokio::sync::Barrier;
        use tokio::{task, time};

        use super::*;
        use crate::btree::tests::tests::reachable;

        /// Commits `ops` on `name` in one transaction.
        async fn commit(
            db: &Database,
            name: &Name,
            ops: impl IntoIterator<Item = (Key, Op)>,
        ) {
            let txn = db.txn().await.unwrap();
            stream::iter(ops)
                .for_each(|(k, op)| {
                    let txn = &txn;
                    async move {
                        match op {
                            Op::Set(v) => txn.set(name, &k, v).await,
                            Op::Kill => txn.kill(name, &k).await,
                        }
                        .unwrap()
                    }
                })
                .await;
            txn.commit().await.unwrap();
        }

        /// The sets of `key![i] = value!(i)` for each `i` of `is`.
        fn sets(
            is: impl IntoIterator<Item = i64>,
        ) -> impl Iterator<Item = (Key, Op)> {
            is.into_iter().map(|i| (key![i], Op::Set(value!(i))))
        }

        /// The entries of `name` in the current version over `scan`.
        async fn entries(
            db: &Database,
            name: &Name,
            scan: Scan,
        ) -> Vec<(Key, Value)> {
            db.collect(name, scan)
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap()
        }

        /// The nodes of the tree of `name` in the current version, walked
        /// under a pin, so that a commit cannot free one mid walk.
        async fn nodes(db: &Database, name: &Name) -> HashSet<NodeId> {
            let pin = db.pin();
            let root = pin.root(name).unwrap();
            reachable(&db.btree, root).await
        }

        /// Gives the reclaimer the chance to free what it was sent.
        async fn idle() {
            stream::iter(0..10).for_each(|_| task::yield_now()).await
        }

        /// Yields until `f` holds, failing after `5` seconds with `what`,
        /// which names the condition that never came true.
        async fn until<F: Future<Output = bool>>(
            what: &str,
            f: impl FnMut() -> F,
        ) {
            time::timeout(
                Duration::from_secs(5),
                stream::repeat_with(f)
                    .then(|f| f)
                    .take_while(|done| future::ready(!done))
                    .for_each(|_| task::yield_now()),
            )
            .await
            .expect(what)
        }

        /// A transaction reads the version it pinned at start, however
        /// many times it reads and whatever commits are published in
        /// between, across names; its own writes still show over that
        /// version, and one started afterwards sees the commits.
        #[tokio::test]
        async fn later_commits_are_invisible_and_reads_repeat() {
            let db = Database::in_memory().await.unwrap();
            let a = global!("A");
            let b = global!("B");
            commit(&db, &a, sets(0..10)).await;
            let old = entries(&db, &a, Scan::forward(..)).await;

            let t = db.txn().await.unwrap();
            assert_eq!(t.get(&a, &key![1]).await.unwrap(), Some(value!(1)));

            commit(
                &db,
                &a,
                [
                    (key![1], Op::Set(value!("new"))),
                    (key![2], Op::Kill),
                    (key![20], Op::Set(value!(20))),
                ],
            )
            .await;
            commit(&db, &b, sets([1])).await;
            assert_eq!(
                db.get(&a, &key![1]).await.unwrap(),
                Some(value!("new"))
            );

            let reads = |t: &Transaction| {
                let t = t.clone();
                let (a, b) = (a.clone(), b.clone());
                async move {
                    assert_eq!(
                        t.get(&a, &key![1]).await.unwrap(),
                        Some(value!(1))
                    );
                    assert_eq!(
                        t.get(&a, &key![2]).await.unwrap(),
                        Some(value!(2))
                    );
                    assert_eq!(t.get(&b, &key![1]).await.unwrap(), None);
                    assert_eq!(
                        t.data(&a, &key![20]).await.unwrap(),
                        DataStatus::NoData
                    );
                    assert_eq!(
                        t.query(&a, Some(&key![9])).await.unwrap(),
                        None
                    );
                    assert_eq!(
                        t.order(&a, &key![], Some(&Subscript::from(9)))
                            .await
                            .unwrap(),
                        None
                    );
                    t.collect(&a, Scan::forward(..))
                        .await
                        .unwrap()
                        .try_collect::<Vec<_>>()
                        .await
                        .unwrap()
                }
            };
            assert_eq!(reads(&t).await, old);
            assert_eq!(reads(&t).await, old);

            t.set(&a, &key![3], value!("mine")).await.unwrap();
            assert_eq!(
                t.get(&a, &key![3]).await.unwrap(),
                Some(value!("mine"))
            );
            let mine: Vec<(Key, Value)> = old
                .iter()
                .cloned()
                .map(|(k, v)| {
                    if k == key![3] {
                        (k, value!("mine"))
                    } else {
                        (k, v)
                    }
                })
                .collect();
            assert_eq!(reads(&t).await, mine);
            t.rollback().await.unwrap();

            let t = db.txn().await.unwrap();
            assert_eq!(t.get(&a, &key![1]).await.unwrap(), Some(value!("new")));
            assert_eq!(t.get(&a, &key![2]).await.unwrap(), None);
            assert_eq!(t.get(&b, &key![1]).await.unwrap(), Some(value!(1)));
            t.rollback().await.unwrap();
        }

        /// Readers running alongside a stream of commits never see part of
        /// one: a transaction sees all of a commit's writes across names or
        /// none, and so does a single `collect` or `data` outside one.
        ///
        /// Each commit sets `^A{1}`, `^A{2}` and `^B{1}` to its own number,
        /// and either sets both `^C{1}` and `^C{1,"x"}` or kills `^C{1}`.
        /// `seen` counts only the passes that read a committed value, so
        /// the checks cannot all hold over an empty database.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_reader_never_sees_part_of_a_commit() {
            const N: i64 = 500;
            const READERS: usize = 3;
            let db = Database::in_memory().await.unwrap();
            let done = Arc::new(AtomicBool::new(false));
            let start = Arc::new(Barrier::new(READERS + 1));
            let seen = Arc::new(AtomicU64::new(0));

            let readers: Vec<_> = (0..READERS)
                .map(|_| {
                    let db = db.clone();
                    let done = Arc::clone(&done);
                    let start = Arc::clone(&start);
                    let seen = Arc::clone(&seen);
                    tokio::spawn(async move {
                        start.wait().await;
                        stream::repeat(())
                            .take_while(|_| {
                                future::ready(!done.load(Ordering::Acquire))
                            })
                            .for_each(|_| async {
                                let (a, b) = (global!("A"), global!("B"));
                                let t = db.txn().await.unwrap();
                                let a1 = t.get(&a, &key![1]).await.unwrap();
                                let a2 = t.get(&a, &key![2]).await.unwrap();
                                let b1 = t.get(&b, &key![1]).await.unwrap();
                                assert!(
                                    a1 == a2 && a2 == b1,
                                    "{a1:?} {a2:?} {b1:?}"
                                );
                                t.rollback().await.unwrap();

                                let vs: Vec<Value> =
                                    entries(&db, &a, Scan::forward(..))
                                        .await
                                        .into_iter()
                                        .map(|(_, v)| v)
                                        .collect();
                                assert!(
                                    vs.iter().all(|v| Some(v) == vs.first()),
                                    "{vs:?}"
                                );

                                let c = db
                                    .data(&global!("C"), &key![1])
                                    .await
                                    .unwrap();
                                assert!(
                                    matches!(
                                        c,
                                        DataStatus::NoData | DataStatus::Both
                                    ),
                                    "{c:?}"
                                );
                                seen.fetch_add(
                                    u64::from(a1.is_some()),
                                    Ordering::Relaxed,
                                );
                            })
                            .await
                    })
                })
                .collect();

            start.wait().await;
            stream::iter(1..=N)
                .for_each(|i| {
                    let db = &db;
                    async move {
                        let txn = db.txn().await.unwrap();
                        let (a, b, c) =
                            (global!("A"), global!("B"), global!("C"));
                        txn.set(&a, &key![1], value!(i)).await.unwrap();
                        txn.set(&a, &key![2], value!(i)).await.unwrap();
                        txn.set(&b, &key![1], value!(i)).await.unwrap();
                        if i % 2 == 1 {
                            txn.set(&c, &key![1], value!(i)).await.unwrap();
                            txn.set(&c, &key![1, "x"], value!(i))
                                .await
                                .unwrap();
                        } else {
                            txn.kill(&c, &key![1]).await.unwrap();
                        }
                        txn.commit().await.unwrap();
                    }
                })
                .await;
            done.store(true, Ordering::Release);

            stream::iter(readers)
                .for_each(|r| async move { r.await.unwrap() })
                .await;
            assert_ne!(
                seen.load(Ordering::Relaxed),
                0,
                "no pass read a committed value"
            );
        }

        /// A `collect` stream that has yielded half of its entries yields
        /// exactly the rest of its pinned version, in either direction,
        /// while commits rewrite every node ahead of it, split them with
        /// inserts and merge them with kills, and none of the nodes the
        /// commits retire is freed while it is open.
        #[tokio::test]
        async fn an_open_stream_yields_exactly_its_pinned_version() {
            const N: i64 = 400;
            let half = usize::try_from(N / 2).unwrap();

            stream::iter([Scan::forward(..), Scan::reverse(..)])
                .for_each(|scan| async move {
                    let db = Database::builder()
                        .min_degree(2)
                        .in_memory()
                        .await
                        .unwrap();
                    let a = global!("A");
                    commit(&db, &a, sets(0..N)).await;
                    let want = entries(&db, &a, scan.clone()).await;
                    let old = nodes(&db, &a).await;

                    let mut s = db.collect(&a, scan).await.unwrap();
                    let mut got: Vec<(Key, Value)> =
                        s.by_ref().take(half).try_collect().await.unwrap();

                    // Every value replaced, so every leaf is copied
                    commit(
                        &db,
                        &a,
                        (0..N).map(|i| (key![i], Op::Set(value!(-i)))),
                    )
                    .await;
                    // An insert after every key, in many commits, splits
                    stream::iter(0..N / 20)
                        .for_each(|c| {
                            let (db, a) = (&db, &a);
                            commit(
                                db,
                                a,
                                (c * 20..(c + 1) * 20).map(|i| {
                                    (key![i, "x"], Op::Set(value!(i)))
                                }),
                            )
                        })
                        .await;
                    // Kills of every other key, then of a contiguous run,
                    // merge
                    commit(
                        &db,
                        &a,
                        (0..N).step_by(2).map(|i| (key![i], Op::Kill)),
                    )
                    .await;
                    commit(
                        &db,
                        &a,
                        (N / 4..N * 3 / 4).map(|i| (key![i], Op::Kill)),
                    )
                    .await;

                    let new = nodes(&db, &a).await;
                    let gone: Vec<NodeId> =
                        old.difference(&new).copied().collect();
                    assert_eq!(gone.len(), old.len(), "every node replaced");
                    idle().await;
                    gone.iter().for_each(|&id| {
                        assert!(db.btree.resolve_node(id).is_some(), "{id:?}");
                    });

                    got.extend(s.try_collect::<Vec<_>>().await.unwrap());
                    assert_eq!(got, want);
                })
                .await;
        }

        /// A stream held open across `10^4` commits, each rewriting a key
        /// and so copying a whole root to leaf path of the version it
        /// pinned, completes with exactly that version's entries, and no
        /// node it could reach is freed while it is open.
        #[tokio::test]
        async fn a_stream_outlives_many_commits() {
            const N: i64 = 200;
            const COMMITS: i64 = 10_000;
            let half = usize::try_from(N / 2).unwrap();

            let db =
                Database::builder().min_degree(2).in_memory().await.unwrap();
            let a = global!("A");
            commit(&db, &a, sets(0..N)).await;
            let want = entries(&db, &a, Scan::forward(..)).await;
            let old = nodes(&db, &a).await;

            let mut s = db.collect(&a, Scan::forward(..)).await.unwrap();
            let mut got: Vec<(Key, Value)> =
                s.by_ref().take(half).try_collect().await.unwrap();

            stream::iter(0..COMMITS)
                .for_each(|c| {
                    let (db, a) = (&db, &a);
                    commit(db, a, [(key![c % N], Op::Set(value!(c)))])
                })
                .await;
            let held = db.debug().await.versions;
            assert_eq!(held.live, COMMITS.unsigned_abs() + 1);
            assert_ne!(held.unreclaimed_nodes, 0);

            idle().await;
            old.iter().for_each(|&id| {
                assert!(db.btree.resolve_node(id).is_some(), "{id:?}");
            });

            got.extend(s.try_collect::<Vec<_>>().await.unwrap());
            assert_eq!(got, want);
        }

        /// Nodes a commit retires stay allocated while any pin can reach
        /// them, an older one included: a transaction pins `V1`, a stream
        /// pins the later `V2`, and a commit retires nodes of `V2`. Dropping
        /// the stream frees none of them, since the transaction's `V1`
        /// keeps `V2` alive; ending the transaction frees them all.
        #[tokio::test]
        async fn retired_nodes_survive_until_the_last_pin_drops() {
            let db =
                Database::builder().min_degree(2).in_memory().await.unwrap();
            let a = global!("A");
            commit(&db, &a, sets(0..100)).await;
            let r1 = db.txn().await.unwrap();

            commit(&db, &a, sets(100..200)).await;
            let v2 = nodes(&db, &a).await;
            let mut r2 = db.collect(&a, Scan::forward(..)).await.unwrap();
            assert_eq!(r2.next().await.unwrap().unwrap(), (key![0], value!(0)));

            commit(&db, &a, (100..200).map(|i| (key![i], Op::Kill))).await;
            let v3 = nodes(&db, &a).await;
            let gone: Vec<NodeId> = v2.difference(&v3).copied().collect();
            assert!(!gone.is_empty());

            drop(r2);
            idle().await;
            gone.iter().for_each(|&id| {
                assert!(db.btree.resolve_node(id).is_some(), "{id:?}");
            });
            assert_eq!(db.debug().await.versions.live, 3);
            assert_eq!(r1.get(&a, &key![0]).await.unwrap(), Some(value!(0)));
            assert_eq!(r1.get(&a, &key![150]).await.unwrap(), None);

            r1.rollback().await.unwrap();
            assert_eq!(db.debug().await.versions.live, 1);
            until("the garbage of `V2` freed once `V1` was released", || {
                future::ready(
                    gone.iter().all(|&id| db.btree.resolve_node(id).is_none()),
                )
            })
            .await;
            v3.iter().for_each(|&id| {
                assert!(db.btree.resolve_node(id).is_some(), "{id:?}");
            });
        }

        /// A stream that has returned `None` holds no pin while it is still
        /// alive, and neither does one over a name with no tree, which has
        /// no node to keep alive: a later commit's garbage is freed at once.
        #[tokio::test]
        async fn an_exhausted_stream_holds_no_pin() {
            let db =
                Database::builder().min_degree(2).in_memory().await.unwrap();
            let a = global!("A");
            commit(&db, &a, sets(0..100)).await;
            let want = entries(&db, &a, Scan::forward(..)).await;
            let old = nodes(&db, &a).await;

            let mut s = db.collect(&a, Scan::forward(..)).await.unwrap();
            let got: Vec<(Key, Value)> =
                s.by_ref().try_collect().await.unwrap();
            assert_eq!(got, want);
            let empty =
                db.collect(&global!("Z"), Scan::forward(..)).await.unwrap();

            commit(&db, &a, (0..50).map(|i| (key![i], Op::Kill))).await;
            let new = nodes(&db, &a).await;
            let gone: Vec<NodeId> = old.difference(&new).copied().collect();
            assert!(!gone.is_empty());

            let st = db.debug().await.versions;
            assert_eq!(st.live, 1);
            assert_eq!(st.lag, 0);
            until("the commit's garbage freed, nothing pinning it", || {
                future::ready(
                    gone.iter().all(|&id| db.btree.resolve_node(id).is_none()),
                )
            })
            .await;
            drop(s);
            drop(empty);
        }

        /// Exhausting one `Transaction::collect` stream and dropping
        /// another part way leave the transaction's pin in place: it still
        /// reads the version it started on, and the nodes a later commit
        /// retired from that version stay allocated until it ends.
        #[tokio::test]
        async fn transaction_streams_leave_the_transaction_pin() {
            let db =
                Database::builder().min_degree(2).in_memory().await.unwrap();
            let a = global!("A");
            commit(&db, &a, sets(0..100)).await;
            let want = entries(&db, &a, Scan::forward(..)).await;
            let old = nodes(&db, &a).await;

            let t = db.txn().await.unwrap();
            let mut done = t.collect(&a, Scan::forward(..)).await.unwrap();
            let got: Vec<(Key, Value)> =
                done.by_ref().try_collect().await.unwrap();
            assert_eq!(got, want);
            let mut part = t.collect(&a, Scan::reverse(..)).await.unwrap();
            assert_eq!(
                part.next().await.unwrap().unwrap(),
                (key![99], value!(99))
            );
            drop(part);

            commit(
                &db,
                &a,
                (0..50)
                    .map(|i| (key![i], Op::Kill))
                    .chain((50..100).map(|i| (key![i], Op::Set(value!(-i))))),
            )
            .await;
            let new = nodes(&db, &a).await;
            let gone: Vec<NodeId> = old.difference(&new).copied().collect();
            assert!(!gone.is_empty());

            let held = |t: &Transaction| {
                let (t, a, db) = (t.clone(), a.clone(), db.clone());
                let (gone, want) = (gone.clone(), want.clone());
                async move {
                    idle().await;
                    gone.iter().for_each(|&id| {
                        assert!(db.btree.resolve_node(id).is_some(), "{id:?}");
                    });
                    assert_eq!(db.debug().await.versions.live, 2);
                    assert_eq!(
                        t.get(&a, &key![0]).await.unwrap(),
                        Some(value!(0))
                    );
                    let got: Vec<(Key, Value)> = t
                        .collect(&a, Scan::forward(..))
                        .await
                        .unwrap()
                        .try_collect()
                        .await
                        .unwrap();
                    assert_eq!(got, want);
                }
            };
            held(&t).await;
            drop(done);
            held(&t).await;

            t.rollback().await.unwrap();
            assert_eq!(db.debug().await.versions.live, 1);
            until("the garbage freed once the transaction ended", || {
                future::ready(
                    gone.iter().all(|&id| db.btree.resolve_node(id).is_none()),
                )
            })
            .await;
        }

        /// `Database::collect` and `Transaction::collect` streams are
        /// `Unpin`: they poll with `StreamExt::next` and chain combinators
        /// without `pin_mut!` or `Box::pin`.
        #[tokio::test]
        async fn collect_streams_compose_without_pinning() {
            let db = Database::in_memory().await.unwrap();
            let a = global!("A");
            commit(&db, &a, sets(0..10)).await;
            let odd: Vec<Value> =
                (0..10).filter(|i| i % 2 == 1).map(|i| value!(i)).collect();
            let is_odd = |v: &Value| {
                future::ready(matches!(v, Value::Integer(i) if i % 2 == 1))
            };

            let mut s = db.collect(&a, Scan::forward(..)).await.unwrap();
            assert_eq!(s.next().await.unwrap().unwrap(), (key![0], value!(0)));
            let got: Vec<Value> = db
                .collect(&a, Scan::forward(..))
                .await
                .unwrap()
                .map(|r| r.map(|(_, v)| v))
                .try_filter(is_odd)
                .try_collect()
                .await
                .unwrap();
            assert_eq!(got, odd);

            let t = db.txn().await.unwrap();
            let mut s = t.collect(&a, Scan::forward(..)).await.unwrap();
            assert_eq!(s.next().await.unwrap().unwrap(), (key![0], value!(0)));
            let got: Vec<Value> = t
                .collect(&a, Scan::forward(..))
                .await
                .unwrap()
                .map(|r| r.map(|(_, v)| v))
                .try_filter(is_odd)
                .try_collect()
                .await
                .unwrap();
            assert_eq!(got, odd);
            drop(s);
            t.rollback().await.unwrap();
        }

        /// Dropping a pin taken `10^5` commits ago releases every version
        /// since, one at a time rather than recursively, which would
        /// overflow the test thread's stack, and their garbage is freed.
        #[tokio::test]
        async fn dropping_a_pin_far_behind_does_not_recurse() {
            const N: i64 = 100_000;
            let k = N.unsigned_abs();
            let db = Database::in_memory().await.unwrap();
            let a = global!("A");

            let pin = db.pin();
            stream::iter(0..N)
                .for_each(|i| {
                    let (db, a) = (&db, &a);
                    commit(db, a, [(key![1], Op::Set(value!(i)))])
                })
                .await;
            let held = db.debug().await.versions;
            assert_eq!(held.live, k + 1);
            assert_eq!(held.lag, k);

            drop(pin);
            let st = db.debug().await.versions;
            assert_eq!(st.live, 1);
            assert_eq!(st.lag, 0);
            until("every version's garbage freed", || async {
                let st = db.debug().await.versions;
                st.unreclaimed_nodes == 0 && st.unreclaimed_subtrees == 0
            })
            .await;
        }
    }

    #[tokio::test]
    async fn get_root_returns_none_for_unknown() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");
        assert!(db.get_root(&name).is_none());
    }

    #[tokio::test]
    async fn ensure_root_creates_once() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");

        let root1 = db
            .ensure_root(&mut *db.publication.lock().await, &name)
            .await
            .unwrap();
        let root2 = db
            .ensure_root(&mut *db.publication.lock().await, &name)
            .await
            .unwrap();

        // Same root returned
        assert_eq!(root1, root2);
        assert_eq!(db.root_count(), 1);
    }

    #[tokio::test]
    async fn ensure_root_returns_the_published_root_on_second_call() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");

        let root1 = db
            .ensure_root(&mut *db.publication.lock().await, &name)
            .await
            .unwrap();
        assert!(db.get_root(&name).is_some());

        let root2 = db
            .ensure_root(&mut *db.publication.lock().await, &name)
            .await
            .unwrap();
        assert_eq!(root1, root2);
    }

    #[tokio::test]
    async fn remove_root_drops_the_mapping() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");

        db.ensure_root(&mut *db.publication.lock().await, &name)
            .await
            .unwrap();
        assert_eq!(db.root_count(), 1);

        db.remove_root(&mut *db.publication.lock().await, &name)
            .await
            .unwrap();
        assert_eq!(db.root_count(), 0);
        assert!(db.get_root(&name).is_none());
    }

    #[tokio::test]
    async fn global_and_local_have_separate_roots() {
        let db = Database::in_memory().await.unwrap();
        let global = global!("X");
        let local = local!("X");

        let global_root = db
            .ensure_root(&mut *db.publication.lock().await, &global)
            .await
            .unwrap();
        let local_root = db
            .ensure_root(&mut *db.publication.lock().await, &local)
            .await
            .unwrap();

        // Different roots for same name in different namespaces
        assert_ne!(global_root, local_root);
        assert_eq!(db.root_count(), 2);
    }

    #[tokio::test]
    async fn update_root_changes_mapping() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");

        let root1 = db
            .ensure_root(&mut *db.publication.lock().await, &name)
            .await
            .unwrap();
        let new_root = NodeId::from(999u64);

        db.update_root(&mut *db.publication.lock().await, &name, new_root)
            .await
            .unwrap();

        let fetched = db.get_root(&name);
        assert_eq!(fetched, Some(new_root));
        assert_ne!(fetched, Some(root1));
    }

    /// `Database::increment` holds one lock across its read, modify and
    /// write, so concurrent increments of one local never lose an update.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_increments_do_not_lose_updates() {
        const N: i64 = 100;

        let db = Database::in_memory().await.unwrap();
        let name = local!("CTR");
        let key = rumps_types::key![1];

        let incs: Vec<_> = (0..N)
            .map(|_| {
                let db = db.clone();
                let name = name.clone();
                let key = key.clone();
                tokio::spawn(async move {
                    db.increment(&name, &key, Increment::from(1i64)).await
                })
            })
            .collect();

        let vals: Vec<Value> = stream::iter(incs)
            .then(|h| async move { h.await.unwrap() })
            .try_collect()
            .await
            .unwrap();

        assert_eq!(vals.len(), usize::try_from(N).unwrap());
        assert_eq!(db.get(&name, &key).await.unwrap(), Some(Value::Integer(N)));
    }

    /// Writes to a local outside a transaction and commits that write the
    /// same local all hold the publication from reading its root to
    /// publishing the new one, so each builds on the last and none is lost.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_writes_to_one_local_lose_no_update() {
        const N: i64 = 100;

        let db = Database::in_memory().await.unwrap();
        let name = local!("L");

        let writes: Vec<_> = (0..N)
            .map(|i| {
                let db = db.clone();
                let name = name.clone();
                tokio::spawn(async move {
                    let k = rumps_types::key![i];
                    if i % 2 == 0 {
                        db.set(&name, &k, Value::Integer(i)).await
                    } else {
                        let txn = db.txn().await?;
                        txn.set(&name, &k, Value::Integer(i)).await?;
                        Ok(txn.commit().await?)
                    }
                })
            })
            .collect();

        stream::iter(writes)
            .then(|h| async move { h.await.unwrap() })
            .try_collect::<Vec<()>>()
            .await
            .unwrap();

        let got: Vec<(Key, Value)> = db
            .collect(&name, Scan::forward(..))
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let want: Vec<(Key, Value)> = (0..N)
            .map(|i| (rumps_types::key![i], Value::Integer(i)))
            .collect();
        assert_eq!(got, want);
    }

    /// The nodes a commit retires are freed once no pin can reach them:
    /// the version the commit superseded holds them until it is dropped.
    #[tokio::test]
    async fn commit_garbage_is_freed_once_unpinned() {
        use std::time::Duration;

        use futures::future;
        use rumps_types::key;
        use tokio::{task, time};

        use crate::btree::tests::tests::reachable;

        let db = Database::in_memory().await.unwrap();
        let a = global!("A");
        let txn = db.txn().await.unwrap();
        let init: Vec<(Key, Value)> =
            (0..100).map(|i| (key![1, i], Value::Integer(i))).collect();
        txn.set_many(&a, &init).await.unwrap();
        txn.commit().await.unwrap();

        let pin = db.pin();
        let old = reachable(&db.btree, pin.root(&a).unwrap()).await;

        let txn = db.txn().await.unwrap();
        txn.kill(&a, &key![1]).await.unwrap();
        txn.set(&a, &key![2], Value::Integer(2)).await.unwrap();
        txn.commit().await.unwrap();

        let new = reachable(&db.btree, db.pin().root(&a).unwrap()).await;
        let gone: Vec<NodeId> = old.difference(&new).copied().collect();
        assert!(!gone.is_empty());

        // `pin` still reaches every retired node
        stream::iter(0..10).for_each(|_| task::yield_now()).await;
        gone.iter().for_each(|&id| {
            assert!(db.btree.resolve_node(id).is_some(), "{id:?}");
        });

        drop(pin);
        time::timeout(
            Duration::from_secs(5),
            stream::repeat(())
                .take_while(|_| {
                    future::ready(
                        gone.iter()
                            .any(|&id| db.btree.resolve_node(id).is_some()),
                    )
                })
                .for_each(|_| task::yield_now()),
        )
        .await
        .unwrap();
        new.iter().for_each(|&id| {
            assert!(db.btree.resolve_node(id).is_some(), "{id:?}");
        });
    }

    #[tokio::test]
    async fn disk_persistence_create_and_reopen() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Create database and add some data
        let root = {
            let db = Database::create(&db_path).await.unwrap();
            let name = global!("PATIENT");

            let root = db
                .ensure_root(&mut *db.publication.lock().await, &name)
                .await
                .unwrap();
            assert_eq!(db.root_count(), 1);

            // Flush and close
            db.flush().await.unwrap();
            db.close().await.unwrap();

            root
        };

        // Reopen and verify the root was persisted
        {
            let db = Database::open(&db_path).await.unwrap();
            let name = global!("PATIENT");

            // The initial version holds the root read from the registry
            let loaded_root = db.get_root(&name);
            assert_eq!(loaded_root, Some(root));
            assert_eq!(db.root_count(), 1);

            db.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn disk_persistence_multiple_globals() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Create database with multiple globals
        let (root1, root2, root3) = {
            let db = Database::create(&db_path).await.unwrap();

            let r1 = db
                .ensure_root(
                    &mut *db.publication.lock().await,
                    &global!("VAR1"),
                )
                .await
                .unwrap();
            let r2 = db
                .ensure_root(
                    &mut *db.publication.lock().await,
                    &global!("VAR2"),
                )
                .await
                .unwrap();
            let r3 = db
                .ensure_root(
                    &mut *db.publication.lock().await,
                    &global!("VAR3"),
                )
                .await
                .unwrap();

            assert_eq!(db.root_count(), 3);

            db.flush().await.unwrap();
            db.close().await.unwrap();

            (r1, r2, r3)
        };

        // Reopen and verify all roots
        {
            let db = Database::open(&db_path).await.unwrap();

            assert_eq!(db.get_root(&global!("VAR1")), Some(root1));
            assert_eq!(db.get_root(&global!("VAR2")), Some(root2));
            assert_eq!(db.get_root(&global!("VAR3")), Some(root3));

            db.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn database_operations_with_wal() {
        use rumps_types::{Value, key};
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Create database and perform operations using transactions
        {
            let db = Database::create(&db_path).await.unwrap();
            let name = global!("PATIENT");

            // SET operations within a transaction
            let name_clone = name.clone();
            db.transaction(|txn| async move {
                txn.set(&name_clone, &key![1, "NAME"], Value::from("Alice"))
                    .await?;
                txn.set(&name_clone, &key![1, "AGE"], Value::from(30))
                    .await?;
                txn.set(&name_clone, &key![2, "NAME"], Value::from("Bob"))
                    .await?;
                Ok(())
            })
            .await
            .unwrap();

            // Verify GET (reads work without transaction)
            assert_eq!(
                db.get(&name, &key![1, "NAME"]).await.unwrap(),
                Some(Value::from("Alice"))
            );
            assert_eq!(
                db.get(&name, &key![1, "AGE"]).await.unwrap(),
                Some(Value::from(30))
            );

            // Verify DATA
            let status = db.data(&name, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::HasDescendants);

            // KILL operation within a transaction
            let name_clone = name.clone();
            db.transaction(|txn| async move {
                txn.kill(&name_clone, &key![1]).await?;
                Ok(())
            })
            .await
            .unwrap();

            // Verify deletion
            assert_eq!(db.get(&name, &key![1, "NAME"]).await.unwrap(), None);
            assert_eq!(db.get(&name, &key![1, "AGE"]).await.unwrap(), None);

            // Verify patient 2 still exists
            assert_eq!(
                db.get(&name, &key![2, "NAME"]).await.unwrap(),
                Some(Value::from("Bob"))
            );

            db.close().await.unwrap();
        }

        // Reopen and verify persistence
        {
            let db = Database::open(&db_path).await.unwrap();
            let name = global!("PATIENT");

            // Patient 1 should be deleted
            assert_eq!(db.get(&name, &key![1, "NAME"]).await.unwrap(), None);

            // Patient 2 should still exist
            assert_eq!(
                db.get(&name, &key![2, "NAME"]).await.unwrap(),
                Some(Value::from("Bob"))
            );

            db.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn global_set_without_transaction_fails() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");

        // Direct set on global should fail
        let result = db
            .set(&name, &rumps_types::key![1], rumps_types::Value::from(42))
            .await;
        assert!(matches!(
            result,
            Err(rumps_types::Error::Storage(
                StorageError::GlobalRequiresTransaction
            ))
        ));
    }

    #[tokio::test]
    async fn local_set_without_transaction_works() {
        let db = Database::in_memory().await.unwrap();
        let name = local!("TEMP");

        // Direct set on local should work
        db.set(&name, &rumps_types::key![1], rumps_types::Value::from(42))
            .await
            .unwrap();

        // Verify the value was set
        let val = db.get(&name, &rumps_types::key![1]).await.unwrap();
        assert_eq!(val, Some(rumps_types::Value::from(42)));
    }

    #[tokio::test]
    async fn transaction_commit_applies_changes() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");

        // Set within transaction
        let name_clone = name.clone();
        db.transaction(|txn| async move {
            txn.set(
                &name_clone,
                &rumps_types::key![1],
                rumps_types::Value::from(100),
            )
            .await?;
            Ok(())
        })
        .await
        .unwrap();

        // Value should be visible after commit
        let val = db.get(&name, &rumps_types::key![1]).await.unwrap();
        assert_eq!(val, Some(rumps_types::Value::from(100)));
    }

    #[tokio::test]
    async fn transaction_rollback_discards_changes() {
        let db = Database::in_memory().await.unwrap();
        let name = global!("TEST");

        // First, set an initial value
        let name_clone = name.clone();
        db.transaction(|txn| async move {
            txn.set(
                &name_clone,
                &rumps_types::key![1],
                rumps_types::Value::from(100),
            )
            .await?;
            Ok(())
        })
        .await
        .unwrap();

        // Transaction that fails should rollback
        let name_clone = name.clone();
        let result: Result<()> = db
            .transaction(|txn| async move {
                txn.set(
                    &name_clone,
                    &rumps_types::key![1],
                    rumps_types::Value::from(200),
                )
                .await?;
                // Simulate error
                Err(rumps_types::Error::Storage(
                    StorageError::InvalidOperation(
                        "intentional failure".into(),
                    ),
                ))
            })
            .await;

        assert!(result.is_err());

        // Value should still be 100 (rollback preserved original)
        let val = db.get(&name, &rumps_types::key![1]).await.unwrap();
        assert_eq!(val, Some(rumps_types::Value::from(100)));
    }

    #[tokio::test]
    async fn transaction_manager_allocates_unique_ids() {
        let db = Database::in_memory().await.unwrap();

        // Create multiple transactions and verify they get unique IDs
        let id1 = db.txn_manager.allocate_txn_id();
        let id2 = db.txn_manager.allocate_txn_id();
        let id3 = db.txn_manager.allocate_txn_id();

        assert_ne!(id1, id2);
        assert_ne!(id2, id3);
        assert_ne!(id1, id3);

        // IDs should be increasing
        assert!(*id1 < *id2);
        assert!(*id2 < *id3);
    }

    #[tokio::test]
    async fn write_write_conflict_detection() {
        let db = Database::in_memory().await.unwrap();
        let name = rumps_types::global!("TEST");
        let key = rumps_types::key![1];

        // Start transaction A (will commit second)
        let txn_a = db.build_transaction().start().await.unwrap();

        // Start transaction B (will commit first)
        let txn_b = db.build_transaction().start().await.unwrap();

        // Both write to the same key
        txn_a
            .set(&name, &key, rumps_types::Value::from("A"))
            .await
            .unwrap();
        txn_b
            .set(&name, &key, rumps_types::Value::from("B"))
            .await
            .unwrap();

        // B commits first - should succeed
        txn_b.commit().await.unwrap();

        // A commits second - should fail with WriteConflict
        let result = txn_a.commit().await;
        assert!(
            matches!(result, Err(StorageError::WriteConflict { .. })),
            "Expected WriteConflict, got {:?}",
            result
        );

        // Verify B's value persisted
        let val = db.get(&name, &key).await.unwrap();
        assert_eq!(val, Some(rumps_types::Value::from("B")));
    }

    #[tokio::test]
    async fn non_overlapping_writes_no_conflict() {
        let db = Database::in_memory().await.unwrap();
        let name = rumps_types::global!("TEST");

        // Start both transactions
        let txn_a = db.build_transaction().start().await.unwrap();
        let txn_b = db.build_transaction().start().await.unwrap();

        // Write to different keys
        txn_a
            .set(&name, &rumps_types::key![1], rumps_types::Value::from("A"))
            .await
            .unwrap();
        txn_b
            .set(&name, &rumps_types::key![2], rumps_types::Value::from("B"))
            .await
            .unwrap();

        // Both should commit successfully (no conflict)
        txn_b.commit().await.unwrap();
        txn_a.commit().await.unwrap();

        // Verify both values persisted
        let val1 = db.get(&name, &rumps_types::key![1]).await.unwrap();
        let val2 = db.get(&name, &rumps_types::key![2]).await.unwrap();
        assert_eq!(val1, Some(rumps_types::Value::from("A")));
        assert_eq!(val2, Some(rumps_types::Value::from("B")));
    }

    mod fluent_builder {
        use super::*;

        #[tokio::test]
        async fn basic_transaction_works() {
            let db = Database::in_memory().await.unwrap();
            let name = rumps_types::global!("TEST");
            let key = rumps_types::key![1];

            let (n, k) = (name.clone(), key.clone());
            db.build_transaction()
                .begin(|txn| async move {
                    txn.set(&n, &k, rumps_types::Value::from("hello")).await?;
                    Ok(())
                })
                .await
                .unwrap();

            let val = db.get(&name, &key).await.unwrap();
            assert_eq!(val, Some(rumps_types::Value::from("hello")));
        }

        #[tokio::test]
        async fn transaction_with_timeout() {
            let db = Database::in_memory().await.unwrap();
            let name = rumps_types::global!("TEST");
            let key = rumps_types::key![1];

            let (n, k) = (name.clone(), key.clone());
            db.build_transaction()
                .timeout(5000)
                .begin(|txn| async move {
                    txn.set(&n, &k, rumps_types::Value::from("timed")).await?;
                    Ok(())
                })
                .await
                .unwrap();

            let val = db.get(&name, &key).await.unwrap();
            assert_eq!(val, Some(rumps_types::Value::from("timed")));
        }

        #[tokio::test]
        async fn transaction_with_retries() {
            let db = Database::in_memory().await.unwrap();
            let name = rumps_types::global!("TEST");
            let key = rumps_types::key![1];

            let n = name.clone();
            let k = key.clone();
            db.build_transaction()
                .retries(3)
                .begin(move |txn| {
                    let n = n.clone();
                    let k = k.clone();
                    async move {
                        txn.set(&n, &k, rumps_types::Value::from("retried"))
                            .await?;
                        Ok(())
                    }
                })
                .await
                .unwrap();

            let val = db.get(&name, &key).await.unwrap();
            assert_eq!(val, Some(rumps_types::Value::from("retried")));
        }

        #[tokio::test]
        async fn chained_config_works() {
            use crate::ConflictStrategy;

            let db = Database::in_memory().await.unwrap();
            let name = rumps_types::global!("TEST");
            let key = rumps_types::key![1];

            let n = name.clone();
            let k = key.clone();
            db.build_transaction()
                .timeout(10000)
                .retries(5)
                .conflict(ConflictStrategy::Overwrite)
                .begin(move |txn| {
                    let n = n.clone();
                    let k = k.clone();
                    async move {
                        txn.set(&n, &k, rumps_types::Value::from("chained"))
                            .await?;
                        Ok(())
                    }
                })
                .await
                .unwrap();

            let val = db.get(&name, &key).await.unwrap();
            assert_eq!(val, Some(rumps_types::Value::from("chained")));
        }

        #[tokio::test]
        async fn transaction_rollback_on_error() {
            let db = Database::in_memory().await.unwrap();
            let name = rumps_types::global!("TEST");
            let key = rumps_types::key![1];

            // First set a value
            let (n, k) = (name.clone(), key.clone());
            db.build_transaction()
                .begin(|txn| async move {
                    txn.set(&n, &k, rumps_types::Value::from("original"))
                        .await?;
                    Ok(())
                })
                .await
                .unwrap();

            // Try to update but fail
            let (n, k) = (name.clone(), key.clone());
            let result: Result<()> = db
                .build_transaction()
                .begin(|txn| async move {
                    txn.set(&n, &k, rumps_types::Value::from("updated"))
                        .await?;
                    Err(rumps_types::Error::Storage(
                        StorageError::InvalidOperation("intentional".into()),
                    ))
                })
                .await;

            assert!(result.is_err());

            // Value should still be original
            let val = db.get(&name, &key).await.unwrap();
            assert_eq!(val, Some(rumps_types::Value::from("original")));
        }

        #[tokio::test]
        async fn transaction_returns_value() {
            let db = Database::in_memory().await.unwrap();
            let name = rumps_types::global!("TEST");
            let key = rumps_types::key![1];

            let (n, k) = (name.clone(), key.clone());
            db.build_transaction()
                .begin(|txn| async move {
                    txn.set(&n, &k, rumps_types::Value::from(42i64)).await?;
                    Ok(())
                })
                .await
                .unwrap();

            let (n, k) = (name.clone(), key.clone());
            let result: i64 = db
                .build_transaction()
                .begin(|txn| async move {
                    let val = txn.get(&n, &k).await?;
                    match val {
                        Some(rumps_types::Value::Integer(n)) => Ok(n),
                        _ => Ok(0),
                    }
                })
                .await
                .unwrap();

            assert_eq!(result, 42);
        }
    }

    mod config_persistence {
        use std::time::Duration;

        use tempfile::TempDir;

        use super::*;

        #[tokio::test]
        async fn full_roundtrip_custom_config() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("test.db");

            // Create with custom config
            {
                let db = Database::builder()
                    .cache_size(2048)
                    .max_pages(5000)
                    .sync_mode(SyncMode::Immediate)
                    .wal_max_file_size(32 * 1024 * 1024)
                    .min_degree(5)
                    .max_memory_bytes(1024 * 1024)
                    .create(&path)
                    .await
                    .unwrap();
                db.close().await.unwrap();
            }

            // Reopen with simple `Database::open()` - config restored
            {
                let db = Database::open(&path).await.unwrap();

                // Verify it opens and works
                let stats = db.debug().await;
                assert!(stats.storage.is_some());

                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn periodic_sync_mode_roundtrip() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("test.db");

            // Create with SyncMode::Periodic
            {
                let db = Database::builder()
                    .sync_mode(SyncMode::Periodic(Duration::from_millis(500)))
                    .create(&path)
                    .await
                    .unwrap();
                db.close().await.unwrap();
            }

            // Reopen and verify it opens successfully
            {
                let db = Database::open(&path).await.unwrap();
                let stats = db.debug().await;
                assert!(stats.storage.is_some());
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn relaxed_sync_mode_with_transaction() {
            use rumps_types::{Value, global, key};

            let temp = TempDir::new().unwrap();
            let path = temp.path().join("test.db");

            // Create with SyncMode::Relaxed and perform a transaction
            {
                let db = Database::builder()
                    .sync_mode(SyncMode::Relaxed)
                    .create(&path)
                    .await
                    .unwrap();

                let name = global!("TEST");
                let k = key![1, "foo"];

                db.build_transaction()
                    .begin(|txn| {
                        let name = name.clone();
                        let k = k.clone();
                        async move {
                            txn.set(&name, &k, "bar".into()).await?;
                            Ok(())
                        }
                    })
                    .await
                    .unwrap();

                // Verify readable within same session
                let val = db.get(&name, &k).await.unwrap();
                assert_eq!(val, Some(Value::from("bar")));

                db.close().await.unwrap();
            }

            // Reopen and verify data persisted
            {
                let db = Database::open(&path).await.unwrap();
                let name = global!("TEST");
                let k = key![1, "foo"];

                let val = db.get(&name, &k).await.unwrap();
                assert_eq!(val, Some(Value::from("bar")));

                db.close().await.unwrap();
            }
        }
    }

    /// Phase 4 tests: Concurrent Transaction Commits
    mod concurrent_commits {
        use std::sync::Arc;

        use super::*;

        /// N transactions writing to disjoint keys should all succeed.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_commits_no_conflict() {
            let db = Arc::new(Database::in_memory().await.unwrap());
            let n = 10i64;
            let name = rumps_types::global!("TEST");

            // Process N transactions writing to disjoint keys
            let mut results = Vec::with_capacity(n as usize);
            (0..n).for_each(|i| {
                let db = Arc::clone(&db);
                let name = name.clone();
                let r = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        db.build_transaction()
                            .begin(|txn| {
                                let name = name.clone();
                                async move {
                                    txn.set(
                                        &name,
                                        &rumps_types::key![i],
                                        rumps_types::Value::from(i),
                                    )
                                    .await?;
                                    Ok(())
                                }
                            })
                            .await
                    })
                });
                results.push(r);
            });

            // All should succeed
            results.iter().for_each(|r| {
                assert!(r.is_ok(), "All disjoint transactions should commit");
            });

            // Verify all values persisted
            (0..n).for_each(|i| {
                let db = Arc::clone(&db);
                let name = name.clone();
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let val =
                            db.get(&name, &rumps_types::key![i]).await.unwrap();
                        assert_eq!(val, Some(rumps_types::Value::from(i)));
                    });
                });
            });
        }

        /// N transactions writing to same key; first-committer wins.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_commits_with_conflict() {
            let db = Arc::new(Database::in_memory().await.unwrap());
            let n = 5i64;
            let name = rumps_types::global!("TEST");
            let key = rumps_types::key![1];

            // Start N transactions, all targeting the same key
            let mut txns = Vec::with_capacity(n as usize);
            (0..n).for_each(|i| {
                let db = Arc::clone(&db);
                let txn = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(db.build_transaction().start())
                        .unwrap()
                });
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        txn.set(&name, &key, rumps_types::Value::from(i))
                            .await
                            .unwrap();
                    });
                });
                txns.push((i, txn));
            });

            // Commit them sequentially; first succeeds, rest should fail
            let mut results = Vec::with_capacity(n as usize);
            txns.into_iter().for_each(|(i, txn)| {
                let r = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(txn.commit())
                });
                results.push((i, r));
            });

            // Count successes and failures
            let (successes, failures): (Vec<_>, Vec<_>) =
                results.into_iter().partition(|(_, r)| r.is_ok());

            // Exactly one should succeed (first-committer-wins)
            assert_eq!(
                successes.len(),
                1,
                "Exactly one transaction should succeed"
            );
            assert_eq!(
                failures.len(),
                (n - 1) as usize,
                "All other transactions should fail"
            );

            // All failures should be WriteConflict
            failures.iter().for_each(|(_, r)| {
                assert!(
                    matches!(r, Err(StorageError::WriteConflict { .. })),
                    "Expected WriteConflict, got {:?}",
                    r
                );
            });

            // The committed value should be from the first transaction
            let first_idx = successes.first().unwrap().0;
            let val = db.get(&name, &key).await.unwrap();
            assert_eq!(val, Some(rumps_types::Value::from(first_idx)));
        }

        /// Stress test: many threads hammering random keys.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn stress_concurrent_random_keys() {
            let db = Arc::new(Database::in_memory().await.unwrap());
            let n_txns = 50i64;
            let n_keys = 20i64;
            let name = rumps_types::global!("STRESS");

            // Process transactions writing to various keys
            let mut results = Vec::with_capacity(n_txns as usize);
            (0..n_txns).for_each(|i| {
                let key_idx = i % n_keys;
                let db = Arc::clone(&db);
                let name = name.clone();
                let r = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        db.build_transaction()
                            .begin(|txn| {
                                let name = name.clone();
                                async move {
                                    txn.set(
                                        &name,
                                        &rumps_types::key![key_idx],
                                        rumps_types::Value::from(i),
                                    )
                                    .await?;
                                    Ok(())
                                }
                            })
                            .await
                    })
                });
                results.push(r);
            });

            // Some should succeed, some may fail due to conflicts
            let (successes, failures): (Vec<_>, Vec<_>) =
                results.into_iter().partition(|r| r.is_ok());

            // At least one should succeed per unique key
            assert!(
                !successes.is_empty(),
                "At least some transactions should succeed"
            );

            // All failures should be WriteConflict
            failures.iter().for_each(|r| {
                assert!(
                    matches!(
                        r,
                        Err(rumps_types::Error::Storage(
                            StorageError::WriteConflict { .. }
                        ))
                    ),
                    "Expected WriteConflict, got {:?}",
                    r
                );
            });
        }

        /// Test that atomic validation+recording prevents the race condition.
        ///
        /// This test verifies that when two transactions race to commit the same
        /// key, exactly one succeeds (first-committer-wins). The old code had a
        /// race condition where both could pass validation before either recorded.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn atomic_validation_prevents_race() {
            use std::sync::Barrier;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let db = Arc::new(Database::in_memory().await.unwrap());
            let name = rumps_types::global!("RACE");
            let key = rumps_types::key![1];
            let n_trials = 20i64;

            // Run multiple trials to increase chance of catching race conditions
            let mut both_succeeded = 0usize;
            let mut one_succeeded = 0usize;

            (0..n_trials).for_each(|trial| {
                let db = Arc::clone(&db);
                let name = name.clone();
                let key = key.clone();

                // Use a barrier to synchronize the two commits
                let barrier = Arc::new(Barrier::new(2));
                let success_count = Arc::new(AtomicUsize::new(0));

                // Start two transactions writing to the same key
                let txn_a = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(db.build_transaction().start())
                        .unwrap()
                });
                let txn_b = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(db.build_transaction().start())
                        .unwrap()
                });

                // Both write to same key
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        txn_a
                            .set(
                                &name,
                                &key,
                                rumps_types::Value::from(trial * 2),
                            )
                            .await
                            .unwrap();
                        txn_b
                            .set(
                                &name,
                                &key,
                                rumps_types::Value::from(trial * 2 + 1),
                            )
                            .await
                            .unwrap();
                    });
                });

                // Spawn two threads that will try to commit at the same time
                let b1 = Arc::clone(&barrier);
                let sc1 = Arc::clone(&success_count);
                let handle_a = std::thread::spawn(move || {
                    b1.wait(); // Synchronize with other thread
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    let result = rt.block_on(txn_a.commit());
                    if result.is_ok() {
                        sc1.fetch_add(1, Ordering::SeqCst);
                    }
                });

                let b2 = Arc::clone(&barrier);
                let sc2 = Arc::clone(&success_count);
                let handle_b = std::thread::spawn(move || {
                    b2.wait(); // Synchronize with other thread
                    let rt = tokio::runtime::Runtime::new().unwrap();
                    let result = rt.block_on(txn_b.commit());
                    if result.is_ok() {
                        sc2.fetch_add(1, Ordering::SeqCst);
                    }
                });

                handle_a.join().unwrap();
                handle_b.join().unwrap();

                let successes = success_count.load(Ordering::SeqCst);
                if successes == 2 {
                    both_succeeded += 1;
                } else if successes == 1 {
                    one_succeeded += 1;
                }
            });

            // With atomic validation, exactly one should succeed each trial.
            // If the race condition existed, we'd see both_succeeded > 0.
            assert_eq!(
                both_succeeded, 0,
                "Race condition detected! Both transactions succeeded {} times out of {}",
                both_succeeded, n_trials
            );
            assert_eq!(
                one_succeeded, n_trials as usize,
                "Expected exactly one success per trial"
            );
        }

        /// Concurrent commits across multiple globals should parallelize.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_commits_multi_global() {
            let db = Arc::new(Database::in_memory().await.unwrap());
            let n = 10i64;

            // Each transaction writes to its own global
            let mut results = Vec::with_capacity(n as usize);
            (0..n).for_each(|i| {
                let db = Arc::clone(&db);
                let r = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let name = rumps_types::Name::Global(
                            format!("GLOBAL{}", i).into(),
                        );
                        db.build_transaction()
                            .begin(|txn| {
                                let name = name.clone();
                                async move {
                                    txn.set(
                                        &name,
                                        &rumps_types::key![1],
                                        rumps_types::Value::from(i),
                                    )
                                    .await?;
                                    Ok(())
                                }
                            })
                            .await
                    })
                });
                results.push(r);
            });

            // All should succeed (no overlapping keys)
            results.iter().for_each(|r| {
                assert!(
                    r.is_ok(),
                    "All multi-global transactions should commit"
                );
            });

            // Verify values
            (0..n).for_each(|i| {
                let db = Arc::clone(&db);
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let name = rumps_types::Name::Global(
                            format!("GLOBAL{}", i).into(),
                        );
                        let val =
                            db.get(&name, &rumps_types::key![1]).await.unwrap();
                        assert_eq!(val, Some(rumps_types::Value::from(i)));
                    });
                });
            });
        }
    }

    mod open_override {
        use tempfile::TempDir;

        use super::*;
        use crate::SyncMode;

        #[tokio::test]
        async fn override_cache_size() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create with default cache size (1024)
            {
                let db = Database::create(&path).await.unwrap();
                db.close().await.unwrap();
            }

            // Reopen with overridden cache size
            {
                let db = Database::open_override(&path)
                    .cache_size(2048)
                    .open()
                    .await
                    .unwrap();

                let stats = db.debug().await;
                assert_eq!(
                    stats.storage.as_ref().map(|s| s.cache_size),
                    Some(2048)
                );

                db.close().await.unwrap();
            }

            // Normal open should use original stored config
            {
                let db = Database::open(&path).await.unwrap();
                let stats = db.debug().await;
                assert_eq!(
                    stats.storage.as_ref().map(|s| s.cache_size),
                    Some(1024)
                );
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn override_sync_mode() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create with OnCommit sync mode
            {
                let db = Database::builder()
                    .sync_mode(SyncMode::OnCommit)
                    .create(&path)
                    .await
                    .unwrap();
                db.close().await.unwrap();
            }

            // Reopen with Relaxed mode for this session only
            {
                let db = Database::open_override(&path)
                    .sync_mode(SyncMode::Relaxed)
                    .open()
                    .await
                    .unwrap();

                // Write data with relaxed sync
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("TEST"),
                        &rumps_types::key![1],
                        rumps_types::Value::from("value"),
                    )
                    .await
                })
                .await
                .unwrap();

                db.close().await.unwrap();
            }

            // Verify data persisted
            {
                let db = Database::open(&path).await.unwrap();
                let val = db
                    .get(&global!("TEST"), &rumps_types::key![1])
                    .await
                    .unwrap();
                assert_eq!(val, Some(rumps_types::Value::from("value")));
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn override_wal_max_file_size() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create database
            {
                let db = Database::create(&path).await.unwrap();
                db.close().await.unwrap();
            }

            // Reopen with smaller WAL max file size
            let db = Database::open_override(&path)
                .wal_max_file_size(1024 * 1024)
                .open()
                .await
                .unwrap();

            db.close().await.unwrap();
        }

        #[tokio::test]
        async fn override_multiple_options() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create database
            {
                let db = Database::create(&path).await.unwrap();
                db.close().await.unwrap();
            }

            // Reopen with multiple overrides
            {
                let db = Database::open_override(&path)
                    .cache_size(512)
                    .sync_mode(SyncMode::Relaxed)
                    .wal_max_file_size(2 * 1024 * 1024)
                    .open()
                    .await
                    .unwrap();

                let stats = db.debug().await;
                assert_eq!(
                    stats.storage.as_ref().map(|s| s.cache_size),
                    Some(512)
                );

                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn override_preserves_data() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create and populate database
            {
                let db = Database::create(&path).await.unwrap();
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("DATA"),
                        &rumps_types::key!["key"],
                        rumps_types::Value::from(42),
                    )
                    .await
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }

            // Open with override, modify, close
            {
                let db = Database::open_override(&path)
                    .cache_size(256)
                    .open()
                    .await
                    .unwrap();

                // Verify existing data
                let val = db
                    .get(&global!("DATA"), &rumps_types::key!["key"])
                    .await
                    .unwrap();
                assert_eq!(val, Some(rumps_types::Value::from(42)));

                // Add more data
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("DATA"),
                        &rumps_types::key!["key2"],
                        rumps_types::Value::from(99),
                    )
                    .await
                })
                .await
                .unwrap();

                db.close().await.unwrap();
            }

            // Verify all data with normal open
            {
                let db = Database::open(&path).await.unwrap();
                let v1 = db
                    .get(&global!("DATA"), &rumps_types::key!["key"])
                    .await
                    .unwrap();
                let v2 = db
                    .get(&global!("DATA"), &rumps_types::key!["key2"])
                    .await
                    .unwrap();

                assert_eq!(v1, Some(rumps_types::Value::from(42)));
                assert_eq!(v2, Some(rumps_types::Value::from(99)));

                db.close().await.unwrap();
            }
        }
    }

    mod reconfigure {
        use tempfile::TempDir;

        use super::*;
        use crate::SyncMode;

        #[tokio::test]
        async fn reconfigure_cache_size() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create with default cache size (1024)
            {
                let db = Database::create(&path).await.unwrap();
                db.close().await.unwrap();
            }

            // Reconfigure cache size (persisted)
            Database::reconfigure(&path)
                .cache_size(2048)
                .apply()
                .unwrap();

            // Reopen; new cache size should be active
            {
                let db = Database::open(&path).await.unwrap();
                let stats = db.debug().await;
                assert_eq!(
                    stats.storage.as_ref().map(|s| s.cache_size),
                    Some(2048)
                );
                db.close().await.unwrap();
            }

            // Reopen again; should still use reconfigured value
            {
                let db = Database::open(&path).await.unwrap();
                let stats = db.debug().await;
                assert_eq!(
                    stats.storage.as_ref().map(|s| s.cache_size),
                    Some(2048)
                );
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn reconfigure_sync_mode() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create with OnCommit mode (default)
            {
                let db = Database::builder()
                    .sync_mode(SyncMode::OnCommit)
                    .create(&path)
                    .await
                    .unwrap();
                db.close().await.unwrap();
            }

            // Reconfigure to Immediate
            Database::reconfigure(&path)
                .sync_mode(SyncMode::Immediate)
                .apply()
                .unwrap();

            // Verify data can still be written with new mode
            {
                let db = Database::open(&path).await.unwrap();
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("TEST"),
                        &rumps_types::key![1],
                        rumps_types::Value::from("value"),
                    )
                    .await
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }

            // Verify data persisted
            {
                let db = Database::open(&path).await.unwrap();
                let val = db
                    .get(&global!("TEST"), &rumps_types::key![1])
                    .await
                    .unwrap();
                assert_eq!(val, Some(rumps_types::Value::from("value")));
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn reconfigure_wal_max_file_size() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create database
            {
                let db = Database::create(&path).await.unwrap();
                db.close().await.unwrap();
            }

            // Reconfigure WAL max file size
            Database::reconfigure(&path)
                .wal_max_file_size(16 * 1024 * 1024)
                .apply()
                .unwrap();

            // Verify can still open and use
            {
                let db = Database::open(&path).await.unwrap();
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("DATA"),
                        &rumps_types::key!["key"],
                        rumps_types::Value::from(42),
                    )
                    .await
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn reconfigure_fails_when_db_open() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create and keep database open
            let db = Database::create(&path).await.unwrap();

            // Attempt to reconfigure while open
            let result = Database::reconfigure(&path).cache_size(4096).apply();

            assert!(result.is_err());
            let err = result.unwrap_err();
            assert!(
                matches!(err, StorageError::DatabaseLocked { .. }),
                "expected DatabaseLocked error, got: {err:?}"
            );

            db.close().await.unwrap();

            // Should succeed after close
            Database::reconfigure(&path)
                .cache_size(4096)
                .apply()
                .unwrap();
        }

        #[tokio::test]
        async fn reconfigure_multiple_options() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create database
            {
                let db = Database::create(&path).await.unwrap();
                db.close().await.unwrap();
            }

            // Reconfigure multiple options at once
            Database::reconfigure(&path)
                .cache_size(512)
                .sync_mode(SyncMode::Relaxed)
                .wal_max_file_size(8 * 1024 * 1024)
                .apply()
                .unwrap();

            // Verify cache_size was applied
            {
                let db = Database::open(&path).await.unwrap();
                let stats = db.debug().await;
                assert_eq!(
                    stats.storage.as_ref().map(|s| s.cache_size),
                    Some(512)
                );
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn reconfigure_nonexistent_db_fails() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("nonexistent_db");

            let result = Database::reconfigure(&path).cache_size(1024).apply();

            assert!(result.is_err());
        }

        #[tokio::test]
        async fn reconfigure_preserves_data() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("db");

            // Create and populate database
            {
                let db = Database::create(&path).await.unwrap();
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("DATA"),
                        &rumps_types::key!["key"],
                        rumps_types::Value::from(42),
                    )
                    .await
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }

            // Reconfigure
            Database::reconfigure(&path)
                .cache_size(2048)
                .apply()
                .unwrap();

            // Verify data preserved
            {
                let db = Database::open(&path).await.unwrap();
                let val = db
                    .get(&global!("DATA"), &rumps_types::key!["key"])
                    .await
                    .unwrap();
                assert_eq!(val, Some(rumps_types::Value::from(42)));
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn rebuild_with_different_min_degree() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");

            // Create source with min_degree 3
            {
                let db = Database::builder()
                    .min_degree(3)
                    .create(&src)
                    .await
                    .unwrap();
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("DATA"),
                        &rumps_types::key![1],
                        rumps_types::Value::from("a"),
                    )
                    .await?;
                    txn.set(
                        &global!("DATA"),
                        &rumps_types::key![2],
                        rumps_types::Value::from("b"),
                    )
                    .await?;
                    Ok(())
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }

            // Rebuild with different min_degree
            let out = Database::reconfigure(&src)
                .rebuild()
                .min_degree(5)
                .output(&dst)
                .apply()
                .await
                .unwrap();

            assert_eq!(out, dst);

            // Verify data in rebuilt database
            {
                let db = Database::open(&dst).await.unwrap();
                let v1 = db
                    .get(&global!("DATA"), &rumps_types::key![1])
                    .await
                    .unwrap();
                let v2 = db
                    .get(&global!("DATA"), &rumps_types::key![2])
                    .await
                    .unwrap();
                assert_eq!(v1, Some(rumps_types::Value::from("a")));
                assert_eq!(v2, Some(rumps_types::Value::from("b")));
                db.close().await.unwrap();
            }

            // Verify original unchanged
            {
                let db = Database::open(&src).await.unwrap();
                let v1 = db
                    .get(&global!("DATA"), &rumps_types::key![1])
                    .await
                    .unwrap();
                assert_eq!(v1, Some(rumps_types::Value::from("a")));
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn rebuild_multiple_globals() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");

            // Create source with multiple globals
            {
                let db = Database::create(&src).await.unwrap();
                db.transaction(|txn| async move {
                    txn.set(
                        &global!("ALPHA"),
                        &rumps_types::key!["x"],
                        rumps_types::Value::from(100),
                    )
                    .await?;
                    txn.set(
                        &global!("BETA"),
                        &rumps_types::key!["y"],
                        rumps_types::Value::from(200),
                    )
                    .await?;
                    Ok(())
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }

            // Rebuild
            Database::reconfigure(&src)
                .rebuild()
                .output(&dst)
                .apply()
                .await
                .unwrap();

            // Verify both globals copied
            {
                let db = Database::open(&dst).await.unwrap();
                let a = db
                    .get(&global!("ALPHA"), &rumps_types::key!["x"])
                    .await
                    .unwrap();
                let b = db
                    .get(&global!("BETA"), &rumps_types::key!["y"])
                    .await
                    .unwrap();
                assert_eq!(a, Some(rumps_types::Value::from(100)));
                assert_eq!(b, Some(rumps_types::Value::from(200)));
                db.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn rebuild_fails_without_output() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("src");

            // Create source
            {
                let db = Database::create(&src).await.unwrap();
                db.close().await.unwrap();
            }

            // Rebuild without output path
            let result = Database::reconfigure(&src).rebuild().apply().await;

            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("requires output path")
            );
        }

        #[tokio::test]
        async fn rebuild_fails_if_output_exists() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");

            // Create both source and destination
            {
                let db = Database::create(&src).await.unwrap();
                db.close().await.unwrap();
            }
            {
                let db = Database::create(&dst).await.unwrap();
                db.close().await.unwrap();
            }

            // Rebuild should fail
            let result = Database::reconfigure(&src)
                .rebuild()
                .output(&dst)
                .apply()
                .await;

            assert!(result.is_err());
            assert!(result.unwrap_err().to_string().contains("already exists"));
        }

        #[tokio::test]
        async fn rebuild_large_dataset_batched() {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");

            // Create source with many entries
            {
                let db = Database::create(&src).await.unwrap();
                db.transaction(|txn| async move {
                    // Insert 50 entries (more than default batch size of 1000, but small for test)
                    futures::stream::iter(0..50)
                        .map(Ok::<_, rumps_types::Error>)
                        .try_fold((), |(), i| {
                            let txn = &txn;
                            async move {
                                txn.set(
                                    &global!("DATA"),
                                    &rumps_types::key![i],
                                    rumps_types::Value::from(i * 10),
                                )
                                .await?;
                                Ok(())
                            }
                        })
                        .await
                })
                .await
                .unwrap();
                db.close().await.unwrap();
            }

            // Rebuild with small batch size to test batching
            Database::reconfigure(&src)
                .rebuild()
                .batch_size(10)
                .output(&dst)
                .apply()
                .await
                .unwrap();

            // Verify all entries copied
            {
                let db = Database::open(&dst).await.unwrap();
                futures::stream::iter(0..50)
                    .map(Ok::<_, rumps_types::Error>)
                    .try_for_each(|i| {
                        let db = &db;
                        async move {
                            let val = db
                                .get(&global!("DATA"), &rumps_types::key![i])
                                .await?;
                            assert_eq!(
                                val,
                                Some(rumps_types::Value::from(i * 10)),
                                "mismatch at key {i}"
                            );
                            Ok(())
                        }
                    })
                    .await
                    .unwrap();
                db.close().await.unwrap();
            }
        }
    }

    mod redo_wal {
        use rumps_types::{key, value};
        use tempfile::TempDir;

        use super::*;
        use crate::wal::{WalReader, WalWriterConfig};

        /// A kill of a `10^5` entry subtree is logged as exactly one `Kill`
        /// record, and reads none of the entries it removes.
        #[tokio::test]
        async fn large_kill_writes_one_record() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("test.db");
            let name = global!("A");
            let db = Database::create(&path).await.unwrap();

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

            // Only the `debug` feature counts entries read; the subtree walk
            // the kill used to log read every one of them through a cursor
            #[cfg(feature = "debug")]
            let read = db.debug().await.btree.entries_read;
            let n = name.clone();
            db.transaction(|txn| async move { txn.kill(&n, &key![1]).await })
                .await
                .unwrap();
            #[cfg(feature = "debug")]
            assert_eq!(db.debug().await.btree.entries_read, read);

            assert_eq!(
                db.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(db.get(&name, &key![2]).await.unwrap(), Some(value!(2)));
            db.close().await.unwrap();

            let wal_dir = path.join(Disk::WAL_DIR_NAME);
            let (res, _) = WalReader::open(&wal_dir)
                .await
                .unwrap()
                .recover()
                .await
                .unwrap();

            // `100_002` sets and their `TxnCommit`, then the kill and its own
            assert_eq!(res.records_processed, 100_005);
            let kills: Vec<(&Name, &Key)> = res
                .committed_ops
                .iter()
                .filter_map(|op| match &op.op {
                    WalOp::Kill { name, key } => Some((name, key)),
                    WalOp::Set { .. } => None,
                })
                .collect();
            assert_eq!(kills, [(&name, &key![1])]);
        }

        /// Opening a database replays a committed `Kill` the data file never
        /// saw, removing the key and every key beneath it, and a `Kill`
        /// followed by a `Set` of the same key in that order.
        #[tokio::test]
        async fn recovery_replays_kill() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("test.db");
            let name = global!("A");

            let db = Database::create(&path).await.unwrap();
            let n = name.clone();
            db.transaction(|txn| async move {
                txn.set(&n, &key![1, "a"], value!(1)).await?;
                txn.set(&n, &key![1, "b"], value!(2)).await?;
                txn.set(&n, &key![2], value!(3)).await?;
                txn.set(&n, &key![2, "a"], value!(4)).await?;
                txn.set(&n, &key![3], value!(5)).await?;
                Ok(())
            })
            .await
            .unwrap();
            db.close().await.unwrap();

            // Reading the log through first makes the writer continue its
            // sequence, so the batch replays after the sets
            let wal_dir = path.join(Disk::WAL_DIR_NAME);
            let (_, reader) = WalReader::open(&wal_dir)
                .await
                .unwrap()
                .recover()
                .await
                .unwrap();
            let wal = reader
                .into_writer(WalWriterConfig::default())
                .await
                .unwrap();
            let txn_id = TransactionId::from(u64::MAX);
            wal.append_batch(vec![
                WalRecord::Kill {
                    txn_id,
                    name: name.clone(),
                    key: key![1],
                },
                WalRecord::Kill {
                    txn_id,
                    name: name.clone(),
                    key: key![2],
                },
                WalRecord::Set {
                    txn_id,
                    name: name.clone(),
                    key: key![2],
                    value: value!(6),
                },
                WalRecord::TxnCommit { txn_id },
            ])
            .await
            .unwrap();
            wal.shutdown().await.unwrap();

            let db = Database::open(&path).await.unwrap();
            assert_eq!(db.get(&name, &key![1, "a"]).await.unwrap(), None);
            assert_eq!(db.get(&name, &key![1, "b"]).await.unwrap(), None);
            assert_eq!(
                db.data(&name, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(db.get(&name, &key![2]).await.unwrap(), Some(value!(6)));
            assert_eq!(db.get(&name, &key![2, "a"]).await.unwrap(), None);
            assert_eq!(
                db.data(&name, &key![2]).await.unwrap(),
                DataStatus::HasValue
            );
            assert_eq!(db.get(&name, &key![3]).await.unwrap(), Some(value!(5)));
            db.close().await.unwrap();
        }

        /// A replayed `Kill` at the empty key empties the global, taking its
        /// root out of the registry rather than leaving an empty tree
        #[tokio::test]
        async fn recovery_replays_kill_of_a_whole_global() {
            let temp = TempDir::new().unwrap();
            let path = temp.path().join("test.db");
            let name = global!("A");
            let keep = global!("B");

            let db = Database::create(&path).await.unwrap();
            let (n, k) = (name.clone(), keep.clone());
            db.transaction(|txn| async move {
                txn.set(&n, &key![1], value!(1)).await?;
                txn.set(&n, &key![1, "a"], value!(2)).await?;
                txn.set(&k, &key![1], value!(3)).await?;
                Ok(())
            })
            .await
            .unwrap();
            db.close().await.unwrap();

            let wal_dir = path.join(Disk::WAL_DIR_NAME);
            let (_, reader) = WalReader::open(&wal_dir)
                .await
                .unwrap()
                .recover()
                .await
                .unwrap();
            let wal = reader
                .into_writer(WalWriterConfig::default())
                .await
                .unwrap();
            let txn_id = TransactionId::from(u64::MAX);
            wal.append_batch(vec![
                WalRecord::Kill {
                    txn_id,
                    name: name.clone(),
                    key: key![],
                },
                WalRecord::TxnCommit { txn_id },
            ])
            .await
            .unwrap();
            wal.shutdown().await.unwrap();

            let db = Database::open(&path).await.unwrap();
            assert_eq!(db.get(&name, &key![1]).await.unwrap(), None);
            assert_eq!(db.get(&name, &key![1, "a"]).await.unwrap(), None);
            assert_eq!(
                db.data(&name, &key![]).await.unwrap(),
                DataStatus::NoData
            );
            assert_eq!(db.get(&keep, &key![1]).await.unwrap(), Some(value!(3)));
            db.close().await.unwrap();
        }
    }

    mod value_entries {
        use std::iter;
        use std::ops::Bound;

        use rumps_types::{Dir, key, value};
        use serde_json::json;

        use super::*;
        use crate::btree::tests::tests::assert_valid;

        /// A database whose global `^A` holds `pairs`, committed in one
        /// transaction
        async fn seeded(pairs: Vec<(Key, Value)>) -> Database {
            let db = Database::in_memory().await.unwrap();
            db.transaction(|txn| async move {
                txn.set_many(&global!("A"), &pairs).await
            })
            .await
            .unwrap();
            db
        }

        /// Kills `key` of `^A` in a transaction of its own
        async fn kill(db: &Database, k: Key) {
            db.transaction(
                |txn| async move { txn.kill(&global!("A"), &k).await },
            )
            .await
            .unwrap();
        }

        /// Every committed entry of `name` over `scan`
        async fn entries(
            db: &Database,
            name: &Name,
            scan: Scan,
        ) -> Vec<(Key, Value)> {
            db.collect(name, scan)
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap()
        }

        /// Every entry of `name` that `txn` sees over `scan`
        async fn txn_entries(
            txn: &Transaction,
            name: &Name,
            scan: Scan,
        ) -> Vec<(Key, Value)> {
            txn.collect(name, scan)
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn set_creates_no_prefix_entries() {
            let db = seeded(vec![(key![1, 2, 3], value!("x"))]).await;
            let a = global!("A");

            // Every stored entry has a value, so `collect` yields them all
            assert_eq!(
                entries(&db, &a, Scan::forward(..)).await,
                vec![(key![1, 2, 3], value!("x"))]
            );
            assert_eq!(db.get(&a, &key![1]).await.unwrap(), None);
            assert_eq!(db.get(&a, &key![1, 2]).await.unwrap(), None);
        }

        #[tokio::test]
        async fn descendants_are_derived() {
            let db = seeded(vec![(key![1, 2, 3], value!("x"))]).await;
            let a = global!("A");

            assert_eq!(
                db.data(&a, &key![1]).await.unwrap(),
                DataStatus::HasDescendants
            );
            assert_eq!(
                db.data(&a, &key![1, 2]).await.unwrap(),
                DataStatus::HasDescendants
            );
            assert_eq!(
                db.data(&a, &key![1, 2, 3]).await.unwrap(),
                DataStatus::HasValue
            );
            assert_eq!(
                db.data(&a, &key![2]).await.unwrap(),
                DataStatus::NoData
            );
        }

        #[tokio::test]
        async fn value_and_descendants() {
            let db =
                seeded(vec![(key![1], value!("a")), (key![1, 2], value!("b"))])
                    .await;

            assert_eq!(
                db.data(&global!("A"), &key![1]).await.unwrap(),
                DataStatus::Both
            );
        }

        #[tokio::test]
        async fn successor_that_is_not_a_descendant() {
            let db =
                seeded(vec![(key![1], value!("a")), (key![2, 5], value!("b"))])
                    .await;

            assert_eq!(
                db.data(&global!("A"), &key![1]).await.unwrap(),
                DataStatus::HasValue
            );
        }

        /// The entry beside the killed range keeps the very `Arc` it held,
        /// so the kill did not rewrite its value; no entry appears at the
        /// shared ancestor `{1}`; and no cursor reads an entry, which only
        /// the `debug` feature counts
        #[tokio::test]
        async fn kill_touches_nothing_outside_its_range() {
            let db = seeded(vec![
                (key![1, 2, 3], value!(1)),
                (key![1, 4], value!(2)),
            ])
            .await;
            let a = global!("A");

            let root = db.get_root(&a).unwrap();
            let kept = db
                .btree
                .search_from_node(root, &key![1, 4])
                .await
                .unwrap()
                .unwrap();
            #[cfg(feature = "debug")]
            let read = db.debug().await.btree.entries_read;

            kill(&db, key![1, 2]).await;

            #[cfg(feature = "debug")]
            assert_eq!(db.debug().await.btree.entries_read, read);
            let root = db.get_root(&a).unwrap();
            let after = db
                .btree
                .search_from_node(root, &key![1, 4])
                .await
                .unwrap()
                .unwrap();
            assert!(Arc::ptr_eq(&kept, &after), "`{{1,4}}` was rewritten");

            assert_eq!(
                entries(&db, &a, Scan::forward(..)).await,
                vec![(key![1, 4], value!(2))]
            );
            assert_eq!(db.get(&a, &key![1]).await.unwrap(), None);
            assert_eq!(
                db.data(&a, &key![1]).await.unwrap(),
                DataStatus::HasDescendants
            );
        }

        /// `true` and JSON have no successor, so `prefix_upper_bound` of
        /// either key reaches past `{1}` and would take its siblings too
        #[tokio::test]
        async fn kill_of_a_key_whose_last_subscript_has_no_successor() {
            let db = seeded(vec![
                (key![1, true], value!(1)),
                (key![1, true, "a"], value!(2)),
                (key![1, 5], value!(3)),
                (key![1, "s"], value!(4)),
                (key![1, json!({"k": 1})], value!(5)),
            ])
            .await;

            kill(&db, key![1, true]).await;
            kill(&db, key![1, json!({"k": 1})]).await;

            assert_eq!(
                entries(&db, &global!("A"), Scan::forward(..)).await,
                vec![(key![1, 5], value!(3)), (key![1, "s"], value!(4))]
            );
        }

        #[tokio::test]
        async fn killing_the_last_descendant() {
            let db = seeded(vec![(key![1, 4], value!(1))]).await;
            let a = global!("A");

            kill(&db, key![1, 4]).await;

            assert!(entries(&db, &a, Scan::forward(..)).await.is_empty());
            assert_eq!(
                db.data(&a, &key![1]).await.unwrap(),
                DataStatus::NoData
            );
        }

        #[tokio::test]
        async fn collect_yields_only_keys_with_a_value() {
            let a = global!("A");
            let want = vec![(key![1, 2, 3], value!("x"))];

            let db = seeded(want.clone()).await;
            assert_eq!(entries(&db, &a, Scan::forward(..)).await, want);
            assert_eq!(entries(&db, &a, Scan::reverse(..)).await, want);

            // A transaction that set the key itself, against an empty `^A`
            let db = Database::in_memory().await.unwrap();
            let txn = db.txn().await.unwrap();
            txn.set(&a, &key![1, 2, 3], value!("x")).await.unwrap();
            assert_eq!(txn_entries(&txn, &a, Scan::forward(..)).await, want);
            assert_eq!(txn_entries(&txn, &a, Scan::reverse(..)).await, want);
            txn.rollback().await.unwrap();
        }

        /// `{1}..={1}` holds no stored key even though `{1}` has a
        /// descendant, and `^B` does not exist
        #[tokio::test]
        async fn nothing_in_range() {
            let db = seeded(vec![(key![1, 2, 3], value!("x"))]).await;
            let (a, b) = (global!("A"), global!("B"));
            let scans = [
                (a.clone(), Scan::forward(key![1]..=key![1])),
                (a.clone(), Scan::reverse(key![1]..=key![1])),
                (a.clone(), Scan::forward(key![2]..)),
                (a.clone(), Scan::reverse(..key![1, 2, 3])),
                (b.clone(), Scan::forward(..)),
                (b, Scan::reverse(..)),
            ];

            let txn = db.txn().await.unwrap();
            stream::iter(scans)
                .for_each(|(n, s)| {
                    let (db, txn) = (&db, &txn);
                    async move {
                        assert!(
                            entries(db, &n, s.clone()).await.is_empty(),
                            "`Database::collect` of `{n}` over `{s:?}`"
                        );
                        assert!(
                            txn_entries(txn, &n, s.clone()).await.is_empty(),
                            "`Transaction::collect` of `{n}` over `{s:?}`"
                        );
                    }
                })
                .await;
            txn.rollback().await.unwrap();
        }

        /// A deterministic `xorshift64` generator, so a failing run replays
        /// from its seed
        struct Rng(u64);

        impl Rng {
            fn step(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }

            /// A number in `0..n`
            fn below(&mut self, n: usize) -> usize {
                usize::try_from(self.step() % n as u64).unwrap()
            }
        }

        /// What a variable should hold, as a map of the keys that have a
        /// value; a key has descendants when the first key after it in the
        /// map starts with it
        #[derive(Default)]
        struct Model(BTreeMap<Key, Value>);

        impl Model {
            fn kill(&mut self, k: &Key) {
                self.0.retain(|m, _| !m.starts_with(k));
            }

            fn data(&self, k: &Key) -> DataStatus {
                let desc = self
                    .0
                    .range((Bound::Excluded(k), Bound::Unbounded))
                    .next()
                    .is_some_and(|(n, _)| n.starts_with(k));
                match (self.0.contains_key(k), desc) {
                    (false, false) => DataStatus::NoData,
                    (true, false) => DataStatus::HasValue,
                    (false, true) => DataStatus::HasDescendants,
                    (true, true) => DataStatus::Both,
                }
            }

            fn query(&self, after: Option<&Key>) -> Option<Key> {
                let lo = after.map_or(Bound::Unbounded, Bound::Excluded);
                self.0
                    .range((lo, Bound::Unbounded))
                    .next()
                    .map(|(k, _)| k.clone())
            }

            /// The subscripts at `prefix.len()` of the keys under `prefix`
            /// come in order, so the first one past `after` is the next
            fn order(
                &self,
                prefix: &Key,
                after: Option<&Subscript>,
            ) -> Option<Subscript> {
                self.0
                    .range(prefix..)
                    .map(|(k, _)| k)
                    .take_while(|k| k.starts_with(prefix))
                    .filter_map(|k| k.get(prefix.len()))
                    .find(|s| after.is_none_or(|a| *s > a))
                    .cloned()
            }

            fn collect(&self, scan: &Scan) -> Vec<(Key, Value)> {
                let it = self
                    .0
                    .iter()
                    .filter(|(k, _)| scan.bounds().contains(k))
                    .map(|(k, v)| (k.clone(), v.clone()));
                match scan.dir() {
                    Dir::Forward => it.collect(),
                    Dir::Reverse => it.rev().collect(),
                }
            }
        }

        /// Applies random sets and kills to a local of a database of
        /// `min_degree` `deg` and to a `Model`, and every `50` steps checks
        /// that `get`, `data`, `order`, `query` and `collect` read what the
        /// model holds. Sets are of every key of depth `1` to `3` over seven
        /// subscripts covering every type, of which `true` and the JSON have
        /// no successor; kills are as deep, and now and then of the whole
        /// variable
        async fn agree_with_model(deg: usize, seed: u64) {
            let db = Database::builder()
                .min_degree(deg)
                .in_memory()
                .await
                .unwrap();
            let name = local!("M");
            let subs = [
                Subscript::Boolean(false),
                Subscript::Boolean(true),
                Subscript::from(1),
                Subscript::from(2),
                Subscript::from("a"),
                Subscript::Char('c'),
                Subscript::Json(json!({"k": 1})),
            ];
            // Every key of depth `0` to `3`, by depth
            let levels: Vec<Vec<Key>> =
                iter::successors(Some(vec![Key::new()]), |ks: &Vec<Key>| {
                    Some(
                        ks.iter()
                            .flat_map(|k| {
                                subs.iter().map(|s| {
                                    k.iter()
                                        .chain(iter::once(s))
                                        .cloned()
                                        .collect()
                                })
                            })
                            .collect(),
                    )
                })
                .take(4)
                .collect();
            let keys: Vec<&Key> = levels.iter().flatten().collect();
            let orders: Vec<(&Key, Option<&Subscript>)> = levels
                .iter()
                .take(3)
                .flatten()
                .flat_map(|p| {
                    iter::once(None)
                        .chain(subs.iter().map(Some))
                        .map(move |s| (p, s))
                })
                .collect();

            let (db, name, levels, keys, orders) =
                (&db, &name, &levels, &keys, &orders);
            let pick = |rng: &mut Rng, d: usize| -> Key {
                let lvl = levels.get(d).unwrap();
                lvl.get(rng.below(lvl.len())).unwrap().clone()
            };
            let bound = |rng: &mut Rng| -> Bound<Key> {
                let k = keys.get(rng.below(keys.len())).unwrap();
                match rng.below(3) {
                    0 => Bound::Unbounded,
                    1 => Bound::Included((*k).clone()),
                    _ => Bound::Excluded((*k).clone()),
                }
            };

            stream::iter(1..=1500_usize)
                .fold(
                    (Model::default(), Rng(seed)),
                    |(mut m, mut rng), i| async move {
                        if rng.below(5) == 0 {
                            let d = if rng.below(64) == 0 {
                                0
                            } else {
                                1 + rng.below(3)
                            };
                            let k = pick(&mut rng, d);
                            db.kill(name, &k).await.unwrap();
                            m.kill(&k);
                        } else {
                            let d = 1 + rng.below(3);
                            let k = pick(&mut rng, d);
                            let v = Value::Integer(i64::try_from(i).unwrap());
                            db.set(name, &k, v.clone()).await.unwrap();
                            m.0.insert(k, v);
                        }

                        if i % 50 == 0 {
                            let at = format!(
                                "degree `{deg}`, seed `{seed}`, step `{i}`"
                            );

                            // A tree that reads right can still be invalid
                            if let Some(r) = db.get_root(name) {
                                assert_valid(&db.btree, r, &at).await;
                            }

                            let got: Vec<_> = stream::iter(keys.iter())
                                .then(|k| async move {
                                    (
                                        db.get(name, k).await.unwrap(),
                                        db.data(name, k).await.unwrap(),
                                        db.query(name, Some(k)).await.unwrap(),
                                    )
                                })
                                .collect()
                                .await;
                            let want: Vec<_> = keys
                                .iter()
                                .map(|k| {
                                    (
                                        m.0.get(*k).cloned(),
                                        m.data(k),
                                        m.query(Some(k)),
                                    )
                                })
                                .collect();
                            assert_eq!(
                                got, want,
                                "`get`, `data`, `query` at {at}"
                            );
                            assert_eq!(
                                db.query(name, None).await.unwrap(),
                                m.query(None),
                                "first `query` at {at}"
                            );

                            let got: Vec<_> = stream::iter(orders.iter())
                                .then(|(p, s)| async move {
                                    db.order(name, p, *s).await.unwrap()
                                })
                                .collect()
                                .await;
                            let want: Vec<_> = orders
                                .iter()
                                .map(|(p, s)| m.order(p, *s))
                                .collect();
                            assert_eq!(got, want, "`order` at {at}");

                            let scans: Vec<Scan> =
                                iter::once(Scan::forward(..))
                                    .chain(iter::once(Scan::reverse(..)))
                                    .chain(iter::repeat_with(|| {
                                        let dir = if rng.below(2) == 0 {
                                            Dir::Forward
                                        } else {
                                            Dir::Reverse
                                        };
                                        let lo = bound(&mut rng);
                                        Scan::new((lo, bound(&mut rng)), dir)
                                    }))
                                    .take(10)
                                    .collect();
                            let got: Vec<_> = stream::iter(scans.iter())
                                .then(|s| entries(db, name, s.clone()))
                                .collect()
                                .await;
                            let want: Vec<_> =
                                scans.iter().map(|s| m.collect(s)).collect();
                            assert_eq!(
                                got, want,
                                "`collect` over `{scans:?}` at {at}"
                            );
                        }

                        (m, rng)
                    },
                )
                .await;
        }

        #[tokio::test]
        async fn reads_agree_with_a_model() {
            stream::iter([
                (2, 0x9e37_79b9_7f4a_7c15),
                (3, 1),
                (8, 0xdead_beef),
            ])
            .for_each(|(d, s)| agree_with_model(d, s))
            .await;
        }
    }
}
