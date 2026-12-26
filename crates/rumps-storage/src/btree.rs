use std::collections::HashMap;
use std::ops::{Bound, ControlFlow, Deref};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{future, mem};

use dashmap::DashMap;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, Stream, StreamExt, TryStreamExt, try_join};
use rumps_types::{DataStatus, Dir, Key, Scan, Subscript, Value};
use smallvec::SmallVec;
#[cfg(feature = "debug")]
use tokio::sync::RwLock;

use crate::engine;
use crate::error::{Result, StorageError};
use crate::node::{ChildVec, KeyVec, Node, NodeId, ValueVec};

#[cfg(test)]
pub(crate) mod tests;

/// Conditionally updates B-tree statistics when the `debug` feature is enabled.
///
/// When `debug` is disabled, this macro expands to nothing, eliminating
/// the write lock acquisition on every insert/delete operation.
///
/// # Usage
///
/// ```ignore
/// update_stats!(self, |stats| {
///     stats.node_count += 1;
///     stats.height = 1;
/// });
/// ```
macro_rules! update_stats {
    ($self:expr, |$stats:ident| $body:block) => {{
        #[cfg(feature = "debug")]
        {
            let mut $stats = $self.stats.write().await;
            $body
        }
        #[cfg(not(feature = "debug"))]
        {
            let _ = &$self; // suppress unused warning
        }
    }};
}

/// Lock-free node cache using `DashMap`.
///
/// Operations are synchronous (no `.await` needed) because `DashMap` uses
/// internal fine-grained sharding. Concurrent readers never block each other,
/// and operations complete immediately without yielding to the async runtime.
struct NodeCache {
    inner: DashMap<NodeId, Arc<Node>>,
}

impl NodeCache {
    fn new() -> Self {
        Self {
            inner: DashMap::with_capacity(1024),
        }
    }

    fn get(&self, id: NodeId) -> Option<Arc<Node>> {
        self.inner.get(&id).map(|r| Arc::clone(&*r))
    }

    fn insert(&self, id: NodeId, node: Arc<Node>) {
        self.inner.insert(id, node);
    }

    fn remove(&self, id: NodeId) -> Option<Arc<Node>> {
        self.inner.remove(&id).map(|(_, v)| v)
    }

    fn len(&self) -> usize {
        self.inner.len()
    }
}

/// A node that a commit removed from a published tree; it stays allocated
/// until no reader can reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Garbage {
    /// A single node: a shadowed original, a merged away sibling or a
    /// collapsed root.
    Node(NodeId),
    /// The root of a subtree that a kill unlinked; the subtree is not walked
    /// until it is reclaimed.
    Subtree(NodeId),
}

/// The state of one apply: the nodes it owns, and the nodes it removed.
///
/// A write never mutates a node a published version can reach. Descending
/// for a write, each node on the path is shadowed: when the apply does not
/// own it, it is cloned into `owned` under a fresh `NodeId`, its parent's
/// child pointer is rewritten to the copy, and the original is retired. A
/// node is shadowed only after its parent, so the owned nodes always form a
/// connected top part of the tree.
///
/// Owned nodes stay out of the node cache until `finish`, so the cache only
/// ever holds nodes that can no longer be mutated.
#[derive(Debug, Default)]
pub(crate) struct ApplyCtx {
    /// The nodes this apply created or shadowed, which it may mutate.
    owned: HashMap<NodeId, Node>,
    /// The published nodes and subtrees this apply removed.
    retired: Vec<Garbage>,
    /// The owned nodes this apply discarded, which no reader has seen;
    /// `finish` frees their pages.
    ///
    /// They are freed there rather than where they are discarded so that
    /// the allocator cannot hand a page back to a later `create` of the
    /// same apply, which would let a new node alias one that a node the
    /// apply unlinked still points to.
    freed: Vec<NodeId>,
}

/// A node read during an apply; borrowed from the `ApplyCtx` when it owns
/// the node, and shared with the node cache otherwise.
enum NodeRef<'a> {
    Owned(&'a Node),
    Shared(Arc<Node>),
}

impl Deref for NodeRef<'_> {
    type Target = Node;

    fn deref(&self) -> &Node {
        match self {
            Self::Owned(n) => n,
            Self::Shared(n) => n,
        }
    }
}

impl ApplyCtx {
    /// Owns the node `id`, shadowing it when the apply does not own it yet,
    /// and returns the `NodeId` of the owned copy, which takes the place of
    /// `id` in the tree: the apply reports it as the tree's new root when
    /// `id` was the root, and `own_child` writes it into the parent's child
    /// pointer otherwise.
    async fn own_root(&mut self, tree: &BTree, id: NodeId) -> Result<NodeId> {
        if self.owned.contains_key(&id) {
            Ok(id)
        } else {
            // The copy is unconditional because `id` stays readable through
            // every version that can still reach it; `Arc::unwrap_or_clone`
            // would move the node out when it holds the only reference, so a
            // retired original that no checkpoint has written yet would have
            // nothing left to read it from
            let node = (*tree.load_node(id).await?).clone();
            let copy = self.create(tree, node).await?;
            self.retired.push(Garbage::Node(id));
            Ok(copy)
        }
    }

    /// Adds `node` to the apply as a new owned node under a fresh `NodeId`,
    /// which it returns.
    async fn create(&mut self, tree: &BTree, node: Node) -> Result<NodeId> {
        let id = tree.allocator.allocate().await?;
        update_stats!(tree, |stats| {
            stats.node_count += 1;
        });
        self.owned.insert(id, node);
        Ok(id)
    }

    /// Owns the child at `idx` of the owned node `parent`, shadowing it when
    /// the apply does not own it yet, and returns the `NodeId` of the owned
    /// child. Fails, changing nothing, when `parent` is not owned.
    async fn own_child(
        &mut self,
        tree: &BTree,
        parent: NodeId,
        idx: usize,
    ) -> Result<NodeId> {
        let oob = || {
            StorageError::InvalidOperation(format!(
                "Child index {idx} out of bounds in {parent}"
            ))
        };
        let child =
            *self.read_owned(parent)?.children.get(idx).ok_or_else(oob)?;

        // The child is shadowed like a root, and its parent then points to
        // the copy in its place
        let id = self.own_root(tree, child).await?;
        *self.modify(parent)?.children.get_mut(idx).ok_or_else(oob)? = id;
        Ok(id)
    }

    /// Reads the node `id`, from the apply when it owns the node, and from
    /// the node cache otherwise.
    async fn read(&self, tree: &BTree, id: NodeId) -> Result<NodeRef<'_>> {
        match self.owned.get(&id) {
            Some(n) => Ok(NodeRef::Owned(n)),
            None => tree.load_node(id).await.map(NodeRef::Shared),
        }
    }

    /// Reads the owned node `id`, failing like `modify` when the apply does
    /// not own it. A caller that is about to change `id`, or a node whose
    /// ownership follows from its own, reads it with this rather than
    /// `read`, so that a missed conversion fails here instead of quietly
    /// reading the published node in its place.
    fn read_owned(&self, id: NodeId) -> Result<&Node> {
        self.owned.get(&id).ok_or_else(|| {
            StorageError::InvalidOperation(format!(
                "{id} is not owned by the apply"
            ))
        })
    }

    /// Returns the owned node `id` for mutation; fails when the apply does
    /// not own it, since a node it does not own may be published.
    fn modify(&mut self, id: NodeId) -> Result<&mut Node> {
        self.owned.get_mut(&id).ok_or_else(|| {
            StorageError::InvalidOperation(format!(
                "{id} is not owned by the apply"
            ))
        })
    }

    /// Discards the node `id`, which the caller has unlinked from the tree
    /// or is about to: an owned node leaves the apply, is recorded in
    /// `freed` for `finish` to free, since no reader has seen it, and is
    /// returned, while a node the apply does not own is retired as
    /// `Garbage::Node`.
    fn discard(&mut self, id: NodeId) -> Option<Node> {
        match self.owned.remove(&id) {
            Some(n) => {
                self.freed.push(id);
                Some(n)
            }
            None => {
                self.retired.push(Garbage::Node(id));
                None
            }
        }
    }

    /// Discards the node `id` like `discard`, and returns its contents,
    /// copied from the node cache when the apply does not own it; the copy
    /// is unconditional for the reason `own_root` gives.
    async fn remove(&mut self, tree: &BTree, id: NodeId) -> Result<Node> {
        match self.discard(id) {
            Some(n) => Ok(n),
            None => tree.load_node(id).await.map(|n| (*n).clone()),
        }
    }

    /// Discards the subtrees rooted at `ids`, which the caller has unlinked
    /// from the tree, walking only their owned part: each owned node leaves
    /// the apply and is recorded in `freed` for `finish` to free, and each
    /// node the apply does not own is retired as `Garbage::Subtree` without
    /// being read. Owned nodes form a connected top part of the tree, so
    /// nothing below a node the apply does not own is owned.
    fn retire_subtrees(&mut self, mut ids: ChildVec) {
        while let Some(id) = ids.pop() {
            match self.owned.remove(&id) {
                Some(n) => {
                    self.freed.push(id);
                    ids.extend(n.children);
                }
                None => self.retired.push(Garbage::Subtree(id)),
            }
        }
    }

    /// Ends the apply: the pages of the nodes it discarded are freed, and
    /// every owned node enters the node cache as a dirty node, never to be
    /// mutated again. Returns the garbage the apply retired.
    ///
    /// The apply's last mutation is over by now, so nothing points to a
    /// page freed here. Each is freed on its own, unlike the deallocations
    /// `delete_tree` gathers: an apply discards only copies it made itself,
    /// which its boundary paths bound, so there are too few of them to be
    /// worth batching.
    pub(crate) async fn finish(self, tree: &BTree) -> Result<Vec<Garbage>> {
        update_stats!(tree, |stats| {
            stats.node_count =
                stats.node_count.saturating_sub(self.freed.len());
        });
        futures::stream::iter(self.freed)
            .map(Ok)
            .try_for_each(|id| tree.allocator.deallocate(id))
            .await?;

        futures::stream::iter(self.owned)
            .map(Ok)
            .try_for_each(|(id, n)| tree.save_node(id, n))
            .await?;

        Ok(self.retired)
    }

    /// Ends a failed apply, the other way around from `finish`: the pages
    /// of every node it created are freed, the ones it still owns and the
    /// ones it discarded alike, no node enters the node cache, and nothing
    /// it retired is freed.
    ///
    /// No published version can reach a node the apply created, since a
    /// node is shadowed only after its parent and the root the apply
    /// returns is never installed, while every node it retired is still
    /// reachable from the root it started from, which therefore keeps its
    /// contents.
    ///
    /// Every page is freed even when freeing another one fails, and those
    /// failures are dropped: the caller reports the error that failed the
    /// apply, never one from cleaning up after it, and a page that could
    /// not be freed is only leaked.
    async fn abort(self, tree: &BTree) {
        update_stats!(tree, |stats| {
            stats.node_count = stats
                .node_count
                .saturating_sub(self.owned.len() + self.freed.len());
        });
        futures::stream::iter(self.owned.into_keys().chain(self.freed))
            .for_each(|id| tree.allocator.deallocate(id).map(drop))
            .await
    }
}

/// One operation of an apply, on the key it is paired with.
///
/// Neither variant can fail because of what it carries, so every error an
/// apply returns is an engine failure. Neither looks up or writes any key
/// but its own, or the ones under it for a `Kill`, so an apply keeps no
/// state from one operation to the next other than its `ApplyCtx`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Op {
    /// Inserts the entry at the key, or replaces its value when it exists.
    Set(Value),
    /// Removes the entry at the key and every entry whose key starts with
    /// it.
    Kill,
}

/// Statistics tracking for B-tree operations.
///
/// **Note**: Requires the `debug` feature to be enabled. Without it, all
/// fields will be zero (tracking is disabled to avoid lock contention).
#[derive(Debug, Clone, Default)]
pub struct BTreeStats {
    /// Current height of the tree.
    pub height: usize,
    /// Number of nodes allocated and not yet freed: the nodes of the trees
    /// in the current version, plus the retired nodes that pinned versions
    /// or the reclaimer still hold.
    ///
    /// Counted from open, so for a persistent database it leaves out the
    /// nodes written before it was opened; freeing one of those saturates
    /// the count at `0` rather than wrapping it, which can leave it
    /// reading low while nodes allocated since are still live.
    pub node_count: usize,
    /// Average fill factor (keys per node / max keys per node).
    pub avg_fill_factor: f64,
    /// Memory usage in bytes (estimated).
    pub memory_bytes: usize,
    /// Number of splits performed.
    pub splits: u64,
    /// Number of merges performed.
    pub merges: u64,
    /// Number of entries cursors have yielded, by `Cursor::advance` and
    /// `Cursor::advance_back`; every scan reads its entries through them.
    pub entries_read: u64,
}

/// Node ID allocation strategy; either in-memory (incrementing) or
/// disk-backed (delegates to the page allocator of the `Disk`).
pub(crate) enum NodeAllocator {
    InMemory { next_id: AtomicU64 },
    Disk { storage: Arc<engine::Disk> },
}

impl NodeAllocator {
    pub(crate) fn in_memory() -> Self {
        Self::InMemory {
            next_id: AtomicU64::new(0),
        }
    }

    pub(crate) fn disk(storage: Arc<engine::Disk>) -> Self {
        Self::Disk { storage }
    }

    pub(crate) async fn allocate(&self) -> Result<NodeId> {
        match self {
            Self::InMemory { next_id } => {
                Ok(NodeId::from(next_id.fetch_add(1, Ordering::Relaxed)))
            }
            Self::Disk { storage } => storage.allocate().await,
        }
    }

    pub(crate) async fn deallocate(&self, id: NodeId) -> Result<()> {
        match self {
            Self::InMemory { .. } => Ok(()),
            Self::Disk { storage } => storage.deallocate(id).await,
        }
    }

    pub(crate) async fn peek_next(&self) -> NodeId {
        match self {
            Self::InMemory { next_id } => {
                NodeId::from(next_id.load(Ordering::Relaxed))
            }
            Self::Disk { .. } => NodeId::from(0),
        }
    }
}

/// In-memory B-tree storage for RUMPS database.
///
/// This structure manages the hierarchical storage of B-tree nodes. It operates
/// purely on `NodeId`s—namespace management (mapping variable names to roots)
/// is handled by the `Database` layer.
///
/// # B-tree Properties
///
/// For a B-tree of minimum degree `t` (where `min_degree = t`):
/// - Each node (except root) contains `t-1` to `2t-1` keys
/// - Each internal node (except root) has `t` to `2t` children
/// - The root has `1` to `2t-1` keys (can be smaller)
/// - All leaves are at the same depth
/// - Keys within a node are sorted in ascending order
///
/// # Design Decisions
///
/// ## Root-Based API
///
/// All operations take a `root: NodeId` parameter instead of a `Name`. The
/// `Database` layer is responsible for mapping names to root `NodeId`s and
/// updating the mapping when tree operations change the root (splits/merges).
///
/// ## `DashMap` for nodes
///
/// Nodes are stored in a lock-free `DashMap`:
/// - `NodeId`s are arbitrary internal references (like page IDs)
/// - Logical ordering is maintained by the tree structure, not `NodeId` values
/// - `DashMap` uses internal fine-grained sharding for concurrent access
/// - Operations are synchronous, avoiding async scheduling overhead
///
/// # Thread Safety
///
/// The `BTree` is designed to be shared across threads using `Arc<BTree>`.
/// `DashMap` provides safe concurrent access with minimal contention.
///
/// # Examples
///
/// ```ignore
/// use rumps_storage::BTree;
/// use std::sync::Arc;
///
/// # tokio_test::block_on(async {
/// // Create a B-tree with minimum degree 3
/// let btree = Arc::new(BTree::new(3)?);
/// assert_eq!(btree.min_degree(), 3);
///
/// // Create an empty tree and get its root
/// let root = btree.create_tree().await?;
///
/// // Operations use root-based API
/// let new_root = btree.set_at(root, &key, value).await?;
/// # Ok::<(), rumps_storage::StorageError>(())
/// # });
/// ```
pub(crate) struct BTree {
    /// Lock-free node cache using `DashMap`.
    ///
    /// Operations are synchronous; `DashMap` uses internal fine-grained
    /// sharding for concurrent access without async overhead.
    ///
    /// `NodeId`s have no semantic ordering; the tree's logical ordering
    /// is maintained by parent-child links and sorted keys within each node.
    nodes: NodeCache,

    /// The `Disk` that persists the tree, or `None` for an in-memory tree.
    ///
    /// When `Some`, nodes are persisted to disk and the `nodes` map
    /// becomes a page cache with lazy loading.
    storage: Option<Arc<engine::Disk>>,

    /// Node ID allocator strategy.
    allocator: NodeAllocator,

    /// Minimum degree `t` of the B-tree.
    ///
    /// Nodes (except root) contain `t-1` to `2t-1` keys.
    /// Internal nodes (except root) have `t` to `2t` children.
    min_degree: usize,

    /// Optional memory limit in bytes.
    ///
    /// When set, operations will fail if memory usage exceeds this limit.
    /// This prevents unbounded growth in memory-constrained environments.
    max_memory_bytes: Option<usize>,

    /// Statistics tracking for monitoring and debugging.
    ///
    /// Only compiled when the `debug` feature is enabled. Tracking stats
    /// requires a write lock on every insert/delete, which adds significant
    /// overhead in write-heavy workloads.
    #[cfg(feature = "debug")]
    stats: RwLock<BTreeStats>,
}

/// Builder for constructing `BTree` instances.
///
/// This is the only way to create a `BTree`. Use the builder pattern to configure
/// the tree before calling `build()`.
///
/// # Examples
///
/// ```ignore
/// // In-memory tree with defaults (min_degree=3)
/// let btree = BTreeBuilder::default().build()?;
///
/// // In-memory tree with custom degree
/// let btree = BTreeBuilder::default()
///     .min_degree(5)
///     .build()?;
///
/// // Disk-backed tree
/// let btree = BTreeBuilder::default()
///     .min_degree(3)
///     .storage(storage_engine)
///     .build()?;
///
/// // Tree with memory limit
/// let btree = BTreeBuilder::default()
///     .max_memory_bytes(10_000_000)
///     .build()?;
/// ```
#[derive(Default)]
pub(crate) struct BTreeBuilder {
    min_degree: Option<usize>,
    storage: Option<Arc<engine::Disk>>,
    max_memory_bytes: Option<usize>,
}

impl BTreeBuilder {
    /// Sets the minimum degree `t` of the B-tree.
    ///
    /// Nodes (except root) contain `t-1` to `2t-1` keys.
    /// Internal nodes (except root) have `t` to `2t` children.
    ///
    /// Default: `3` (nodes contain 2-5 keys, internal nodes have 3-6 children).
    ///
    /// # Panics
    ///
    /// Will return an error from `build()` if `min_degree < 2`.
    pub(crate) const fn min_degree(mut self, deg: usize) -> Self {
        self.min_degree = Some(deg);
        self
    }

    /// Sets the `Disk` that persists the tree.
    ///
    /// When set, the tree becomes disk-backed with lazy-loading and page caching.
    /// When `None` (default), the tree operates entirely in memory.
    pub(crate) fn storage(mut self, s: Arc<engine::Disk>) -> Self {
        self.storage = Some(s);
        self
    }

    /// Sets an optional memory limit in bytes.
    ///
    /// When set, operations will fail if memory usage exceeds this limit.
    /// Default: `None` (unlimited).
    pub(crate) const fn max_memory_bytes(mut self, bytes: usize) -> Self {
        self.max_memory_bytes = Some(bytes);
        self
    }

    /// Builds the `BTree` with the configured settings. Fails if `min_degree < 2`.
    pub(crate) fn build(self) -> Result<BTree> {
        let min_degree = self.min_degree.unwrap_or(3);

        if min_degree < 2 {
            Err(StorageError::InvalidConfiguration(
                "min_degree must be >= 2".to_string(),
            ))
        } else {
            let allocator = match &self.storage {
                Some(storage) => NodeAllocator::disk(Arc::clone(storage)),
                None => NodeAllocator::in_memory(),
            };

            Ok(BTree {
                nodes: NodeCache::new(),
                storage: self.storage,
                allocator,
                min_degree,
                max_memory_bytes: self.max_memory_bytes,
                #[cfg(feature = "debug")]
                stats: RwLock::new(BTreeStats::default()),
            })
        }
    }
}

/// Equivalents of MUMPS primitive operations (e.g. `SET`, `GET`, `KILL`, `DATA`,
/// `ORDER`, etc...).
///
/// Root-based API - All operations take a `root: NodeId` parameter.
/// Write operations may return a new root if the tree structure changes.
impl BTree {
    /// Applies `ops`, one commit's operations for one name, in the order
    /// given, to the tree rooted at `root`, or to an empty tree when `root`
    /// is `None`. Returns the root of the new tree, or `None` when the tree
    /// became empty.
    ///
    /// A commit passes its operations in key order, with a `Kill` before a
    /// `Set` at the same key; the write buffer holds a later write under a
    /// killed key only when it came after the kill, so key order is the
    /// order in which they happened.
    ///
    /// Every node the apply changes is owned by `ctx`, shadowing the ones it
    /// does not own yet, so the tree at `root` keeps its contents, and a
    /// node is copied at most once however many operations change it. The
    /// caller ends an apply that succeeds with `ApplyCtx::finish`. One that
    /// fails ends itself with `ApplyCtx::abort`, which frees every page it
    /// allocated and leaves `ctx` empty, and returns its own error.
    ///
    /// `ctx` arrives empty, a context of this apply alone: a failure aborts
    /// the whole of it, which would free the nodes an apply that shared it
    /// had created and lose the garbage that one retired.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let mut ctx = ApplyCtx::default();
    /// let ops = [(key![1], Op::Kill), (key![1], Op::Set(value!("a")))];
    /// let new_root = btree.apply(root, ops, &mut ctx).await?;
    /// let garbage = ctx.finish(&btree).await?;
    /// ```
    pub(crate) async fn apply(
        &self,
        root: Option<NodeId>,
        ops: impl IntoIterator<Item = (Key, Op)>,
        ctx: &mut ApplyCtx,
    ) -> Result<Option<NodeId>> {
        // Each step hands `ctx` on to the next through the fold's state,
        // since a step's future must own the borrow it mutates through
        let res = futures::stream::iter(ops.into_iter().map(Ok))
            .try_fold((root, &mut *ctx), |(r, ctx), (key, op)| async move {
                let r = match (op, r) {
                    (Op::Set(v), r) => {
                        // An empty tree starts as a leaf the apply owns
                        let r = match r {
                            Some(r) => r,
                            None => {
                                let id =
                                    ctx.create(self, Node::new_leaf()).await?;
                                update_stats!(self, |stats| {
                                    stats.height = 1;
                                });
                                id
                            }
                        };
                        Some(self.set_at_node(ctx, r, &key, v).await?)
                    }
                    (Op::Kill, Some(r)) => {
                        let r = ctx.own_root(self, r).await?;
                        if self.remove_prefix_range(ctx, r, &key).await? {
                            self.shrink_root_chain(ctx, r).await?
                        } else {
                            Some(r)
                        }
                    }
                    (Op::Kill, None) => None,
                };
                Ok((r, ctx))
            })
            .await
            .map(|(r, _)| r);

        match res {
            Ok(r) => Ok(r),
            Err(e) => {
                mem::take(ctx).abort(self).await;
                Err(e)
            }
        }
    }

    /// Sets a value at the specified key in the tree rooted at `root`, in an
    /// apply of its own.
    ///
    /// Returns the new root `NodeId`. The set copies every node on its path
    /// instead of modifying it, so the root always changes, and the tree at
    /// `root` keeps its old contents.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let new_root = btree.set_at(root, &key, "John Doe".into()).await?;
    /// // The root always changes, so the Database layer always updates it
    /// db.update_root(&mut publ, &name, new_root).await;
    /// ```
    pub(crate) async fn set_at(
        &self,
        root: NodeId,
        key: &Key,
        value: Value,
    ) -> Result<NodeId> {
        let mut ctx = ApplyCtx::default();
        let ops = [(key.clone(), Op::Set(value))];
        let r = self.apply(Some(root), ops, &mut ctx).await?;

        // The retired garbage is dropped, which leaves its nodes allocated:
        // no version receives it, so nothing tells when the last reader
        // that can reach them is gone
        ctx.finish(self).await?;

        r.ok_or_else(|| {
            StorageError::InvalidOperation(
                "A set left its tree empty".to_string(),
            )
        })
    }

    /// Gets the value at `key` in the tree rooted at `root`.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let value = btree.get_at(root, &key).await?;
    /// ```
    pub(crate) async fn get_at(
        &self,
        root: NodeId,
        key: &Key,
    ) -> Result<Option<Value>> {
        self.search_from_node(root, key)
            .await
            .map(|o| o.map(Arc::unwrap_or_clone))
    }

    /// Deletes a key and all its descendants from the tree rooted at `root`,
    /// in an apply of its own, implementing MUMPS `KILL` semantics via a
    /// single-pass subtree drop.
    ///
    /// Returns the new root `NodeId`, or `None` if the tree became empty
    /// after the deletion. The root and every node the kill changes are
    /// copies owned by the apply, shadowing the ones it does not own yet,
    /// so the root always changes and the tree at `root` keeps its old
    /// contents.
    ///
    /// # Algorithm
    ///
    /// A single top-down walk (`remove_prefix_range`) that exploits the fact
    /// that prefix-matching keys form a **contiguous range** in the B-tree's
    /// sorted key space:
    ///
    /// 1. At each internal node, identify matching keys `[start, end)`.
    /// 2. Children `c[start+1..end]` lie entirely within the range; once
    ///    they are unlinked, retire their whole subtrees with
    ///    `ApplyCtx::retire_subtrees`, which reads none of their nodes (no
    ///    per-key work).
    /// 3. The two **boundary** children `c[start]` and `c[end]` may partially
    ///    overlap the range; own them and descend into them (iterative
    ///    explicit stack).
    /// 4. At leaves, batch-drain the matching slice in one operation.
    /// 5. On the way back up (`Fixup`), merge the two boundary children
    ///    (separators between them were removed) and rebalance.
    ///
    /// Complexity: O(height * t) individual key removals for the boundary
    /// nodes at each level, plus one retirement per interior child. The
    /// bulk of the keys (those inside interior subtrees) are never
    /// individually traversed, and the nodes holding them are never read.
    ///
    /// After removal, `shrink_root_chain` collapses any empty root chain.
    /// Nothing outside the removed range is looked up or written: keys that
    /// only have descendants have no entry, so no other entry can depend on
    /// what the kill removed.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// match btree.kill_at(root, &key).await? {
    ///     Some(new_root) => db.update_root(&mut publ, &name, new_root).await,
    ///     None => db.remove_root(&mut publ, &name).await,
    /// }
    /// ```
    pub(crate) async fn kill_at(
        &self,
        root: NodeId,
        key: &Key,
    ) -> Result<Option<NodeId>> {
        let mut ctx = ApplyCtx::default();
        let ops = [(key.clone(), Op::Kill)];
        let r = self.apply(Some(root), ops, &mut ctx).await?;

        // The retired garbage is dropped, which leaves its nodes allocated:
        // no version receives it, so nothing tells when the last reader
        // that can reach them is gone
        ctx.finish(self).await.map(|_| r)
    }

    /// Checks the data status of a node (MUMPS `$DATA`).
    ///
    /// The value comes from the entry at `key`. Descendants are derived: a
    /// key sorts before all of its descendants, with no other key between
    /// them, so `key` has descendants if and only if the smallest stored key
    /// greater than it starts with it. Both are read from `root`.
    ///
    /// - `NoData` (0): `key` has neither a value nor descendants
    /// - `HasValue` (1): `key` has a value but no descendants
    /// - `HasDescendants` (10): `key` has descendants but no value
    /// - `Both` (11): `key` has both a value and descendants
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let status = btree.data_at(root, &key).await?;
    /// ```
    pub(crate) async fn data_at(
        &self,
        root: NodeId,
        key: &Key,
    ) -> Result<DataStatus> {
        // Two independent descents of the same root, so they overlap
        let (val, succ) = try_join!(
            self.search_from_node(root, key),
            self.find_successor_entry(root, key)
        )?;

        let desc = succ.is_some_and(|(k, _)| k.starts_with(key));

        let status = match (val.is_some(), desc) {
            (false, false) => DataStatus::NoData,
            (true, false) => DataStatus::HasValue,
            (false, true) => DataStatus::HasDescendants,
            (true, true) => DataStatus::Both,
        };

        Ok(status)
    }

    /// Returns the next full key in lexicographic order (MUMPS `$QUERY`).
    ///
    /// Unlike `$ORDER` which returns the next subscript at a level, `$QUERY`
    /// returns the complete path to the next node with a value: the leftmost
    /// key when `after` is `None`, and otherwise the smallest key strictly
    /// greater than `after`.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let next_key = btree.query_at(root, Some(&key)).await?;
    /// ```
    pub(crate) async fn query_at(
        &self,
        root: NodeId,
        after: Option<&Key>,
    ) -> Result<Option<Key>> {
        match after {
            None => self.find_leftmost_entry(root).await,
            Some(key) => self.find_successor_entry(root, key).await,
        }
        .map(|o| o.map(|(k, _)| k))
    }

    /// Returns the next subscript at a specific level (MUMPS `$ORDER`).
    ///
    /// Unlike `$QUERY` which returns the full key path, `$ORDER` returns just
    /// the next subscript value at the level defined by `prefix`.
    ///
    /// The `prefix` is the parent key path defining the level to iterate;
    /// `after` is the `Subscript` to start after, or `None` to get the first.
    /// The next subscript is the one at `prefix.len()` of the first key
    /// under `prefix` after `prefix` itself, or after `prefix + [after]`
    /// and all of its descendants. One seek finds it, so the cost does
    /// not depend on how many keys lie under `prefix + [after]`.
    ///
    /// # Examples
    ///
    /// ```text
    /// Tree contents of variable (i.e. local/global):
    ///   [1, "A"] = ...
    ///   [1, "B"] = ...
    ///   [2, "C"] = ...
    ///
    /// order_at(root, [], None)       -> Some(1)    ; first subscript at root
    /// order_at(root, [], Some(1))    -> Some(2)    ; next subscript at root
    /// order_at(root, [1], None)      -> Some("A")  ; first subscript under [1]
    /// order_at(root, [1], Some("A")) -> Some("B")  ; next subscript under [1]
    /// order_at(root, [1], Some("B")) -> None       ; no more under [1]
    /// ```
    pub(crate) async fn order_at(
        &self,
        root: NodeId,
        prefix: &Key,
        after: Option<&Subscript>,
    ) -> Result<Option<Subscript>> {
        let skip = after.map(|s| {
            let mut k = prefix.clone();
            k.push(s.clone());
            k
        });
        let to = match &skip {
            Some(k) => Seek::Past(k),
            None => Seek::At(prefix),
        };

        let mut cur = Cursor::seek(self, root, to).await?;
        let next = match cur.advance().await? {
            Some((k, _)) if k == *prefix => cur.advance().await?,
            other => other,
        };

        Ok(next
            .filter(|(k, _)| k.starts_with(prefix))
            .and_then(|(k, _)| k.get(prefix.len()).cloned()))
    }

    /// Creates a stream of the entries of the tree at `root` (RUMPS
    /// `$COLLECT`).
    ///
    /// This is a RUMPS extension (not in traditional MUMPS) that provides
    /// stream-based iteration over tree entries.
    ///
    /// Uses a `Cursor` for `O(1)` amortized iteration instead of per-entry
    /// root-to-leaf descent. The `Scan` controls direction, range bounds,
    /// and the initial seek target. A forward scan with `past` set starts
    /// after `past` and all of its descendants instead of at its start
    /// bound, in one descent, so a caller that skips a subtree reads none
    /// of its entries. No bound on a `Scan` can express that start when the
    /// last subscript of `past` has no successor.
    ///
    /// `root` must stay reachable for as long as the stream lives, which
    /// `pin` is the caller's means of ensuring; the tree only carries it in
    /// the stream's state and never reads it, so what it takes to keep
    /// `root` alive is the caller's business. The stream releases `pin` as
    /// soon as it ends, after its last entry or an error, without waiting to
    /// be dropped; dropping it earlier releases it too.
    pub(crate) fn entries_at<P: Send + 'static>(
        &self,
        pin: P,
        root: NodeId,
        scan: Scan,
        past: Option<Key>,
    ) -> impl Stream<Item = Result<(Key, Value)>> + Send + '_ {
        let args = Arc::new((scan, past));

        futures::stream::unfold(CollectState::NeedSeek(pin), move |state| {
            let args = Arc::clone(&args);

            async move {
                let (scan, past) = &*args;
                match state {
                    CollectState::Done => None,
                    CollectState::NeedSeek(pin) => {
                        let near = match scan.dir() {
                            Dir::Forward => scan.bounds().start(),
                            Dir::Reverse => scan.bounds().end(),
                        };
                        let to = match (near, past) {
                            (_, Some(p)) => Seek::Past(p),
                            (Bound::Unbounded, None) => Seek::Edge,
                            (Bound::Included(k) | Bound::Excluded(k), None) => {
                                Seek::At(k)
                            }
                        };

                        let res = match scan.dir() {
                            Dir::Forward => Cursor::seek(self, root, to).await,
                            Dir::Reverse => {
                                Cursor::seek_back(self, root, to).await
                            }
                        };

                        match res {
                            Err(e) => Some((Err(e), CollectState::Done)),
                            Ok(mut cur) => Self::scan_advance(&mut cur, scan)
                                .await
                                .map(|item| match item {
                                    Ok(v) => (
                                        Ok(v),
                                        CollectState::Scanning(
                                            Box::new(cur),
                                            pin,
                                        ),
                                    ),
                                    Err(e) => (Err(e), CollectState::Done),
                                }),
                        }
                    }
                    CollectState::Scanning(mut cur, pin) => {
                        Self::scan_advance(&mut cur, scan).await.map(|item| {
                            match item {
                                Ok(v) => {
                                    (Ok(v), CollectState::Scanning(cur, pin))
                                }
                                Err(e) => (Err(e), CollectState::Done),
                            }
                        })
                    }
                }
            }
        })
    }
}

// Public utilities
impl BTree {
    /// Loads a node from cache or disk.
    ///
    /// First checks the in-memory `nodes` cache. On cache miss, loads from
    /// storage (if available) and adds to cache. Returns
    /// `StorageError::NodeNotFound` if absent from both.
    async fn load_node(&self, id: NodeId) -> Result<Arc<Node>> {
        // Check cache first; on miss, load from disk
        match self.nodes.get(id) {
            Some(node) => Ok(node),
            None => {
                let storage = self
                    .storage
                    .as_ref()
                    .ok_or(StorageError::NodeNotFound(*id))?;

                let node = storage.read(id).await?;
                self.nodes.insert(id, Arc::clone(&node));
                Ok(node)
            }
        }
    }

    /// Saves a node to the in-memory cache and marks it dirty.
    ///
    /// **BTree is purely in-memory**; it does NOT write to disk directly.
    /// Disk writes happen during checkpoint/flush at the Database layer.
    ///
    /// For disk-backed trees, the page is marked dirty in the `Disk`.
    /// For in-memory trees, just updates the node map.
    async fn save_node(&self, id: NodeId, node: Node) -> Result<()> {
        let node = Arc::new(node);

        if let Some(storage) = self.storage.as_ref() {
            storage.mark_dirty(id);
        }

        self.nodes.insert(id, node);
        Ok(())
    }

    /// Resolves a node from the in-memory cache (`DashMap`).
    ///
    /// Used by the flush path to get node data for dirty pages.
    pub(crate) fn resolve_node(&self, id: NodeId) -> Option<Arc<Node>> {
        self.nodes.get(id)
    }

    /// Creates a new empty tree and returns its root `NodeId`.
    ///
    /// This allocates an empty leaf node that serves as the root of a new tree.
    /// The `Database` layer should call this when creating a new variable.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let root = btree.create_tree().await?;
    /// // Now use `root` with `set_at()`, `get_at()`, etc.
    /// ```
    pub(crate) async fn create_tree(&self) -> Result<NodeId> {
        let id = self.allocator.allocate().await?;
        let node = Node::new_leaf();

        self.save_node(id, node).await?;

        update_stats!(self, |stats| {
            stats.node_count += 1;
            stats.height = 1;
        });

        Ok(id)
    }

    /// Deletes an entire tree rooted at `root`, deallocating all nodes.
    ///
    /// Returns the number of nodes that were deallocated. After this call,
    /// the `root` `NodeId` is invalid and must not be used.
    ///
    /// Each step frees one level of the tree and yields the number of nodes
    /// it freed, carrying the next level as the stream's state, so the walk
    /// keeps no frontier of its own.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let freed = btree.delete_tree(root).await?;
    /// println!("Freed {} nodes", freed);
    /// ```
    pub(crate) async fn delete_tree(&self, root: NodeId) -> Result<usize> {
        futures::stream::try_unfold(
            vec![root],
            |batch: Vec<NodeId>| async move {
                if batch.is_empty() {
                    Ok(None)
                } else {
                    let loads: FuturesUnordered<_> = batch
                        .iter()
                        .map(
                            |&id| async move { (id, self.load_node(id).await) },
                        )
                        .collect();
                    let loaded: Vec<_> = loads.collect().await;

                    // The nodes freed and the next level
                    let (freed, next) = loaded.into_iter().try_fold(
                        (0usize, Vec::new()),
                        |(f, mut next), (id, res)| match res {
                            Err(StorageError::NodeNotFound(_)) => Ok((f, next)),
                            Err(e) => Err(e),
                            Ok(node) => {
                                self.nodes.remove(id);
                                if !node.is_leaf {
                                    next.extend(node.children.iter().copied());
                                }
                                Ok((f + 1, next))
                            }
                        },
                    )?;

                    update_stats!(self, |stats| {
                        stats.node_count =
                            stats.node_count.saturating_sub(freed);
                    });

                    let deallocs: FuturesUnordered<_> = batch
                        .iter()
                        .map(|&id| self.allocator.deallocate(id))
                        .collect();
                    deallocs.try_collect::<Vec<_>>().await?;

                    Ok(Some((freed, next)))
                }
            },
        )
        .try_fold(0, |n, freed| future::ready(Ok(n + freed)))
        .await
    }

    /// Frees `g`, which no reader can reach any more: a `Garbage::Node`
    /// leaves the node cache and its page is freed, and a
    /// `Garbage::Subtree` is walked and every node in it freed the same
    /// way, loading from disk the nodes the cache does not hold.
    ///
    /// A node leaves the cache before its page is freed, so a page handed
    /// back to the allocator is never still readable under its old
    /// `NodeId`. An in-memory tree has no pages, so it only removes nodes
    /// from the cache.
    pub(crate) async fn reclaim(&self, g: Garbage) -> Result<()> {
        match g {
            Garbage::Node(id) => {
                self.nodes.remove(id);
                update_stats!(self, |stats| {
                    stats.node_count = stats.node_count.saturating_sub(1);
                });
                self.allocator.deallocate(id).await
            }
            Garbage::Subtree(id) => self.delete_tree(id).await.map(drop),
        }
    }

    /// Returns the minimum degree of this B-tree.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::BTree;
    ///
    /// # tokio_test::block_on(async {
    /// let btree = BTree::new(4)?;
    /// assert_eq!(btree.min_degree(), 4);
    /// # Ok::<(), rumps_storage::StorageError>(())
    /// # });
    /// ```
    pub(crate) fn min_degree(&self) -> usize {
        self.min_degree
    }

    /// Returns the total number of nodes in this B-tree.
    ///
    /// This is an async method because it requires acquiring a read lock
    /// on the nodes collection.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::BTree;
    ///
    /// # tokio_test::block_on(async {
    /// let btree = BTree::new(3)?;
    /// assert_eq!(btree.node_count(), 0);
    /// # Ok::<(), rumps_storage::StorageError>(())
    /// # });
    /// ```
    pub(crate) fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Returns whether a memory limit is configured.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::BTree;
    ///
    /// # tokio_test::block_on(async {
    /// let btree = BTree::new(3)?;
    /// assert!(!btree.has_memory_limit());
    ///
    /// let btree = BTree::with_config(3, Some(1000000))?;
    /// assert!(btree.has_memory_limit());
    /// # Ok::<(), rumps_storage::StorageError>(())
    /// # });
    /// ```
    pub(crate) fn has_memory_limit(&self) -> bool {
        self.max_memory_bytes.is_some()
    }

    /// Returns the current statistics for this B-tree.
    ///
    /// When the `debug` feature is disabled, returns default (zero) stats.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::BTree;
    ///
    /// # tokio_test::block_on(async {
    /// let btree = BTree::new(3)?;
    /// let stats = btree.stats().await;
    /// assert_eq!(stats.node_count, 0);
    /// # Ok::<(), rumps_storage::StorageError>(())
    /// # });
    /// ```
    pub(crate) async fn stats(&self) -> BTreeStats {
        #[cfg(feature = "debug")]
        {
            self.stats.read().await.clone()
        }
        #[cfg(not(feature = "debug"))]
        {
            BTreeStats::default()
        }
    }
}

/// Direction for sibling borrowing during B-tree rebalancing.
/// (used in private `impl` methods below)
enum BorrowDir {
    Left,
    Right,
}

/// One level in a `Cursor`'s descent stack.
#[derive(Clone, Copy)]
pub(crate) struct StackEntry {
    pub(crate) node: NodeId,
    pub(crate) idx: usize,
    pub(crate) len: usize,
}

/// Where `Cursor::seek` and `Cursor::seek_back` position a new cursor.
#[derive(Clone, Copy)]
pub(crate) enum Seek<'k> {
    /// At the first key in the cursor's direction: the leftmost for
    /// `seek`, the rightmost for `seek_back`.
    Edge,
    /// For `seek`, at the first key `>= k`; for `seek_back`, at the last
    /// key `<= k`.
    At(&'k Key),
    /// For `seek`, at the first key after `k` and all of its descendants;
    /// for `seek_back`, at the last key that is `<= k` or a descendant of
    /// `k`.
    ///
    /// The descendants of `k` sort directly after `k`, so the keys that
    /// are `<= k` or start with `k` form a prefix of the key order, and
    /// each node is partitioned on that predicate. Unlike seeking to
    /// `k.prefix_upper_bound()`, this is exact when the last subscript of
    /// `k` has no successor, as for `true` or a JSON subscript.
    Past(&'k Key),
}

impl Seek<'_> {
    /// Locates the target in the sorted `keys` of one node, as
    /// `binary_search` does: `(i, true)` for the key `i` equal to it,
    /// otherwise `(i, false)` with `i` the number of keys before it.
    /// `Edge` is before every key going forward and after every key going
    /// back.
    fn locate(self, keys: &[Key], dir: Dir) -> (usize, bool) {
        match (self, dir) {
            (Self::Edge, Dir::Forward) => (0, false),
            (Self::Edge, Dir::Reverse) => (keys.len(), false),
            (Self::At(key), _) => match keys.binary_search(key) {
                Ok(i) => (i, true),
                Err(i) => (i, false),
            },
            (Self::Past(key), _) => (
                keys.partition_point(|k| k <= key || k.starts_with(key)),
                false,
            ),
        }
    }
}

/// A cursor for in-order traversal of a B-tree.
///
/// Holds a stack of `StackEntry` frames from root to the current
/// position. Nodes are loaded on demand via `BTree::load_node`;
/// the `DashMap` cache makes re-loads `O(1)`.
pub(crate) struct Cursor<'a> {
    stack: SmallVec<[StackEntry; 8]>,
    tree: &'a BTree,
    exhausted: bool,
}

impl<'a> Cursor<'a> {
    /// Positions the cursor at the key `to` names.
    pub(crate) async fn seek(
        tree: &'a BTree,
        root: NodeId,
        to: Seek<'_>,
    ) -> Result<Cursor<'a>> {
        let mut stack: SmallVec<[StackEntry; 8]> = SmallVec::new();

        // Every target follows the same descent pattern: load node,
        // compute position, push, maybe descend into a child. Only an
        // exact `At` match stops the descent above a leaf.
        let mut cur = Some(root);
        while let Some(id) = cur.take() {
            let node = tree.load_node(id).await?;
            let (pos, exact) = to.locate(&node.keys, Dir::Forward);
            let descend = !exact && !node.is_leaf;
            stack.push(StackEntry {
                node: id,
                idx: pos,
                len: node.keys.len(),
            });
            cur = if descend {
                Some(node.children.get(pos).copied().ok_or_else(|| {
                    StorageError::InvalidOperation(
                        "Child index out of bounds during seek".into(),
                    )
                })?)
            } else {
                None
            };
        }

        // Pop entries past the end of their node's keys.
        while stack.last().is_some_and(|e| e.idx >= e.len) {
            stack.pop();
        }
        let exhausted = stack.is_empty();

        Ok(Cursor {
            stack,
            tree,
            exhausted,
        })
    }

    /// Positions the cursor at the key `to` names, for iterating backward.
    ///
    /// Unlike `seek`, the stack may be sparse: levels where no key
    /// before the target exists are omitted. This is correct because
    /// `advance_back` only descends into children of nodes already
    /// on the stack; skipped levels simply mean the cursor pops
    /// further on underflow.
    pub(crate) async fn seek_back(
        tree: &'a BTree,
        root: NodeId,
        to: Seek<'_>,
    ) -> Result<Cursor<'a>> {
        let mut stack: SmallVec<[StackEntry; 8]> = SmallVec::new();

        let mut cur = Some(root);
        while let Some(id) = cur.take() {
            let node = tree.load_node(id).await?;
            let len = node.keys.len();
            cur = match to.locate(&node.keys, Dir::Reverse) {
                (pos, true) => {
                    stack.push(StackEntry {
                        node: id,
                        idx: pos,
                        len,
                    });
                    None
                }
                (pos, false) => {
                    if let Some(prev) = pos.checked_sub(1) {
                        stack.push(StackEntry {
                            node: id,
                            idx: prev,
                            len,
                        });
                    }
                    if node.is_leaf {
                        None
                    } else {
                        Some(node.children.get(pos).copied().ok_or_else(
                            || {
                                StorageError::InvalidOperation(
                                    "Child index out of bounds during \
                                     seek_back"
                                        .into(),
                                )
                            },
                        )?)
                    }
                }
            };
        }

        let exhausted = stack.is_empty();

        Ok(Cursor {
            stack,
            tree,
            exhausted,
        })
    }

    /// Yields the current entry and advances the cursor forward.
    ///
    /// Returns `Ok(None)` once the cursor is exhausted. The stepping
    /// logic is:
    ///  1. Pop any past-the-end stack entries (returned from an
    ///     exhausted subtree).
    ///  2. Yield `keys[idx]` from the top entry.
    ///  3. Increment `idx`. If the node is internal, descend into
    ///     `children[idx]` (the new, post-increment index) leftmost.
    pub(crate) async fn advance(
        &mut self,
    ) -> Result<Option<(Key, Arc<Value>)>> {
        if self.exhausted {
            Ok(None)
        } else {
            while self.stack.last().is_some_and(|e| e.idx >= e.len) {
                self.stack.pop();
            }

            match self.stack.last().copied() {
                None => {
                    self.exhausted = true;
                    Ok(None)
                }
                Some(e) => {
                    let node = self.tree.load_node(e.node).await?;
                    let key = node
                        .keys
                        .get(e.idx)
                        .ok_or_else(|| {
                            StorageError::InvalidOperation(
                                "Key index out of bounds in advance".into(),
                            )
                        })?
                        .clone();
                    let data = Arc::clone(node.values.get(e.idx).ok_or_else(
                        || {
                            StorageError::InvalidOperation(
                                "Value index out of bounds in advance".into(),
                            )
                        },
                    )?);

                    if let Some(top) = self.stack.last_mut() {
                        top.idx = e.idx + 1;
                    }

                    if !node.is_leaf {
                        let child =
                            node.children.get(e.idx + 1).copied().ok_or_else(
                                || {
                                    StorageError::InvalidOperation(
                                        "Child index out of bounds in advance"
                                            .into(),
                                    )
                                },
                            )?;
                        drop(node);
                        self.descend_leftmost(child).await?;
                    }

                    update_stats!(self.tree, |stats| {
                        stats.entries_read += 1;
                    });

                    Ok(Some((key, data)))
                }
            }
        }
    }

    /// Yields the current entry and advances the cursor backward.
    ///
    /// Mirror of `advance`. The stepping logic is:
    ///  1. Pop any underflowed stack entries (index wrapped past zero
    ///     after the previous step).
    ///  2. Yield `keys[idx]` from the top entry.
    ///  3. If the node is internal, descend into `children[idx]`
    ///     rightmost. Then decrement `idx` (or pop if it was `0`).
    ///     If the node is a leaf, just decrement (or pop).
    pub(crate) async fn advance_back(
        &mut self,
    ) -> Result<Option<(Key, Arc<Value>)>> {
        if self.exhausted {
            Ok(None)
        } else {
            while self.stack.last().is_some_and(|e| e.idx >= e.len) {
                self.stack.pop();
            }

            match self.stack.last().copied() {
                None => {
                    self.exhausted = true;
                    Ok(None)
                }
                Some(e) => {
                    let node = self.tree.load_node(e.node).await?;
                    let key = node
                        .keys
                        .get(e.idx)
                        .ok_or_else(|| {
                            StorageError::InvalidOperation(
                                "Key index out of bounds in advance_back"
                                    .into(),
                            )
                        })?
                        .clone();
                    let data = Arc::clone(node.values.get(e.idx).ok_or_else(
                        || {
                            StorageError::InvalidOperation(
                                "Value index out of bounds in advance_back"
                                    .into(),
                            )
                        },
                    )?);

                    // Decrement (or pop on underflow) BEFORE descending
                    // so the stack entry is correct when the subtree is
                    // later exhausted and we return to this level.
                    match e.idx.checked_sub(1) {
                        Some(prev) => {
                            if let Some(top) = self.stack.last_mut() {
                                top.idx = prev;
                            }
                        }
                        None => {
                            self.stack.pop();
                        }
                    }

                    if !node.is_leaf {
                        let child =
                            node.children.get(e.idx).copied().ok_or_else(
                                || {
                                    StorageError::InvalidOperation(
                                        "Child index out of bounds in \
                                     advance_back"
                                            .into(),
                                    )
                                },
                            )?;
                        drop(node);
                        self.descend_rightmost(child).await?;
                    }

                    update_stats!(self.tree, |stats| {
                        stats.entries_read += 1;
                    });

                    Ok(Some((key, data)))
                }
            }
        }
    }

    /// Pushes the leftmost path from `start` onto the stack.
    async fn descend_leftmost(&mut self, start: NodeId) -> Result<()> {
        let mut cur = Some(start);
        while let Some(id) = cur.take() {
            let node = self.tree.load_node(id).await?;
            let len = node.keys.len();
            self.stack.push(StackEntry {
                node: id,
                idx: 0,
                len,
            });
            cur = if node.is_leaf {
                None
            } else {
                Some(node.children.first().copied().ok_or_else(|| {
                    StorageError::InvalidOperation(
                        "Internal node has no children".into(),
                    )
                })?)
            };
        }
        Ok(())
    }

    /// Pushes the rightmost path from `start` onto the stack.
    async fn descend_rightmost(&mut self, start: NodeId) -> Result<()> {
        let mut cur = Some(start);
        while let Some(id) = cur.take() {
            let node = self.tree.load_node(id).await?;
            let len = node.keys.len();
            cur = match len.checked_sub(1) {
                None => None,
                Some(last) => {
                    self.stack.push(StackEntry {
                        node: id,
                        idx: last,
                        len,
                    });
                    if node.is_leaf {
                        None
                    } else {
                        Some(node.children.last().copied().ok_or_else(
                            || {
                                StorageError::InvalidOperation(
                                    "Internal node has no children".into(),
                                )
                            },
                        )?)
                    }
                }
            };
        }
        Ok(())
    }
}

/// Unfold state for cursor-based `collect` streams.
///
/// Every state of a stream that has not ended holds the pin that keeps its
/// nodes reachable; `Done` holds none, so an exhausted stream that is still
/// alive holds back no reclamation. When a scan runs out of entries, the
/// unfold ends and drops its state, which releases the pin the same way.
enum CollectState<'a, P> {
    NeedSeek(P),
    Scanning(Box<Cursor<'a>>, P),
    Done,
}

/// Private utilities for B-tree operations
impl BTree {
    /// Removes all keys matching `prefix` from the subtree rooted at the
    /// owned node `node_id`. Returns whether it removed any key.
    ///
    /// Every node it changes is owned by `ctx`: each boundary child is owned
    /// before the walk descends into it, and the merges and rebalancing own
    /// each node they change.
    ///
    /// # Algorithm (iterative explicit-stack DFS)
    ///
    /// Two stack-frame types mirror the "descend / return" phases of the
    /// conceptual recursion:
    ///
    /// **`Visit(nid)`** (descend phase):
    ///   Binary-search the node's keys to find the contiguous matching range
    ///   `keys[start..end]`. Three child categories follow from B-tree ordering:
    ///
    ///   - **Boundary left** `c[start]`: contains keys `< keys[start]`, some of
    ///     which may still match the prefix (e.g. prefix `[1]` with separator
    ///     `[1,"a"]`; child may hold `[1]` itself). Must descend.
    ///   - **Interior** `c[start+1..end]`: sandwiched between two matching
    ///     separators, so *every* key in these subtrees matches the prefix.
    ///     Retired wholesale via `ApplyCtx::retire_subtrees` in the `Fixup`;
    ///     no per-key work.
    ///   - **Boundary right** `c[end]`: contains keys `> keys[end-1]`, some of
    ///     which may still match. Must descend. Only exists when `n_match > 0`.
    ///
    ///   Owns both boundary children, then pushes
    ///   `[Fixup, Visit(right), Visit(left)]` so LIFO order processes left
    ///   first, right second, fixup last.
    ///
    /// **`Fixup { .. }`** (return phase):
    ///   Runs after both boundary children are clean. Removes the matching
    ///   separators from this node and merges the two boundary children (whose
    ///   separators were just removed, leaving them adjacent with no key between
    ///   them) via `merge_boundary_pair`, retires the interior children that
    ///   this unlinked, and then rebalances the merged child if it ended up
    ///   underfull.
    ///
    /// After its `Fixup`, a node's subtree is valid except along a chain from
    /// the node down: the node may be underfull, and when it has no keys, so
    /// may its one child, and so on. Rebalancing a keyless child fills it
    /// from a sibling, or merges it into one, but leaves its one child where
    /// it was, so the rebalancing continues down the chain; the keyless child
    /// gets one key more than the minimum, so that a merge below it cannot
    /// leave it short. A node with no keys to rebalance with leaves its chain
    /// to its parent, and the root's to `shrink_root_chain`.
    async fn remove_prefix_range(
        &self,
        ctx: &mut ApplyCtx,
        node_id: NodeId,
        prefix: &Key,
    ) -> Result<bool> {
        enum Step {
            Visit(NodeId),
            Fixup {
                id: NodeId,
                start: usize,
                end: usize,
                n_match: usize,
                left: NodeId,
                right: Option<NodeId>,
            },
        }

        let mut stack = vec![Step::Visit(node_id)];
        let mut removed = false;

        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(nid) => {
                    let (start, n_match, leaf) = {
                        let node = ctx.read(self, nid).await?;
                        let start = node
                            .keys
                            .binary_search(prefix)
                            .unwrap_or_else(|p| p);
                        let n_match = node
                            .keys
                            .iter()
                            .skip(start)
                            .take_while(|k| k.starts_with(prefix))
                            .count();
                        (start, n_match, node.is_leaf)
                    };
                    let end = start + n_match;

                    if leaf {
                        if n_match > 0 {
                            let n = ctx.modify(nid)?;
                            n.keys.drain(start..end);
                            n.values.drain(start..end);
                            removed = true;
                        }
                    } else {
                        let left = ctx.own_child(self, nid, start).await?;
                        let right = if n_match > 0 {
                            Some(ctx.own_child(self, nid, end).await?)
                        } else {
                            None
                        };

                        // LIFO: left visits first, then right, then fixup
                        stack.push(Step::Fixup {
                            id: nid,
                            start,
                            end,
                            n_match,
                            left,
                            right,
                        });
                        if let Some(rc) = right {
                            stack.push(Step::Visit(rc));
                        }
                        stack.push(Step::Visit(left));
                    }
                }
                Step::Fixup {
                    id,
                    start,
                    end,
                    n_match,
                    left,
                    right,
                } => {
                    if n_match > 0 {
                        // Every key in an interior child's subtree matches
                        // the prefix (they sit between two matching
                        // separators in this node), so these are retired
                        // whole without being read. Nothing has touched this
                        // node's children since the `Visit` that chose
                        // `start` and `end`, so they still lie between the
                        // boundary pair
                        let interior: ChildVec = ctx
                            .read_owned(id)?
                            .children
                            .iter()
                            .take(end)
                            .skip(start + 1)
                            .copied()
                            .collect();

                        // Matching separators and their interior children
                        // must be removed from this node. The two boundary
                        // children, stripped of matching keys by the visits
                        // above, are merged back together.
                        match right {
                            Some(rc) => {
                                self.merge_boundary_pair(
                                    ctx, id, start, end, left, rc,
                                )
                                .await?;
                            }
                            None => {
                                // `right` is `None` only when `n_match == 0`,
                                // which this branch doesn't reach. Defensive
                                // fallback: remove keys + interior children.
                                let n = ctx.modify(id)?;
                                n.keys.drain(start..end);
                                n.values.drain(start..end);
                                if end > start + 1 {
                                    n.children.drain((start + 1)..end);
                                }
                            }
                        }

                        // The merge above unlinked them, which is what
                        // `retire_subtrees` asks of its caller
                        ctx.retire_subtrees(interior);

                        removed = true;
                    }

                    // The merged (or sole boundary) child at `start` heads a
                    // chain that may be underfull after losing its prefix
                    // matching keys. Fix it now, down to the first node that
                    // keeps a key, so the invariant holds when our caller
                    // inspects us.
                    let min = self.min_degree - 1;
                    let mut at = ctx
                        .read(self, id)
                        .await?
                        .children
                        .get(start)
                        .map(|&c| (id, c));

                    while let Some((p, c)) = at.take() {
                        let pn = ctx.read(self, p).await?;
                        let cn = ctx.read(self, c).await?;
                        // A keyless child has one child, which stays a child
                        // of `c` unless `c` merges into `sib`. Fixing that
                        // one may merge it, taking a key from its parent,
                        // so `c` gets one more than the minimum first
                        let next = cn
                            .keys
                            .is_empty()
                            .then(|| cn.children.first().copied())
                            .flatten();
                        let want = min + usize::from(next.is_some());
                        if cn.keys.len() < want && !pn.keys.is_empty() {
                            let i = pn
                                .children
                                .iter()
                                .position(|&x| x == c)
                                .ok_or_else(|| {
                                    StorageError::InvalidOperation(
                                        "Underfull child missing".into(),
                                    )
                                })?;
                            let need = want - cn.keys.len();
                            drop(pn);
                            drop(cn);

                            // The node that holds the entries of `c` now,
                            // `c` itself or the sibling it merged into, also
                            // holds its one child
                            let s = self
                                .fix_underfull_node(ctx, p, i, need)
                                .await?;
                            at = next.map(|g| (s, g));
                        }
                    }
                }
            }
        }

        Ok(removed)
    }

    /// Merges two boundary children after prefix-range removal from their parent.
    ///
    /// When a contiguous range of separators `keys[start..end]` is removed from
    /// an internal node, the boundary children `c[start]` and `c[end]` become
    /// adjacent with no separator between them; that violates the B-tree
    /// invariant (N+1 children for N keys). This function restores it.
    ///
    /// The parent and both boundary children must be owned by `ctx`.
    ///
    /// **Leaf case**: direct concatenation (or median split on overflow).
    ///
    /// **Internal case**: delegates to `merge_inner_boundary`, which descends
    /// along the inner boundary (left's rightmost child, right's leftmost child)
    /// to the leaf level, concatenates there, then absorbs each right node into
    /// its left counterpart on the way back up. At each internal level, right's
    /// first key provides the separator; passthroughs (0 keys, 1 child left
    /// after prefix removal) contribute nothing and are simply discarded.
    /// If any level overflows, it is split and the extra child propagated up.
    async fn merge_boundary_pair(
        &self,
        ctx: &mut ApplyCtx,
        parent_id: NodeId,
        start: usize,
        end: usize,
        left_id: NodeId,
        right_id: NodeId,
    ) -> Result<()> {
        let max = 2 * self.min_degree - 1;
        let (leaf, len) = {
            let l = ctx.read(self, left_id).await?;
            (l.is_leaf, l.keys.len())
        };

        if !leaf {
            // Internal nodes cannot be concatenated directly: N keys on
            // each side give (N+1)+(N+1) children for only 2N keys,
            // violating the B-tree invariant.  Instead, descend to the
            // inner boundary (left's rightmost child, right's leftmost
            // child) until reaching leaves, merge there, then absorb
            // right into left at each level going back up.
            let pending =
                self.merge_inner_boundary(ctx, left_id, right_id).await?;

            let p = ctx.modify(parent_id)?;
            p.keys.drain(start..end);
            p.values.drain(start..end);
            p.children.drain((start + 1)..=end);
            if let Some((sk, sv, nr)) = pending {
                p.keys.insert(start, sk);
                p.values.insert(start, sv);
                p.children.insert(start + 1, nr);
            }

            Ok(())
        } else if len + ctx.read(self, right_id).await?.keys.len() <= max {
            // Leaves: direct concatenation.
            let r = ctx.remove(self, right_id).await?;
            let l = ctx.modify(left_id)?;
            l.keys.extend(r.keys);
            l.values.extend(r.values);

            let p = ctx.modify(parent_id)?;
            p.keys.drain(start..end);
            p.values.drain(start..end);
            p.children.drain((start + 1)..=end);

            Ok(())
        } else {
            // Leaves that overflow: left takes the entries of both and
            // splits at the median, and right takes the upper half.
            let r = ctx.modify(right_id)?;
            let (rk, rv) = (mem::take(&mut r.keys), mem::take(&mut r.values));
            let l = ctx.modify(left_id)?;
            l.keys.extend(rk);
            l.values.extend(rv);
            let (sep_key, sep_val, half) = l.split()?;
            *ctx.modify(right_id)? = half;

            let p = ctx.modify(parent_id)?;
            p.keys.drain(start..end);
            p.values.drain(start..end);
            if end > start + 1 {
                p.children.drain((start + 1)..end);
            }
            p.keys.insert(start, sep_key);
            p.values.insert(start, sep_val);

            Ok(())
        }
    }

    /// Merges two internal boundary nodes by descending their inner
    /// boundary (left's rightmost child, right's leftmost child) to
    /// the leaf level, concatenating there, then absorbing each right
    /// node into its left counterpart on the way back up.
    ///
    /// At each internal level the right node's first key serves as the
    /// separator between the two children sets; passthroughs (0 keys,
    /// 1 child) contribute nothing and are simply discarded.
    ///
    /// Both nodes must be owned by `ctx`. Each left node below them is
    /// owned on the way down, since it absorbs its right counterpart; each
    /// right node below them is only read, and is discarded once absorbed.
    ///
    /// Returns `Some(sep, val, new_right)` if the top-level result
    /// overflowed and was split; `None` if everything fit into `left`.
    async fn merge_inner_boundary(
        &self,
        ctx: &mut ApplyCtx,
        left_id: NodeId,
        right_id: NodeId,
    ) -> Result<Option<(Key, Arc<Value>, NodeId)>> {
        let max = 2 * self.min_degree - 1;

        // Collect the descent spine: (left, right) at each internal level.
        let mut spine: Vec<(NodeId, NodeId)> = Vec::new();
        let mut cur_l = Some(left_id);
        let mut cur_r = Some(right_id);
        let mut leaf_pair = None;

        while let (Some(lid), Some(rid)) = (cur_l.take(), cur_r.take()) {
            let (leaf, last) = {
                let ln = ctx.read(self, lid).await?;
                (ln.is_leaf, ln.children.len().saturating_sub(1))
            };
            if leaf {
                leaf_pair = Some((lid, rid));
            } else {
                cur_r = ctx.read(self, rid).await?.children.first().copied();
                cur_l = Some(ctx.own_child(self, lid, last).await?);
                spine.push((lid, rid));
            }
        }

        let (ll, rl) = leaf_pair.ok_or_else(|| {
            StorageError::InvalidOperation(
                "Inner boundary descent found no leaves".into(),
            )
        })?;

        // Leaf level: left absorbs right.
        let r = ctx.remove(self, rl).await?;
        let l = ctx.modify(ll)?;
        l.keys.extend(r.keys);
        l.values.extend(r.values);
        let over = l.keys.len() > max;

        // Split the merged leaf if it overflowed.
        let mut pending: Option<(Key, Arc<Value>, NodeId)> = if over {
            Some(self.split_node(ctx, ll).await?)
        } else {
            None
        };

        // Walk back up the spine, absorbing right into left at each
        // level.  Right's first child was merged at the level below,
        // so its first key becomes the separator between the two
        // children sets; the remaining keys and children are appended.
        while let Some((lid, rid)) = spine.pop() {
            let r = ctx.remove(self, rid).await?;

            let absorb = if r.keys.is_empty() {
                None
            } else {
                let Node {
                    mut keys,
                    mut values,
                    mut children,
                    ..
                } = r;
                let sk = keys.remove(0);
                let sv = values.remove(0);
                if !children.is_empty() {
                    children.remove(0);
                }
                Some((sk, sv, keys, values, children))
            };

            let l = ctx.modify(lid)?;
            if let Some((pk, pv, pc)) = pending.take() {
                l.keys.push(pk);
                l.values.push(pv);
                l.children.push(pc);
            }
            if let Some((sk, sv, rk, rv, rc)) = absorb {
                l.keys.push(sk);
                l.values.push(sv);
                l.keys.extend(rk);
                l.values.extend(rv);
                l.children.extend(rc);
            }
            let over = l.keys.len() > max;

            pending = if over {
                Some(self.split_node(ctx, lid).await?)
            } else {
                None
            };
        }

        Ok(pending)
    }

    /// Repeatedly promotes single-child empty root until the root has keys
    /// or the tree is empty. Each collapsed root is discarded through `ctx`.
    ///
    /// This loops, rather than promoting one level, because
    /// `remove_prefix_range` can leave multiple levels of empty
    /// passthrough roots when a large prefix range spans the full width of
    /// several tree levels.
    async fn shrink_root_chain(
        &self,
        ctx: &mut ApplyCtx,
        root: NodeId,
    ) -> Result<Option<NodeId>> {
        let mut flow = ControlFlow::Continue(root);

        while let ControlFlow::Continue(cur) = flow {
            let (empty, leaf, child) = {
                let node = ctx.read(self, cur).await?;
                (
                    node.keys.is_empty(),
                    node.is_leaf,
                    node.children.first().copied(),
                )
            };
            flow = match (empty, leaf, child) {
                (true, true, _) => {
                    ctx.discard(cur);
                    update_stats!(self, |stats| {
                        stats.height = 0;
                    });
                    ControlFlow::Break(None)
                }
                (true, false, Some(child)) => {
                    ctx.discard(cur);
                    update_stats!(self, |stats| {
                        stats.height = stats.height.saturating_sub(1);
                    });
                    ControlFlow::Continue(child)
                }
                _ => ControlFlow::Break(Some(cur)),
            };
        }

        match flow {
            ControlFlow::Break(result) => Ok(result),
            ControlFlow::Continue(_) => unreachable!(),
        }
    }

    /// Advances the cursor, skipping entries outside `scan` bounds,
    /// and returns the next in-bounds entry. `None` signals exhaustion
    /// or early termination.
    async fn scan_advance(
        cursor: &mut Cursor<'_>,
        scan: &Scan,
    ) -> Option<Result<(Key, Value)>> {
        let mut found = None;
        let mut again = Some(());

        while let Some(()) = again.take() {
            let entry = match scan.dir() {
                Dir::Forward => cursor.advance().await,
                Dir::Reverse => cursor.advance_back().await,
            };
            match entry {
                Err(e) => found = Some(Err(e)),
                Ok(None) => {}
                Ok(Some((key, data))) => {
                    // The far bound is the end bound going forward and the
                    // start bound going in reverse. Past it the scan is
                    // over, while a key outside the near bound is only
                    // skipped and the scan goes on
                    let past = match scan.dir() {
                        Dir::Forward => match scan.bounds().end() {
                            Bound::Unbounded => false,
                            Bound::Included(hi) => key > *hi,
                            Bound::Excluded(hi) => key >= *hi,
                        },
                        Dir::Reverse => match scan.bounds().start() {
                            Bound::Unbounded => false,
                            Bound::Included(lo) => key < *lo,
                            Bound::Excluded(lo) => key <= *lo,
                        },
                    };

                    if past {
                        // early termination
                    } else if !scan.bounds().contains(&key) {
                        again = Some(());
                    } else {
                        found = Some(Ok((key, Arc::unwrap_or_clone(data))));
                    }
                }
            }
        }

        found
    }

    /// Finds the leftmost (smallest) entry in the subtree, returning its key
    /// and value, by descending the left spine of the tree.
    async fn find_leftmost_entry(
        &self,
        node_id: NodeId,
    ) -> Result<Option<(Key, Arc<Value>)>> {
        let mut cur = Some(node_id);
        let mut out = None;

        while let Some(id) = cur.take() {
            let node = self.load_node(id).await?;

            match node.children.first() {
                Some(&c) if !node.is_leaf => cur = Some(c),
                _ => {
                    out = node
                        .keys
                        .first()
                        .cloned()
                        .zip(node.values.first().cloned());
                }
            }
        }

        Ok(out)
    }

    /// Finds the successor entry (key + data) strictly greater than `target`.
    ///
    /// Descends towards `target`, remembering the deepest candidate key in an
    /// ancestor to fall back on if the subtree has no successor.
    async fn find_successor_entry(
        &self,
        node_id: NodeId,
        target: &Key,
    ) -> Result<Option<(Key, Arc<Value>)>> {
        let mut cur = Some(node_id);
        let mut tgt = Some(target);
        let mut fb = None;
        let mut out = None;

        while let Some(id) = cur.take() {
            let node = self.load_node(id).await?;

            let at = |i: usize| {
                node.keys.get(i).cloned().zip(node.values.get(i).cloned())
            };

            match tgt {
                None => match node.children.first() {
                    Some(&c) if !node.is_leaf => cur = Some(c),
                    _ => out = at(0),
                },
                Some(t) => {
                    let res = node.keys.binary_search(t);

                    match (node.is_leaf, res) {
                        (true, Ok(p)) => out = at(p + 1),
                        (true, Err(p)) => out = at(p),
                        (false, _) => {
                            let p = match res {
                                Ok(p) => p + 1,
                                Err(p) => p,
                            };
                            tgt = tgt.filter(|_| res.is_err());
                            fb = at(p).or(fb.take());

                            match node.children.get(p) {
                                Some(&c) => cur = Some(c),
                                None => out = at(p),
                            }
                        }
                    }
                }
            }
        }

        Ok(out.or(fb))
    }

    /// Finds the predecessor entry (key + data) strictly less than `target`.
    ///
    /// Mirror of `find_successor_entry`. Descends towards `target`,
    /// remembering the deepest candidate key to the left of the search
    /// position to fall back on if the subtree has no predecessor.
    async fn find_predecessor_entry(
        &self,
        node_id: NodeId,
        target: &Key,
    ) -> Result<Option<(Key, Arc<Value>)>> {
        let mut cur = Some(node_id);
        let mut tgt = Some(target);
        let mut fb = None;
        let mut out = None;

        while let Some(id) = cur.take() {
            let node = self.load_node(id).await?;

            let at = |i: usize| {
                node.keys.get(i).cloned().zip(node.values.get(i).cloned())
            };

            match tgt {
                None => match node.children.last() {
                    Some(&c) if !node.is_leaf => cur = Some(c),
                    _ => {
                        out = node.keys.len().checked_sub(1).and_then(at);
                    }
                },
                Some(t) => {
                    let res = node.keys.binary_search(t);

                    match (node.is_leaf, res) {
                        (true, Ok(p) | Err(p)) => {
                            out = p.checked_sub(1).and_then(at);
                        }
                        (false, _) => {
                            let p = match res {
                                Ok(p) | Err(p) => p,
                            };
                            tgt = tgt.filter(|_| res.is_err());
                            fb = p.checked_sub(1).and_then(at).or(fb.take());

                            match node.children.get(p) {
                                Some(&c) => cur = Some(c),
                                None => {
                                    out = p.checked_sub(1).and_then(at);
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(out.or(fb))
    }

    /// Finds and returns a node by its ID from the in-memory cache.
    ///
    /// This is an internal helper method used by tree traversal operations.
    /// It looks up the node in the in-memory `HashMap` and clones it.
    ///
    /// For cache-aware loading that supports disk persistence,
    /// use `load_node()` instead.
    async fn find_node(&self, id: NodeId) -> Result<Arc<Node>> {
        self.load_node(id).await
    }

    /// Splits the owned node `id` in place with `Node::split`; `id` keeps the
    /// left half and the right half goes to a new owned node. Returns
    /// `(median_key, median_value, right_node_id)`, for the caller to put
    /// into the parent.
    ///
    /// The kill path splits with this, since the node it splits is not
    /// always a child of a node with room for the median; the insert path
    /// splits with `split_child`.
    async fn split_node(
        &self,
        ctx: &mut ApplyCtx,
        id: NodeId,
    ) -> Result<(Key, Arc<Value>, NodeId)> {
        let (k, v, right) = ctx.modify(id)?.split()?;
        let rid = ctx.create(self, right).await?;

        update_stats!(self, |stats| {
            stats.splits += 1;
        });

        Ok((k, v, rid))
    }

    /// Splits the full node `child`, the child at `idx` of the owned node
    /// `parent`, with `Node::split`. The median entry moves into `parent` at
    /// `idx` and the new right half becomes its child at `idx + 1`. The
    /// caller owns `child` already, since it had to read its key count to
    /// know that it is full.
    ///
    /// Fails, changing nothing, when either node is not owned, when `parent`
    /// does not hold `child` at `idx`, or when `parent` is full and so has
    /// no room for the median.
    async fn split_child(
        &self,
        ctx: &mut ApplyCtx,
        parent: NodeId,
        idx: usize,
        child: NodeId,
    ) -> Result<()> {
        let max = 2 * self.min_degree - 1;
        let p = ctx.read_owned(parent)?;

        if p.children.get(idx) != Some(&child) {
            Err(StorageError::InvalidOperation(format!(
                "{child} is not the child at index {idx} of {parent}"
            )))
        } else if p.keys.len() >= max {
            Err(StorageError::InvalidOperation(format!(
                "{parent} is full, so the median of {child} has nowhere to go"
            )))
        } else {
            Ok(())
        }?;

        let (k, v, right) = ctx.modify(child)?.split()?;
        let rid = ctx.create(self, right).await?;

        // `idx` indexes a child of `parent`, so it is at most its key count
        // and `idx + 1` at most its child count; neither insert can panic
        let p = ctx.modify(parent)?;
        p.keys.insert(idx, k);
        p.values.insert(idx, v);
        p.children.insert(idx + 1, rid);

        update_stats!(self, |stats| {
            stats.splits += 1;
        });

        Ok(())
    }

    /// Merges two underfull sibling nodes into one node.
    ///
    /// This operation is the inverse of `split_node()` and is used when nodes
    /// become underfull (fewer than `min_degree - 1` keys). The merge combines:
    /// - All keys from the left node
    /// - The separator key (and its value) from the parent
    /// - All keys from the right node
    ///
    /// After merging, the right node is discarded through `ctx` and the left
    /// node contains all combined keys and values. The left node must be
    /// owned by `ctx`; the right one need not be, since it is only read.
    ///
    /// # Design Note: B-tree vs B+-tree Semantics
    ///
    /// Following **B-tree semantics**, the separator value from the parent is
    /// included in the merge. This is necessary because internal nodes contain
    /// data in B-trees (unlike B+-trees where internal nodes only contain keys).
    ///
    /// The caller is responsible for:
    /// 1. Removing the separator key from the parent
    /// 2. Updating the parent's child pointer to reference only the merged node
    ///
    /// # B-tree Merge Example
    ///
    /// Before merge:
    /// ```text
    /// Parent: [..., 30, ...]
    ///             /  \
    /// Left:   [10, 20]
    /// Right:  [40, 50]
    /// ```
    ///
    /// After merge (left node):
    /// ```text
    /// Merged: [10, 20, 30, 40, 50]
    /// ```
    ///
    /// Merges into the left node; the right node is discarded. The caller
    /// must remove the separator from the parent and update its child pointer.
    async fn merge_nodes(
        &self,
        ctx: &mut ApplyCtx,
        left_id: NodeId,
        sep_key: Key,
        sep_val: Arc<Value>,
        right_id: NodeId,
    ) -> Result<()> {
        // Verify they're compatible (both leaf or both internal) before the
        // right one is discarded
        let right_leaf = ctx.read(self, right_id).await?.is_leaf;

        if ctx.read_owned(left_id)?.is_leaf != right_leaf {
            Err(StorageError::InvalidOperation(
                "Cannot merge leaf and internal nodes".to_string(),
            ))
        } else {
            let right = ctx.remove(self, right_id).await?;
            let left = ctx.modify(left_id)?;

            // Combine: left + separator + right
            left.keys.push(sep_key);
            left.keys.extend(right.keys);

            left.values.push(sep_val);
            left.values.extend(right.values);

            // For internal nodes, merge children
            if !left.is_leaf {
                left.children.extend(right.children);
            }

            // Update statistics
            update_stats!(self, |stats| {
                stats.merges += 1;
            });

            Ok(())
        }
    }

    /// Searches for `key` in the subtree rooted at `node_id`, descending one
    /// node at a time.
    ///
    /// Returns the `Arc<Value>` stored in the node, so finding a key does
    /// not clone its value.
    ///
    /// # Algorithm
    ///
    /// Binary searches each node on the path for the key position:
    /// - If exact match found (`Ok(pos)`): return the value at that position
    /// - If not found (`Err(pos)`) and leaf node: the key does not exist,
    ///   return `None`
    /// - If not found (`Err(pos)`) and internal node: descend into the child
    ///   at `pos`
    ///
    /// The `Err(pos)` from `binary_search` indicates where the key would be
    /// inserted, which corresponds to the correct child pointer to follow.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let result = btree.search_from_node(root_id, &key).await?;
    /// ```
    pub(crate) async fn search_from_node(
        &self,
        node_id: NodeId,
        key: &Key,
    ) -> Result<Option<Arc<Value>>> {
        let mut cur = Some(node_id);
        let mut out = None;

        while let Some(id) = cur.take() {
            let node = self.load_node(id).await?;

            match node.keys.binary_search(key) {
                Ok(pos) => {
                    let value = node.values.get(pos).ok_or_else(|| {
                        StorageError::InvalidOperation(format!(
                            "Value index {} out of bounds (len {})",
                            pos,
                            node.values.len()
                        ))
                    })?;
                    out = Some(Arc::clone(value));
                }
                Err(_) if node.is_leaf => {}
                Err(pos) => {
                    cur = Some(*node.children.get(pos).ok_or_else(|| {
                        StorageError::InvalidOperation(format!(
                            "Child index {} out of bounds (len {})",
                            pos,
                            node.children.len()
                        ))
                    })?);
                }
            }
        }

        Ok(out)
    }

    /// Inserts the entry at `key`, or replaces its value when it exists, in
    /// the tree rooted at `root`. No other entry is looked up, created,
    /// modified or removed.
    ///
    /// Every node on the path to `key` is owned by `ctx`, shadowing the ones
    /// it does not own yet, so the tree at `root` is never modified. Returns
    /// the root of the new tree: the owned copy of `root`, or a new root
    /// above it when the root was full and had to split.
    async fn set_at_node(
        &self,
        ctx: &mut ApplyCtx,
        root: NodeId,
        key: &Key,
        value: Value,
    ) -> Result<NodeId> {
        let max = 2 * self.min_degree - 1;
        let r = ctx.own_root(self, root).await?;
        let full = ctx.read(self, r).await?.keys.len() >= max;

        let new_root = if full {
            // The root is full, so a new root takes it as its only child and
            // splits it, and the tree grows by one level
            let node = Node {
                children: smallvec::smallvec![r],
                ..Node::new_internal()
            };
            let nr = ctx.create(self, node).await?;
            self.split_child(ctx, nr, 0, r).await?;

            update_stats!(self, |stats| {
                stats.height += 1;
            });

            nr
        } else {
            r
        };

        // The descent owns each child before stepping into it, shadowing it
        // when `ctx` does not own it yet, and splits a full child before
        // stepping into it, so every node it reaches is owned and not full.
        // It stops at whichever node already holds `key`, leaf or internal:
        // stepping past a key an internal node holds would insert `value`
        // into a leaf below it and leave the tree with two entries for
        // `key`, the leaf's, which `collect` yields, and the internal
        // node's, which `get` finds first and so still reports the old value
        let mut cur = Some(new_root);
        let mut at = None;

        while let Some(id) = cur.take() {
            let node = ctx.read_owned(id)?;

            match node.keys.binary_search(key) {
                Ok(pos) => at = Some((id, Ok(pos))),
                Err(pos) if node.is_leaf => at = Some((id, Err(pos))),
                Err(pos) => {
                    let c = ctx.own_child(self, id, pos).await?;
                    let full = ctx.read(self, c).await?.keys.len() >= max;

                    cur = Some(
                        if full {
                            // The median moves up into this node, which is
                            // searched again to find `key` there or the half
                            // below it that holds `key`
                            self.split_child(ctx, id, pos, c).await?;
                            id
                        } else {
                            c
                        },
                    );
                }
            }
        }

        let (id, res) = at.ok_or_else(|| {
            StorageError::InvalidOperation("No node reached".to_string())
        })?;

        let node = ctx.modify(id)?;

        match res {
            Ok(pos) => {
                let len = node.values.len();
                *node.values.get_mut(pos).ok_or_else(|| {
                    StorageError::InvalidOperation(format!(
                        "Value index {} out of bounds for mutation (len {})",
                        pos, len
                    ))
                })? = Arc::new(value);
            }
            Err(pos) => {
                node.keys.insert(pos, key.clone());
                node.values.insert(pos, Arc::new(value));
            }
        }

        Ok(new_root)
    }

    /// Gives the child at `child_idx` of `parent_id` the `need` keys it
    /// lacks: it borrows them all from one sibling that can spare them, the
    /// left one first, or else merges with a sibling, the left one first. A
    /// kill can leave a child any number of keys short, so one borrow at a
    /// time is not enough.
    ///
    /// A merge only happens when the sibling holds fewer than `min + need`
    /// keys, and the caller never asks for more than `min + 1` keys in all,
    /// so the merged node holds at most `2 * min_degree - 1` keys and never
    /// has to split. `need` is at least `1`, since the caller asks only for
    /// a child that holds fewer keys than it wants.
    ///
    /// The parent must be owned by `ctx`; the child, and the sibling it
    /// borrows from or merges into, are owned before they change.
    ///
    /// Returns the `NodeId` of the owned node that holds the child's entries
    /// afterwards: the child's own, or its left sibling's when the child
    /// merged into it.
    async fn fix_underfull_node(
        &self,
        ctx: &mut ApplyCtx,
        parent_id: NodeId,
        child_idx: usize,
        need: usize,
    ) -> Result<NodeId> {
        let min = self.min_degree - 1;
        let err = |i| {
            StorageError::InvalidOperation(format!("Index {} out of bounds", i))
        };

        let (left, right) = {
            let p = ctx.read_owned(parent_id)?;
            (
                child_idx
                    .checked_sub(1)
                    .and_then(|i| p.children.get(i).copied()),
                p.children.get(child_idx + 1).copied(),
            )
        };

        let spares = async |s: NodeId| -> Result<bool> {
            ctx.read(self, s).await.map(|n| n.keys.len() >= min + need)
        };
        let src = match (left, right) {
            (Some(l), _) if spares(l).await? => Some(BorrowDir::Left),
            (_, Some(r)) if spares(r).await? => Some(BorrowDir::Right),
            _ => None,
        };

        match src {
            Some(dir) => {
                self.borrow_from_sibling(ctx, parent_id, child_idx, dir, need)
                    .await?;
                ctx.own_child(self, parent_id, child_idx).await
            }
            None => {
                // The child merges into its left sibling, or its right
                // sibling into it, through the separator between them
                let sep_idx = match left {
                    Some(_) => Ok(child_idx - 1),
                    None => right
                        .map(|_| child_idx)
                        .ok_or_else(|| err(child_idx + 1)),
                }?;
                let (sep_key, sep_val, right_id) = {
                    let p = ctx.read_owned(parent_id)?;
                    (
                        p.keys
                            .get(sep_idx)
                            .ok_or_else(|| err(sep_idx))?
                            .clone(),
                        Arc::clone(
                            p.values
                                .get(sep_idx)
                                .ok_or_else(|| err(sep_idx))?,
                        ),
                        *p.children
                            .get(sep_idx + 1)
                            .ok_or_else(|| err(sep_idx + 1))?,
                    )
                };
                let left_id = ctx.own_child(self, parent_id, sep_idx).await?;

                self.merge_nodes(ctx, left_id, sep_key, sep_val, right_id)
                    .await?;

                // The separator and the pointer to the node that merged
                // away leave the parent, which this can leave underfull,
                // and with no keys at all when it is the root; the `Fixup`
                // above rebalances it on the way up, and
                // `shrink_root_chain` collapses a keyless root
                let p = ctx.modify(parent_id)?;
                p.keys.remove(sep_idx);
                p.values.remove(sep_idx);
                p.children.remove(sep_idx + 1);

                Ok(left_id)
            }
        }
    }

    /// Moves `n` keys from a sibling into the child at `child_idx` through
    /// their separator: the separator and the `n - 1` keys nearest the child
    /// go into it, along with the sibling's `n` children nearest it, and the
    /// next key of the sibling becomes the separator.
    ///
    /// The parent must be owned by `ctx`; the child and the sibling, which
    /// both change, are owned here.
    async fn borrow_from_sibling(
        &self,
        ctx: &mut ApplyCtx,
        parent_id: NodeId,
        child_idx: usize,
        dir: BorrowDir,
        n: usize,
    ) -> Result<()> {
        /// What a sibling lent: the keys, values and children nearest the
        /// child, and the key and value that take their place as the
        /// separator between the two.
        struct Taken {
            sep_key: Key,
            sep_val: Arc<Value>,
            keys: KeyVec,
            vals: ValueVec,
            kids: ChildVec,
        }

        let err = |i| {
            StorageError::InvalidOperation(format!("Index {} out of bounds", i))
        };

        let (sep_idx, sib_idx) = match dir {
            BorrowDir::Left => (child_idx - 1, child_idx - 1),
            BorrowDir::Right => (child_idx, child_idx + 1),
        };
        let child_id = ctx.own_child(self, parent_id, child_idx).await?;
        let sib_id = ctx.own_child(self, parent_id, sib_idx).await?;

        // Read the separator from the parent
        let (sep_key, sep_val) = {
            let p = ctx.read_owned(parent_id)?;
            (
                p.keys.get(sep_idx).ok_or_else(|| err(sep_idx))?.clone(),
                Arc::clone(p.values.get(sep_idx).ok_or_else(|| err(sep_idx))?),
            )
        };

        // Take the `n` keys nearest the child from the sibling, the farthest
        // of which becomes the separator, and its `n` nearest children
        let taken = {
            let sib = ctx.modify(sib_id)?;
            let short = || {
                StorageError::InvalidOperation(format!(
                    "Sibling cannot lend {} keys",
                    n
                ))
            };
            let at = sib
                .keys
                .len()
                .checked_sub(n)
                .filter(|_| n > 0)
                .ok_or_else(short)?;
            let leaf = sib.is_leaf;

            match dir {
                BorrowDir::Left => {
                    let keys: KeyVec = sib.keys.drain(at + 1..).collect();
                    let vals: ValueVec = sib.values.drain(at + 1..).collect();
                    let kids: ChildVec = if leaf {
                        ChildVec::new()
                    } else {
                        sib.children.drain(at + 1..).collect()
                    };

                    Taken {
                        sep_key: sib.keys.pop().ok_or_else(short)?,
                        sep_val: sib.values.pop().ok_or_else(short)?,
                        keys,
                        vals,
                        kids,
                    }
                }
                BorrowDir::Right => {
                    let mut keys: KeyVec = sib.keys.drain(..n).collect();
                    let mut vals: ValueVec = sib.values.drain(..n).collect();
                    let kids: ChildVec = if leaf {
                        ChildVec::new()
                    } else {
                        sib.children.drain(..n).collect()
                    };

                    Taken {
                        sep_key: keys.pop().ok_or_else(short)?,
                        sep_val: vals.pop().ok_or_else(short)?,
                        keys,
                        vals,
                        kids,
                    }
                }
            }
        };

        // The separator and the taken keys go in on the sibling's side of
        // the child, in order, and so do the taken children
        let child = ctx.modify(child_id)?;
        match dir {
            BorrowDir::Left => {
                child
                    .keys
                    .insert_many(0, taken.keys.into_iter().chain([sep_key]));
                child
                    .values
                    .insert_many(0, taken.vals.into_iter().chain([sep_val]));
                child.children.insert_many(0, taken.kids);
            }
            BorrowDir::Right => {
                child.keys.push(sep_key);
                child.keys.extend(taken.keys);
                child.values.push(sep_val);
                child.values.extend(taken.vals);
                child.children.extend(taken.kids);
            }
        }

        // Update separator in parent
        let p = ctx.modify(parent_id)?;
        *p.keys.get_mut(sep_idx).ok_or_else(|| err(sep_idx))? = taken.sep_key;
        *p.values.get_mut(sep_idx).ok_or_else(|| err(sep_idx))? = taken.sep_val;
        Ok(())
    }
}
