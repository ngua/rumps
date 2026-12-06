## Why

Two independent problems exist in the storage engine, and their ordering matters:

1. **Write amplification**: the current B-tree performs O(height) node modifications per key write. Any future COW scheme would turn these into O(height) node *allocations* per write; for write-heavy transactions the cumulative cost is significant.

2. **Concurrency unsafety**: the B-tree mutates shared nodes in-place via `DashMap` + `Arc::make_mut`, so two commits touching the same global race on structural modifications (splits, merges), root updates, and flush. The `Snapshot` struct exists as a stub (`roots: HashMap<Name, NodeId>`, always empty) but is never wired up. True snapshot isolation requires each transaction to operate on its own B-tree root snapshot, with copy-on-write node creation and conflict reconciliation at commit time.

Solving concurrency first (COW B-tree, then Bε-tree) would mean rewriting all tree traversal and mutation code for COW semantics, then throwing most of it away when the Bε-tree replaces direct top-down insertion with buffered writes. Instead, we do the Bε-tree rewrite first (Phase A), then layer COW and MVCC on top (Phase B). This way the COW conversion targets the final node structure and write path, not an intermediate one.

## What Changes

### Phase A: Bε-tree (Write-Optimized B-tree)

- **Internal-node message buffers**: each internal `Node` gains a sorted buffer of pending write operations (`Set`, `Delete`, `DeleteSubtree`)
- **Lazy write propagation**: writes insert a message into the root buffer instead of walking to the leaf; messages cascade downward when buffers fill
- **Read-path message resolution**: reads and range scans resolve pending messages at each level on the path from root to leaf
- **Node layout change**: the `Node` struct gains a `buffer` field; serialization and page layout are updated to include the buffer; leaf nodes do not carry buffers
- **Write path replacement**: `set_at_node`, `insert_non_full`, `insert_non_full_with_data` are replaced by buffer insertion + flush cascade; direct top-down leaf insertion is removed
- **Kill path replacement**: `kill_internal` / `remove_prefix_range` are replaced by `DeleteSubtree` message buffering + cascade
- **Split/merge updates**: node splits partition the buffer between the two halves; merges combine buffers

### Phase B: COW MVCC

- **COW node operations**: all node modifications (buffer insertions, flush cascades, splits, merges, leaf applications) produce new `NodeId`s instead of mutating existing nodes; unmodified subtrees are shared via `Arc`
- **`NodeCache` changes**: `modify`/`try_modify` (which do in-place `Arc::make_mut`) are replaced by clone-and-insert (allocate new `NodeId`, insert new node, leave old node intact for concurrent readers)
- **Snapshot wiring**: `Snapshot.roots` is populated at transaction start with the current root mapping; reads go through the snapshot root, not the live root
- **Per-transaction root tracking**: each transaction maintains its own root `NodeId` per global, updated as COW operations return new roots
- **Commit path restructuring**: the commit path applies writes directly against the private root chain rather than going through `Database::set_with_txn()` / `kill_with_txn()`; WAL records are written and synced *before* the atomic root swap to ensure crash-recovery correctness
- **Batched atomic root swap**: at commit, all modified globals' roots are swapped in a single `Database::roots` write-lock acquisition, with CAS semantics per entry; write-write conflicts on overlapping keys abort (or retry per `ConflictStrategy`)
- **Concurrent flush safety**: flush is scoped to the committing transaction's COW nodes via a per-transaction dirty node set, not the global `DirtyPageTracker`
- **Garbage collection**: old node versions unreachable by any active snapshot are reclaimed (epoch-based); diff-walk stops at shared `NodeId`s for O(height) common-case GC

## Capabilities

### New Capabilities

- `buffered-writes` (Phase A): internal-node message buffers with lazy flush cascade; replaces direct top-down B-tree insertion and deletion
- `cow-btree` (Phase B): copy-on-write Bε-tree node operations; all mutations produce new node trees without mutating existing nodes
- `snapshot-isolation` (Phase B): wiring the `Snapshot` struct so transactions read from a frozen root map and track per-transaction roots through COW operations
- `node-gc` (Phase B): garbage collection of unreachable node versions after all snapshots referencing them complete

### Modified Capabilities

- `transaction-management` (Phase B): commit protocol changes from "apply writes to shared tree then flush" to "apply writes to private COW root, WAL sync, atomically swap roots, flush pages"

## Impact

### Phase A

- **`node.rs`**: `Node` struct gains `buffer: SmallVec<[BufferEntry; N]>` field; `Message` enum added (`Set(NodeData)`, `Delete`, `DeleteSubtree`); `BufferEntry` struct added (`key: Key`, `msg: Message`, `seq: u64`); leaf nodes always have an empty buffer
- **`btree.rs`**: `set_at_node` / `insert_non_full` / `insert_non_full_with_data` removed and replaced by `buffer_write` (message insertion at root) + `flush_buffer` (cascade); `kill_internal` / `remove_prefix_range` replaced by `DeleteSubtree` message buffering; `get_internal` updated to resolve pending messages from buffers at each level; `data_internal` updated similarly; `collect_at` / `Cursor` updated to merge buffer entries at each level during iteration; `split_child` updated to partition buffers; merge/rebalance updated to combine buffers; `ensure_ancestors` and `update_ancestors_after_kill` removed (ancestor maintenance is handled by applying messages at flush time)
- **`page.rs` / `page/cache.rs`**: node serialization updated to include the buffer field
- **Public API**: no breaking changes; `BTree::set_at` / `kill_at` / `get_at` / `collect_at` signatures unchanged; performance characteristics change (faster writes, slightly slower point reads due to buffer scan)

### Phase B

- **`btree.rs`**: `NodeCache::modify` / `try_modify` removed; all mutation sites (buffer insertion, flush cascade, split, merge, leaf message application) rewritten to allocate new `NodeId`s via COW; `set_at` / `kill_at` already return new root `NodeId`s, so caller-side API is unchanged
- **`database.rs`**: `set_with_txn` / `kill_with_txn` refactored to accept and return a root `NodeId` rather than touching `Database::roots`; `update_root` becomes the batched atomic swap at commit time; `flush_with_txn` scoped to the committing transaction's dirty nodes
- **`transaction.rs`**: `Snapshot` populated at start; `Transaction` holds per-name root tracking; commit protocol restructured: applies writes directly to `BTree`, batches WAL, syncs WAL, then does root swap + flush
- **`engine/file.rs`**: `flush_with_resolver` takes a scoped dirty-node set rather than scanning the entire `DashMap`
- **`wal/writer.rs`**: no structural changes needed (already concurrent-safe via mpsc + group commit); WAL records already carry `txn_id`
- **Public API**: no breaking changes; `Database::transaction`, `Transaction::{get, set, kill}` signatures unchanged
