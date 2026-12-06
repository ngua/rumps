## Context

The B-tree currently mutates shared nodes in-place via `NodeCache::modify` (`DashMap` + `Arc::make_mut`). All transactions share a single `roots: BTreeMap<Name, NodeId>` on `Database`. The `Snapshot` struct exists with a `roots: HashMap<Name, NodeId>` field but is always constructed empty. `set_at`/`kill_at` already return new root `NodeId`s (the API anticipates COW), but the underlying operations mutate nodes rather than creating new ones.

The WAL is already concurrent-safe (mpsc channel + group commit). Conflict detection (`validate_and_record`) is atomic under a write lock. The gap is between validation and the apply phase: two transactions that pass validation can race on B-tree mutations and root updates for the same global.

This change is split into two phases:

- **Phase A** (COW MVCC): copy-on-write B-tree, snapshot isolation, epoch GC, revised commit protocol. Delivers correctness; single-write throughput should be comparable to today.
- **Phase B** (write-optimized B-tree): replace the standard B-tree with a Bε-tree (fractal tree) that buffers writes at internal nodes, amortizing deep-tree walks and reducing COW path-copy cost. Delivers write throughput improvement.

## Goals / Non-Goals

**Goals:**

- True snapshot isolation: each transaction reads from a frozen point-in-time view of the B-tree
- Safe concurrent commits: multiple transactions can commit in parallel without corrupting shared state
- No single-transaction throughput regression: a lone writer should be as fast as today (or faster, since COW eliminates `DashMap` write contention on shared nodes)
- Structural sharing: unmodified subtrees are shared across snapshots via `Arc<Node>`, not copied
- Incremental: the change is decomposable into phases that each leave the system correct
- Pave the way for Phase B (write-optimized storage) without requiring another MVCC rewrite

**Non-Goals:**

- Read-write lock elimination on `Database::roots` (the brief lock for snapshotting roots is acceptable; the goal is to eliminate contention *during the apply phase*)
- Serializable isolation (snapshot isolation is the target; write skew is accepted)
- Cross-global atomic commits (each global's COW tree is independent; atomicity is per-global within a transaction, with the WAL providing crash-recovery atomicity across globals)
- Online compaction or background GC tuning knobs (GC runs inline at commit for now; a background GC can be added later)

## Phase A Decisions

### 1. Path-copying COW over full-node cloning

**Decision**: When a write modifies a node, allocate a new `NodeId`, clone the node, apply the mutation, insert the new node into the cache, and propagate the new ID up to the root. Unmodified siblings and subtrees keep their existing `NodeId`/`Arc<Node>`.

**Why**: This is the standard COW B-tree technique. It preserves structural sharing (only O(height) nodes are cloned per write), which keeps memory overhead proportional to the number of *modified paths*, not the tree size. The current `set_at`/`kill_at` already return new root `NodeId`s, so the caller-side API is unchanged.

**Alternatives considered**:
- *Full-tree snapshot* (clone entire `DashMap` per transaction): O(n) memory per snapshot; unacceptable for large trees.
- *Undo log* (mutate in-place, record undo entries, roll back on conflict): complex rollback logic, readers still see partial state during apply.
- *Per-name write lock* (serialize commits per global): simpler, but caps throughput at one concurrent writer per global and doesn't give true snapshot reads.

### 2. Per-transaction root map replaces shared `Database::roots` during writes

**Decision**: At transaction start, snapshot the current `Database::roots` into `Snapshot.roots`. During the transaction, reads and writes operate against `Snapshot.roots` (which tracks the transaction's private COW root per global). `Database::roots` is only touched at commit time (atomic swap) and at snapshot time (read-only clone).

**Why**: This eliminates all contention on `Database::roots` during the read/write phase. The `roots` map is small (one entry per global name, not per key), so cloning it is cheap.

### 3. Commit path restructuring: direct B-tree ops, not `Database` indirection

**Decision**: The commit path changes from streaming ops through `db.set_with_txn()` / `db.kill_with_txn()` (which each do `ensure_root` -> `btree.set_at` -> `update_root` on the shared roots) to calling `btree.set_at()` / `btree.kill_at()` directly against the transaction's private root chain. The commit builds up a final `HashMap<Name, NodeId>` of COW roots, then does the swap+WAL+flush as a batch.

This is necessary because the current path mutates `Database::roots` after every single key write; under COW, those intermediate roots must remain private until the atomic swap.

**Changes required**:
- `Transaction::commit()` calls `btree.set_at(private_root, ...)` sequentially per-global, threading the returned root into the next call
- `Database::set_with_txn` / `kill_with_txn` are either removed or refactored to accept and return a root rather than touching `Database::roots`
- WAL records are batched per-global rather than interleaved with root updates

### 4. Commit protocol: validate, WAL, root swap, flush

**Decision**: At commit:
1. Apply buffered writes against the private root via direct B-tree calls (produces final COW roots + per-transaction dirty node set)
2. `validate_and_record` (unchanged; write-write conflict detection on key sets under a single lock)
3. WAL append: write `Set`/`KillEntry` records + `TxnCommit` record
4. WAL sync (ensures durability before modifying shared state)
5. Atomic root swap: batch all modified globals into a single `Database::roots` write-lock acquisition; for each, CAS from snapshot's original root to txn's COW root; if any CAS fails, the commit fails with `WriteConflict`
6. Register old roots for GC
7. Flush only the committing transaction's new (COW) pages to disk
8. Mark the transaction as completed in the `TransactionManager`
9. Run GC pass

**Why**: The WAL must be durable *before* the root swap so that crash recovery can replay committed transactions. If we crash after the root swap but before flushing pages, the pages aren't on disk, but the WAL records are; recovery replays the WAL to reconstruct the COW tree. Batching all root swaps into one lock acquisition prevents serialization between disjoint-global commits on the roots lock.

The key-level `validate_and_record` already prevents most conflicts. The root CAS is a cheap structural invariant that guarantees no lost updates even if the key-level check has a gap (e.g., a `KILL` that affects keys not in the write set). Separating validation from the root swap keeps the critical section small.

**Alternatives considered**:
- *Root swap before WAL* (original ordering): unsafe; crash between swap and WAL means committed data is lost. The WAL would have no commit record but `Database::roots` would point to unflushed pages.
- *Merge at commit* (reconcile diverged trees structurally): much more complex, benefits workloads where non-overlapping writes to the same global are common. Can be added later as an optimization behind `ConflictStrategy::Merge`.
- *Global commit lock* (serialize the entire commit): simple but eliminates the parallelism we're after.

### 5. `NodeCache` retains `DashMap`, but `modify`/`try_modify` are removed

**Decision**: The `DashMap<NodeId, Arc<Node>>` stays as the node cache. COW operations use `get` (to read the existing node), then `insert` (with a new `NodeId` for the cloned-and-mutated copy). The `modify`/`try_modify` methods (which do `Arc::make_mut` in-place) are removed.

**Why**: `DashMap` is already well-suited for concurrent reads + disjoint writes. COW never modifies an existing entry; it always inserts at a new `NodeId`. This means concurrent readers of old snapshots naturally see the old nodes (their `NodeId`s still resolve), while the committing transaction's new nodes are visible only after the root swap.

### 6. Epoch-based GC for unreachable nodes

**Decision**: Each snapshot records the set of root `NodeId`s it was created from. When a transaction commits and swaps roots, the old roots (and their exclusive subtrees) become candidates for reclamation. A node is reclaimable when no active snapshot references a root that can reach it.

Implementation: maintain a monotonic epoch counter. Each snapshot records its epoch. When a commit replaces a root, push `(old_root, epoch)` onto a GC queue. Periodically (at commit time or on a background task), scan the queue: for any entry whose epoch is older than the oldest active snapshot's epoch, walk the old root's tree and deallocate nodes that are not reachable from the current live roots.

**Why**: Reference counting (`Arc`) handles the in-memory lifetime automatically (nodes stay alive while any snapshot holds an `Arc` path to them). But for disk-backed storage, we also need to reclaim *pages*. Epoch-based GC aligns with the existing `cleanup_old_commits` pattern (which already tracks the oldest active transaction).

**Alternatives considered**:
- *Pure reference counting*: works for in-memory nodes (`Arc` drop = dealloc), but doesn't reclaim disk pages unless we add a finalizer or ref-count pages separately.
- *Immediate reclamation on commit*: unsafe; a concurrent reader's snapshot may still reference the old nodes.

### 7. Flush scoped to committing transaction's new nodes

**Decision**: Instead of `flush_with_resolver` scanning the global `DirtyPageTracker`, each commit builds a set of `NodeId`s it allocated (the COW path), and flushes only those pages. The dirty tracker is replaced by (or supplemented with) a per-transaction dirty set.

**Why**: This eliminates flush races (two concurrent commits no longer contend on the same dirty set) and is more efficient (each commit flushes only its own pages, not pages dirtied by other in-progress transactions).

## Phase B Decisions (Outline)

### 8. Replace standard B-tree with a Bε-tree

**Decision**: The storage engine's B-tree is replaced wholesale by a Bε-tree (also known as a fractal tree). The Bε-tree retains B-tree ordering and balance invariants but adds a sorted message buffer to each internal node. Writes become message insertions at the root; messages cascade downward in batches when buffers overflow. The previous direct top-down insertion and deletion code paths (`set_at_node`, `insert_non_full_with_data`, the `remove_prefix_range` stack machine, etc.) are removed and replaced by the buffered write + flush cascade path.

Phase A's COW and MVCC semantics are preserved unchanged: any node whose buffer or structure is modified is COW-cloned, snapshots hold root `NodeId`s, and epoch-based GC reclaims old nodes.

**Why**: Under Phase A's COW, a transaction with N writes to the same global performs N separate root-to-leaf walks, each cloning O(height) nodes. Many clones overlap at the top of the tree. A Bε-tree amortizes this by absorbing writes into internal-node buffers and flushing them down in batches, reducing the per-write cost from O(height) to O((log N) / B) amortized I/Os.

## Phase A Risks / Trade-offs

**[Memory overhead from COW path copies]** Each write clones O(height) nodes. For a B-tree with `min_degree=3` and 1M keys, height is ~10, so each write creates ~10 new nodes (~few KB). Structural sharing via `Arc` means unmodified subtrees cost zero extra memory.
*Mitigation*: epoch-based GC reclaims old nodes promptly. Memory is bounded by `(active_snapshots * writes_per_snapshot * height * node_size)`.

**[Root CAS can fail even when key-level validation passed]** A `KILL` on `^FOO{ 1 }` affects all descendants, but the write set might only record `(^FOO, [1])`. If another transaction inserted `^FOO{ 1,"x" }` and committed, key-level validation wouldn't detect the overlap, but the root CAS would.
*Mitigation*: this is the intended behavior; root CAS is the safety net. The transaction retries or aborts per `ConflictStrategy`.

**[GC complexity]** Walking old trees to find exclusive nodes is O(old_tree_size) in the worst case.
*Mitigation*: in practice, most of the old tree is shared with the new tree (only the COW path diverges). A simple "diff walk" that stops at shared `NodeId`s makes this O(height) per commit in the common case.

**[Disk page reclamation lag]** Pages for old nodes aren't freed until all snapshots referencing them complete.
*Mitigation*: long-running read-only transactions should be rare in RUMPS. The `max_concurrent` limit bounds the number of active snapshots. A "snapshot too old" error can be added if GC lag becomes problematic.

**[`set_at_node` rewrite scope]** `set_at_node` is ~400 lines of B-tree insertion with splits. Converting from in-place mutation to COW touches every node modification site (15 `modify`/`try_modify` call sites).
*Mitigation*: the conversion is mechanical (replace `modify(id, |n| ...)` with `get(id) -> clone -> mutate -> insert(new_id, ...)`). The algorithmic logic is unchanged.

**[N-write amplification per commit]** A transaction with N writes to the same global performs N separate path copies. For 100 writes at height 12, that is ~1200 node allocations, many re-cloning the same upper-tree nodes.
*Mitigation*: acceptable for Phase A. Phase B (Bε-tree) amortizes this. A bulk COW insert (sorting keys and walking the tree once per commit) is a potential intermediate optimization if profiling shows this is a bottleneck before Phase B lands.

## Phase B Outline: Bε-tree (Write-Optimized B-tree)

### Motivation

Under Phase A, every individual key write is a full root-to-leaf COW walk. For write-heavy workloads (bulk inserts, batch updates), this means O(N * height) node clones per transaction. The Bε-tree reduces this to O(N * (log N / B)) amortized by batching writes at each tree level.

### Core Idea

A Bε-tree (also called a fractal tree) is a B-tree variant where each internal node carries a **message buffer** in addition to its pivot keys and child pointers. Writes are "messages" (Set, Delete, KillSubtree) that are inserted into the root's buffer instead of being pushed all the way to a leaf. When a buffer fills, its messages are flushed to the appropriate child (which may buffer them again, recursively). Reads drain pending messages on the path to reconstruct the current value.

### Key Structural Differences from Current B-tree

1. **Node layout**: each `Node` gains a `buffer: Vec<(Key, Message)>` field, sorted by key, alongside the existing `keys`/`children`/`values` arrays. Leaf nodes have no buffer (messages are applied directly).

2. **Fanout parameter**: a standard B-tree with `min_degree = t` has up to `2t - 1` keys per node. A Bε-tree partitions each node's space between pivots and buffer entries. The parameter ε (0 < ε <= 1) controls the split: `B^ε` pivots and `B^(1-ε)` buffer slots per node. For RUMPS, ε ~ 0.5 gives a good write/read tradeoff.

3. **Write path**: `set_at(root, key, value)` inserts a `Set(key, value)` message into the root node's buffer. If the root buffer overflows, the fullest child's pending messages are flushed one level down (cascading recursion). Under COW, only the root (and any nodes that flush) are cloned; most writes touch only the root node.

4. **Read path**: `get_at(root, key)` walks root-to-leaf as today, but at each internal node it also scans the buffer for pending messages on this key. The most recent message wins (a pending `Set` overrides what the leaf says; a pending `Delete` masks it). The buffer scan is O(buffer_size) per node, but buffer_size is bounded by `B^(1-ε)`.

5. **Range scans / `collect`**: must merge buffered messages at every level on the path. The cursor-based iteration already handles merge logic (snapshot + write buffer); the Bε-tree adds a per-node buffer merge layer.

6. **Flush cascade**: when a node's buffer is full, pick the child with the most pending messages, flush them down, and COW-clone the child. This batches O(B^(1-ε)) messages per flush, amortizing the per-message cost.

### Interaction with Phase A (COW / MVCC)

- **COW is preserved**: flushing a buffer clones the target child and produces a new `NodeId`, same as any other COW mutation. The root is cloned when a message is inserted; the child is cloned when messages cascade.
- **Snapshot isolation is preserved**: a snapshot holds the root `NodeId` at snapshot time. Buffered messages in that root's subtree are part of the snapshot; messages flushed after the snapshot don't affect it (they produce new `NodeId`s).
- **GC is unchanged**: old nodes from pre-flush versions are reclaimed the same way as old COW path nodes.
- **Write amplification is reduced**: instead of N root-to-leaf walks per commit, most writes touch only the root buffer. Flushes cascade lazily, so amortized write I/O is O((log N) / B) per key.

### Impact on Existing Code

- **`Node` struct** (`node.rs`): adds `buffer: SmallVec<[(Key, Message), N]>` field. `Message` is an enum (`Set(NodeData)`, `Delete`, `KillSubtree`).
- **`BTree::set_at_node`**: simplified; inserts a message into the root buffer instead of full top-down insertion. Buffer overflow triggers a flush cascade.
- **`BTree::get_at` / `get_internal`**: at each level, check the node buffer for pending messages before descending.
- **`BTree::collect_at`**: cursor must merge node buffers at every level. This is the most complex change; the existing `Cursor` gains a per-level buffer iterator.
- **`BTree::kill_internal`**: KILL becomes a `KillSubtree` message in the root buffer. Actual subtree removal happens when the message cascades to the affected range.
- **Serialization** (`page.rs`): node pages must accommodate the buffer alongside pivots and children.
- **`BTree::split_node`**: when splitting a node, the buffer is partitioned between the two halves based on pivot keys.

### Rough Task Outline (Phase B)

1. Add `Message` enum and `buffer` field to `Node`; update serialization
2. Implement buffer insertion at root (new `BTree::buffer_write`)
3. Implement flush cascade (`BTree::flush_buffer`) with COW semantics
4. Rewrite `set_at_node` to use buffer insertion; remove direct leaf modification for writes
5. Update `get_internal` to drain pending messages on the read path
6. Update `collect_at` / cursor to merge buffers at every level
7. Update split/merge to partition buffers
8. Update `kill_internal` to use `KillSubtree` messages
9. Tune ε parameter; benchmark against Phase A baseline
10. Update WAL to record buffer-level operations (or continue recording key-level and replay through the buffer path)

### Open Questions (Phase B)

- **ε tuning**: what is the right fanout/buffer split for RUMPS's workload? Needs profiling with realistic data.
- **WAL granularity**: should the WAL record individual key messages or buffer flush events? Key-level is simpler for recovery; flush-level is more efficient.
- **Range delete efficiency**: a `KillSubtree` message in the buffer is elegant but its cascade into child buffers may need special handling when it overlaps with pending `Set` messages.
- **Memory budget**: buffered messages consume memory. Need a bound on total buffer memory across all nodes, with eviction/flush pressure when the limit is reached.
