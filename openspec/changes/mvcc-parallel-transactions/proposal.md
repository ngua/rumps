## Why

Concurrent transactions writing to the same global are unsafe. The B-tree mutates shared nodes in-place via `DashMap` + `Arc::make_mut`, so two commits touching the same global race on structural modifications (splits, merges), root updates, and flush. The `Snapshot` struct exists as a stub (`roots: HashMap<Name, NodeId>`, always empty) but is never wired up. True snapshot isolation requires each transaction to operate on its own B-tree root snapshot, with copy-on-write node creation and conflict reconciliation at commit time.

Additionally, the current B-tree performs O(height) node modifications per key write. Under COW this becomes O(height) node *allocations* per key write; for write-heavy transactions, the cumulative cost is significant. Phase B replaces the standard B-tree with a Bε-tree that amortizes write cost by buffering at internal nodes.

## What Changes

### Phase A: COW MVCC

- **COW B-tree nodes**: `set_at`/`kill_at` produce new nodes instead of mutating shared ones; unmodified subtrees are shared via `Arc`
- **Snapshot wiring**: `Snapshot.roots` is populated at transaction start with the current root mapping; reads go through the snapshot root, not the live root
- **Per-transaction root tracking**: each transaction maintains its own root `NodeId` per global, updated as COW operations return new roots
- **Commit path restructuring**: the commit path calls `btree.set_at()` directly against the private root chain rather than going through `Database::set_with_txn()` / `kill_with_txn()`. WAL records are written and synced *before* the atomic root swap to ensure crash-recovery correctness.
- **Batched atomic root swap**: at commit, all modified globals' roots are swapped in a single `Database::roots` write-lock acquisition, with CAS semantics per entry; write-write conflicts on overlapping keys abort (or retry per `ConflictStrategy`)
- **Concurrent flush safety**: flush is scoped to the committing transaction's COW nodes via a per-transaction dirty node set, not the global `DirtyPageTracker`
- **Garbage collection**: old node versions unreachable by any active snapshot are reclaimed (epoch-based); diff-walk stops at shared `NodeId`s for O(height) common-case GC
- **`NodeCache` changes**: the `modify`/`try_modify` methods that do in-place `Arc::make_mut` are replaced by clone-and-insert (allocate new `NodeId`, insert new node, leave old node intact for concurrent readers)

### Phase B: Bε-tree (Write-Optimized B-tree)

- **Internal-node message buffers**: each internal `Node` gains a sorted buffer of pending write operations (`Set`, `Delete`, `KillSubtree`)
- **Lazy write propagation**: writes insert a message into the root buffer instead of walking to the leaf; messages cascade downward when buffers fill
- **Read-path message draining**: reads and range scans merge pending messages at each level on the path
- **Reduced COW amplification**: most writes touch only the root node; flushes batch O(B^(1-ε)) messages per cascade, reducing amortized per-write cost from O(height) to O((log N) / B)

## Capabilities

### New Capabilities

- `cow-btree`: copy-on-write B-tree node operations; `set_at`/`kill_at` return new node trees without mutating existing nodes
- `snapshot-isolation`: wiring the `Snapshot` struct so transactions read from a frozen root map and track per-transaction roots through COW operations
- `node-gc`: garbage collection of unreachable B-tree node versions after all snapshots referencing them complete
- `buffered-writes` (Phase B): internal-node message buffers with lazy flush cascade

### Modified Capabilities

- `transaction-management`: commit protocol changes from "apply writes to shared tree then flush" to "apply writes to private COW root, WAL sync, atomically swap roots, flush pages"

## Impact

### Phase A

- **`btree.rs`**: `NodeCache::modify`/`try_modify` removed (15 call sites); `set_internal`/`kill_internal` rewritten to allocate new nodes instead of mutating; `set_at`/`kill_at` signatures unchanged (already return new root `NodeId`)
- **`database.rs`**: `set_with_txn`/`kill_with_txn` refactored to accept and return a root `NodeId` rather than touching `Database::roots`; `update_root` becomes the batched atomic swap at commit time; `flush_with_txn` scoped to the committing transaction's dirty nodes
- **`transaction.rs`**: `Snapshot` populated at start; `Transaction` holds per-name root tracking; commit protocol restructured: applies writes directly to `BTree`, batches WAL, syncs WAL, then does root swap + flush
- **`engine/file.rs`**: `flush_with_resolver` takes a scoped dirty-node set rather than scanning the entire `DashMap`
- **`wal/writer.rs`**: no structural changes needed (already concurrent-safe via mpsc + group commit); WAL records already carry `txn_id`
- **Public API**: no breaking changes; `Database::transaction`, `Transaction::{get, set, kill}` signatures unchanged

### Phase B

- **`node.rs`**: `Node` struct gains `buffer: SmallVec<[(Key, Message), N]>`; `Message` enum added
- **`btree.rs`**: `set_at_node` simplified (buffer insert at root); `get_internal` gains buffer scan; `collect_at` cursor gains per-level buffer merge; split/merge updated to partition buffers
- **`page.rs`**: node serialization updated to include buffer
- **Public API**: no breaking changes; performance characteristics change (faster writes, slightly slower point reads due to buffer scan)
