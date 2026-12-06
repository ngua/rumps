## Context

The B-tree currently mutates shared nodes in-place via `NodeCache::modify` (`DashMap` + `Arc::make_mut`). All transactions share a single `roots: BTreeMap<Name, NodeId>` on `Database`. The `Snapshot` struct exists with a `roots: HashMap<Name, NodeId>` field but is always constructed empty. `set_at`/`kill_at` already return new root `NodeId`s (the API anticipates COW), but the underlying operations mutate nodes rather than creating new ones.

The WAL is already concurrent-safe (mpsc channel + group commit). Conflict detection (`validate_and_record`) is atomic under a write lock. The gap is between validation and the apply phase: two transactions that pass validation can race on B-tree mutations and root updates for the same global.

This change is split into two phases:

- **Phase A** (Bε-tree): replace the standard B-tree with a Bε-tree (fractal tree) that buffers writes at internal nodes. This changes the tree structure and all traversal/mutation code but does not change the concurrency model (still in-place mutation via `DashMap`). Delivers write throughput improvement and establishes the final node structure.
- **Phase B** (COW MVCC): convert the Bε-tree from in-place mutation to copy-on-write, wire up snapshot isolation, add epoch-based GC, and revise the commit protocol. Delivers concurrency correctness. Because Phase A already established the Bε-tree's buffered write path, most COW writes only clone O(1) nodes (the root buffer insertion), not O(height).

## Goals / Non-Goals

**Goals:**

- Write-optimized storage: amortize per-key write cost from O(height) to O((log N) / B) via buffered writes at internal nodes
- True snapshot isolation: each transaction reads from a frozen point-in-time view of the tree
- Safe concurrent commits: multiple transactions can commit in parallel without corrupting shared state
- No single-transaction throughput regression for reads: point reads and range scans must not regress beyond the cost of buffer scanning at each level
- Structural sharing (Phase B): unmodified subtrees are shared across snapshots via `Arc<Node>`, not copied
- Incremental: each phase leaves the system correct and testable independently

**Non-Goals:**

- Read-write lock elimination on `Database::roots` (the brief lock for snapshotting roots is acceptable; the goal is to eliminate contention *during the apply phase*)
- Serializable isolation (snapshot isolation is the target; write skew is accepted)
- Cross-global atomic commits (each global's tree is independent; atomicity is per-global within a transaction, with the WAL providing crash-recovery atomicity across globals)
- Online compaction or background GC tuning knobs (GC runs inline at commit for now; a background GC can be added later)

## Phase A Decisions

### 1. Replace standard B-tree with a Bε-tree

**Decision**: the storage engine's B-tree is replaced wholesale by a Bε-tree (also known as a fractal tree). The Bε-tree retains B-tree ordering and balance invariants but adds a sorted message buffer to each internal node. Writes become message insertions at the root; messages cascade downward in batches when buffers overflow. The direct top-down insertion and deletion code paths (`set_at_node`, `insert_non_full`, `insert_non_full_with_data`, `kill_internal`, `remove_prefix_range`, `ensure_ancestors`, `update_ancestors_after_kill`) are removed and replaced by the buffered write + flush cascade path.

**Why**: the current B-tree performs O(height) node modifications per key write. Any future COW scheme turns these into O(height) node allocations per write. The Bε-tree amortizes this by absorbing writes into internal-node buffers and flushing them down in batches. The per-write cost drops from O(height) to O((log N) / B) amortized I/Os. By doing this rewrite *before* COW, we avoid rewriting the traversal/mutation code twice: once for COW on a standard B-tree, then again when the Bε-tree replaces the write path entirely.

**Alternatives considered**:
- *COW first, Bε-tree second* (the original Phase A/B ordering): rewrites all 15 `modify`/`try_modify` call sites for COW, then discards most of that work when the Bε-tree replaces direct insertion with buffered writes. Wasteful.
- *LSM-tree*: better write throughput than a B-tree, but range scans require multi-level merging and compaction is complex. The Bε-tree gives similar write amortization while keeping the single-tree sorted structure that MUMPS semantics (hierarchical `$ORDER`, `$QUERY`, prefix `KILL`) rely on.
- *Keep the standard B-tree, batch COW writes per commit*: sorts all keys and walks the tree once per global per commit, reducing redundant upper-node clones. Decent intermediate optimization, but still O(N * height / fanout) in practice and doesn't help single-key write latency.

### 2. Node layout: pivots + buffer + children

**Decision**: each internal `Node` gains a `buffer: SmallVec<[BufferEntry; BUF_INLINE_CAP]>` field, kept sorted by `(key, seq)`. `BufferEntry` is a struct containing a `key: Key`, a `msg: Message`, and a `seq: u64` (monotonic within the transaction, to resolve ordering when multiple messages target the same key). Leaf nodes always have an empty buffer; messages are applied directly to leaf `keys`/`values` when they arrive during a flush cascade.

The `Message` enum has three variants:
- `Set(NodeData)`: set or update a key's value and data
- `Delete`: delete a single key
- `DeleteSubtree`: delete a key and all its descendants (corresponds to MUMPS `KILL`)

**Why**: the buffer must be sorted so that flush cascade can efficiently partition messages by child (binary search on pivot keys). The `seq` field resolves ordering for same-key messages (e.g., a `Set` followed by a `Delete` to the same key within one transaction; the higher `seq` wins). Leaf nodes don't need buffers because messages are applied directly to the leaf's `keys`/`values` arrays during flush.

**Alternatives considered**:
- *Unsorted buffer with sort-on-flush*: simpler insertion (append), but flush becomes O(B log B) instead of O(B) for the partition step. Sorted insertion is O(B) worst case (shift elements) but typically much cheaper due to `SmallVec` locality.
- *Separate buffer from pivots* (e.g., a sidecar `HashMap`): loses data locality. The buffer and pivots are accessed together during both reads (scan buffer then descend) and flushes (partition by pivots).
- *Timestamp instead of `seq`*: timestamps are coarser and require clock synchronization. A per-transaction monotonic counter is simpler and sufficient.

### 3. Epsilon parameter and capacity

**Decision**: use ε = 0.5 as the default. For a node with block size B, this gives `B^0.5` pivot slots and `B^0.5` buffer slots. In practice, with `min_degree = 3` (max `2*3 - 1 = 5` keys per node), the buffer capacity is approximately 5 entries. For larger `min_degree` values, the buffer scales accordingly.

The buffer capacity and pivot capacity are derived from `min_degree` and ε at tree construction time and stored in the `BTree` struct (not per-node). All nodes in the same tree share the same capacity parameters.

**Why**: ε = 0.5 is the standard starting point in the literature; it balances write amortization against read overhead. Tuning can adjust this later based on profiling.

**Alternatives considered**:
- *ε = 1* (no buffer, pure B-tree): equivalent to the current implementation; defeats the purpose.
- *ε close to 0* (huge buffers, tiny fanout): excellent write amortization but deep trees and expensive reads. Not suitable for RUMPS's mixed read/write workload.

### 4. Write path: buffer insertion + flush cascade

**Decision**: `set_at(root, key, value)` becomes:
1. Clone the root node (in Phase A this is an in-place mutation; in Phase B this becomes a COW clone)
2. Insert a `BufferEntry { key, msg: Message::Set(data), seq }` into the root's buffer in sorted position
3. If the root's buffer exceeds capacity, trigger `flush_buffer`: select the child whose key range has the most pending messages, move those messages to the child's buffer (or apply them directly if the child is a leaf), and recurse if the child's buffer also overflows
4. If the root itself needs to split (too many pivots after flush-induced child splits propagate up), split as usual, partitioning the buffer between the two halves

For `kill_at(root, key)`: same path, but inserts a `Message::DeleteSubtree(key)` message.

**Why**: this is the standard Bε-tree write path. Most writes only touch the root node's buffer. Flushes cascade lazily, batching `O(B^(1-ε))` messages per cascade step, which gives the amortized `O((log N) / B)` per-write cost.

### 5. Flush cascade: child selection and message partitioning

**Decision**: when a node's buffer overflows:
1. Partition the buffer entries by child: for each entry, binary-search the node's pivot keys to determine which child the entry belongs to
2. Select the child with the largest partition (most pending messages); on ties, pick the leftmost
3. Move that child's partition of messages from the parent's buffer to the child:
   - If the child is a leaf: apply messages directly to the leaf's `keys`/`values` (inserts, updates, deletes)
   - If the child is internal: merge the messages into the child's buffer (sorted merge)
4. If the child's buffer now overflows, recurse
5. If applying messages to a leaf causes it to exceed capacity, split the leaf and propagate upward as in a normal B-tree split

**Message resolution during flush**: when multiple messages for the same key arrive at a child (or leaf) in one flush batch, they are resolved by `seq` order (highest wins). A `Delete` or `DeleteSubtree` with higher `seq` annihilates a preceding `Set`. A `Set` with higher `seq` overrides a preceding `Delete`. When a `DeleteSubtree` cascades to a child buffer, it must annihilate all buffered `Set` and `Delete` messages whose keys are prefixed by the `DeleteSubtree`'s key.

**Why**: selecting the child with the most messages maximizes the work done per flush step, which is what gives the amortized bound. Partitioning by pivot keys is O(buffer_size * log(fanout)) via binary search.

### 6. Read path: buffer resolution at each level

**Decision**: `get_at(root, key)` walks root-to-leaf as today, but at each internal node, before descending to the child, it scans the node's buffer for messages targeting the requested key. If a matching message is found, it is resolved immediately:
- `Set(data)`: the read returns `data`; no further descent is needed (the buffer has the most recent state for this key)
- `Delete`: the read returns `None`; the key has been deleted
- `DeleteSubtree`: the read returns `None` for this key and signals "no descendants" for `$DATA` semantics

If no matching message is found in the buffer, the read descends to the appropriate child as usual.

The buffer scan is a binary search on the sorted buffer for the target key. If multiple entries match the same key, the one with the highest `seq` wins.

**Why**: the buffer is sorted, so the scan is O(log(buffer_size)) per level, which is O(log(B^(1-ε))) = O((1-ε) * log B) per level. Total read overhead is O(height * (1-ε) * log B), which for typical parameters is modest.

### 7. Range scan (`collect`) with buffer merging

**Decision**: the `Cursor`-based iteration in `collect_at` is updated to merge buffered messages at each internal node on the scan path. Conceptually, at each level the cursor maintains two iterators: one over the child's entries and one over the buffer entries that fall within the scan range. These are merged in sorted order, with buffer entries (higher `seq`) winning on key collisions.

Implementation: when the cursor descends to a child at level L, it first collects all buffer entries from level L's node that fall within the scan range (via binary search for the range bounds). These are held in a per-level buffer slice on the cursor's stack. As the cursor yields entries from the child subtree, it interleaves buffer entries at the correct positions and resolves collisions (buffer wins). `Delete` and `DeleteSubtree` messages suppress entries from the child subtree.

**Why**: this is the most complex change in Phase A. The cursor already maintains a stack of positions for iterating the tree; adding a per-level buffer slice extends this naturally. The merge is similar to a k-way merge but bounded by the tree height.

### 8. Split/merge with buffer partitioning

**Decision**: when a node splits, its buffer is partitioned between the two halves based on the split pivot key. All buffer entries with keys < pivot go to the left half; entries with keys >= pivot go to the right half. When nodes merge, their buffers are combined via sorted merge.

When a split propagates to a parent (new pivot key inserted into parent), the parent's own buffer does not need re-partitioning; the parent's existing buffer entries are still correctly partitioned by the parent's (now-updated) pivot keys, because the new pivot is being added to separate the two new children.

**Why**: this preserves the invariant that each buffer entry in a node belongs to one of that node's children. Partitioning is O(buffer_size) via binary search for the split key.

### 9. Ancestor maintenance under buffered writes

**Decision**: the current `ensure_ancestors` and `update_ancestors_after_kill` methods are removed. Under the Bε-tree, ancestor (`has_descendants`) maintenance is handled at message-application time (when messages reach a leaf during flush cascade) rather than as a separate post-write pass.

When a `Set` message is applied to a leaf and the key has a parent prefix that does not yet exist in the tree, a `Set(NodeData::with_descendants())` message for the parent prefix is injected into the parent node's buffer (or applied directly if the parent is being flushed). Similarly, when a `Delete` or `DeleteSubtree` removes the last descendant of a key, the ancestor's `has_descendants` flag is cleared during the same flush pass.

**Why**: the current ancestor maintenance does a separate top-down walk after each write, which is O(key_depth * height). Under buffered writes, this walk cannot happen eagerly (the write hasn't reached the leaf yet). Deferring ancestor maintenance to flush time is both correct (the leaf state is known) and efficient (batched with other message applications).

### 10. `$DATA` semantics with buffered messages

**Decision**: `data_internal` is updated with the same buffer-scanning logic as `get_internal`. At each internal node, it checks the buffer for messages targeting the requested key:
- `Set(data)`: the data result is derived from the message's `NodeData` (has_value, has_descendants flags)
- `Delete`: `$DATA` returns `0` (no value, no descendants at this key; though descendants may still exist via other paths, so the buffer scan alone is not sufficient; the read must also check for buffered `Set` messages at descendant keys, or fall through to the child)
- `DeleteSubtree`: `$DATA` returns `0`

For `$DATA` to correctly report `has_descendants`, the read path must also check whether any buffered messages at the current level or below create descendants. This is a prefix scan on the buffer for entries whose keys are prefixed by the target key.

**Why**: `$DATA` is a core MUMPS operation and must reflect the latest state including buffered messages. The prefix scan is O(log(buffer_size) + matched_entries) per level.

## Phase B Decisions

### 11. Path-copying COW over in-place mutation

**Decision**: when a write modifies a node (buffer insertion, flush cascade, split, merge, leaf application), allocate a new `NodeId`, clone the node, apply the mutation, insert the new node into the cache, and propagate the new ID up to the root. Unmodified siblings and subtrees keep their existing `NodeId`/`Arc<Node>`.

**Why**: this is the standard COW technique. It preserves structural sharing (only modified nodes are cloned). Because the Bε-tree's write path usually only touches the root node's buffer, most COW writes allocate only 1 new node (the root clone with the new buffer entry). Flush cascades allocate O(1) additional nodes per cascade step (the flushed child). This is dramatically cheaper than COW on a standard B-tree, which clones O(height) nodes per write.

**Alternatives considered**:
- *Full-tree snapshot* (clone entire `DashMap` per transaction): O(n) memory per snapshot; unacceptable.
- *Undo log* (mutate in-place, record undo entries, roll back on conflict): complex rollback logic, readers see partial state.
- *Per-name write lock* (serialize commits per global): simpler, but caps throughput at one concurrent writer per global and doesn't give true snapshot reads.

### 12. Per-transaction root map replaces shared `Database::roots` during writes

**Decision**: at transaction start, snapshot the current `Database::roots` into `Snapshot.roots`. During the transaction, reads and writes operate against the transaction's private root map (initialized from `Snapshot.roots`). `Database::roots` is only touched at commit time (atomic swap) and at snapshot time (read-only clone).

**Why**: this eliminates all contention on `Database::roots` during the read/write phase. The `roots` map is small (one entry per global name, not per key), so cloning it is cheap.

### 13. Commit path restructuring: direct B-tree ops, not `Database` indirection

**Decision**: the commit path changes from streaming ops through `db.set_with_txn()` / `db.kill_with_txn()` (which each do `ensure_root` -> `btree.set_at` -> `update_root` on the shared roots) to calling `btree.set_at()` / `btree.kill_at()` directly against the transaction's private root chain. The commit builds up a final `HashMap<Name, NodeId>` of COW roots, then does the swap+WAL+flush as a batch.

This is necessary because the current path mutates `Database::roots` after every single key write; under COW, those intermediate roots must remain private until the atomic swap.

**Changes required**:
- `Transaction::commit()` calls `btree.set_at(private_root, ...)` sequentially per-global, threading the returned root into the next call
- `Database::set_with_txn` / `kill_with_txn` are either removed or refactored to accept and return a root rather than touching `Database::roots`
- WAL records are batched per-global rather than interleaved with root updates

### 14. Commit protocol: validate, WAL, root swap, flush

**Decision**: at commit:
1. Apply buffered writes against the private root via direct B-tree calls (produces final COW roots + per-transaction dirty node set)
2. `validate_and_record` (unchanged; write-write conflict detection on key sets under a single lock)
3. WAL append: write `Set`/`KillEntry` records + `TxnCommit` record
4. WAL sync (ensures durability before modifying shared state)
5. Atomic root swap: batch all modified globals into a single `Database::roots` write-lock acquisition; for each, CAS from snapshot's original root to txn's COW root; if any CAS fails, the commit fails with `WriteConflict`
6. Register old roots for GC
7. Flush only the committing transaction's new (COW) pages to disk
8. Mark the transaction as completed in the `TransactionManager`
9. Run GC pass

**Why**: the WAL must be durable *before* the root swap so that crash recovery can replay committed transactions. If we crash after the root swap but before flushing pages, the pages aren't on disk, but the WAL records are; recovery replays the WAL to reconstruct the COW tree. Batching all root swaps into one lock acquisition prevents serialization between disjoint-global commits on the roots lock.

The key-level `validate_and_record` already prevents most conflicts. The root CAS is a cheap structural invariant that guarantees no lost updates even if the key-level check has a gap (e.g., a `KILL` that affects keys not in the write set). Separating validation from the root swap keeps the critical section small.

**Alternatives considered**:
- *Root swap before WAL* (original ordering): unsafe; crash between swap and WAL means committed data is lost. The WAL would have no commit record but `Database::roots` would point to unflushed pages.
- *Merge at commit* (reconcile diverged trees structurally): much more complex, benefits workloads where non-overlapping writes to the same global are common. Can be added later as an optimization behind `ConflictStrategy::Merge`.
- *Global commit lock* (serialize the entire commit): simple but eliminates the parallelism we're after.

### 15. `NodeCache` retains `DashMap`, but `modify`/`try_modify` are removed

**Decision**: the `DashMap<NodeId, Arc<Node>>` stays as the node cache. COW operations use `get` (to read the existing node), then `insert` (with a new `NodeId` for the cloned-and-mutated copy). The `modify`/`try_modify` methods (which do `Arc::make_mut` in-place) are removed.

**Why**: `DashMap` is already well-suited for concurrent reads + disjoint writes. COW never modifies an existing entry; it always inserts at a new `NodeId`. Concurrent readers of old snapshots naturally see the old nodes (their `NodeId`s still resolve), while the committing transaction's new nodes are visible only after the root swap.

### 16. Epoch-based GC for unreachable nodes

**Decision**: each snapshot records the set of root `NodeId`s it was created from. When a transaction commits and swaps roots, the old roots (and their exclusive subtrees) become candidates for reclamation. A node is reclaimable when no active snapshot references a root that can reach it.

Implementation: maintain a monotonic epoch counter. Each snapshot records its epoch. When a commit replaces a root, push `(old_root, epoch)` onto a GC queue. Periodically (at commit time or on a background task), scan the queue: for any entry whose epoch is older than the oldest active snapshot's epoch, walk the old root's tree and deallocate nodes that are not reachable from the current live roots.

**Why**: reference counting (`Arc`) handles the in-memory lifetime automatically (nodes stay alive while any snapshot holds an `Arc` path to them). But for disk-backed storage, we also need to reclaim *pages*. Epoch-based GC aligns with the existing `cleanup_old_commits` pattern (which already tracks the oldest active transaction).

**Alternatives considered**:
- *Pure reference counting*: works for in-memory nodes (`Arc` drop = dealloc), but doesn't reclaim disk pages unless we add a finalizer or ref-count pages separately.
- *Immediate reclamation on commit*: unsafe; a concurrent reader's snapshot may still reference the old nodes.

### 17. Flush scoped to committing transaction's new nodes

**Decision**: instead of `flush_with_resolver` scanning the global `DirtyPageTracker`, each commit builds a set of `NodeId`s it allocated (the COW path), and flushes only those pages. The dirty tracker is replaced by (or supplemented with) a per-transaction dirty set.

**Why**: this eliminates flush races (two concurrent commits no longer contend on the same dirty set) and is more efficient (each commit flushes only its own pages, not pages dirtied by other in-progress transactions).

## Phase A Risks / Trade-offs

**[Read overhead from buffer scanning]** each point read pays O(log(buffer_size)) per internal node on the path to scan the buffer. For ε = 0.5 and `min_degree = 3`, buffer_size is ~5, so this is ~2-3 comparisons per level. Total overhead is modest (O(height * log(buffer_size))), but it is a regression from the current zero-overhead read path.
*Mitigation*: the buffer is small and contiguous (`SmallVec`), so it fits in cache. Profiling will determine whether ε needs adjustment.

**[Range scan complexity]** `collect_at` must merge buffer entries at every level. This is the most complex code change and the most likely source of bugs.
*Mitigation*: extensive testing of range scans with various buffer fill levels, including edge cases (buffer entries at range boundaries, `DeleteSubtree` messages overlapping with range, empty buffers at some levels).

**[Ancestor maintenance correctness]** deferring ancestor maintenance to flush time means that between a `set_at` call and the next flush cascade that reaches the relevant leaf, the tree's `has_descendants` flags may be stale. Reads that check `has_descendants` (e.g., `$DATA`) during this window must resolve the flag from buffered messages, not just the leaf state.
*Mitigation*: the read-path buffer resolution (Decision 6, Decision 10) handles this. Any read that reaches a node checks the buffer first.

**[Flush cascade depth]** in the worst case, a flush cascade can propagate all the way from root to leaf. This is O(height) node modifications in one operation.
*Mitigation*: this is the same depth as a standard B-tree write. The amortized cost is still O((log N) / B) per key because each cascade step moves O(B^(1-ε)) messages.

**[`set_at_node` removal scope]** `set_at_node` is ~400 lines of B-tree insertion with splits. It, along with `insert_non_full` (~30 lines), `insert_non_full_with_data` (~180 lines), `kill_internal` (~50 lines), `remove_prefix_range` (~400+ lines), `ensure_ancestors` (~100+ lines), and `update_ancestors_after_kill` (~120+ lines) are all replaced by the new buffered write path. This is a large change.
*Mitigation*: the existing test suite covers all the behavioral invariants. The new code must pass all existing tests with no behavioral change, only structural.

## Phase B Risks / Trade-offs

**[Memory overhead from COW path copies]** under the Bε-tree, most writes only clone the root node (buffer insertion). Flush cascades clone O(1) additional nodes per step. Memory overhead is bounded by `(active_snapshots * (flushes_per_snapshot * nodes_per_flush + writes_per_snapshot) * node_size)`. With structural sharing via `Arc`, this is much lower than COW on a standard B-tree.
*Mitigation*: epoch-based GC reclaims old nodes promptly.

**[Root CAS can fail even when key-level validation passed]** a `KILL` on `^FOO{ 1 }` affects all descendants, but the write set might only record `(^FOO, [1])`. If another transaction inserted `^FOO{ 1,"x" }` and committed, key-level validation wouldn't detect the overlap, but the root CAS would.
*Mitigation*: this is the intended behavior; root CAS is the safety net. The transaction retries or aborts per `ConflictStrategy`.

**[GC complexity]** walking old trees to find exclusive nodes is O(old_tree_size) in the worst case.
*Mitigation*: in practice, most of the old tree is shared with the new tree (only the COW path diverges). A "diff walk" that stops at shared `NodeId`s makes this O(modified_nodes) per commit in the common case.

**[Disk page reclamation lag]** pages for old nodes aren't freed until all snapshots referencing them complete.
*Mitigation*: long-running read-only transactions should be rare in RUMPS. The `max_concurrent` limit bounds the number of active snapshots. A "snapshot too old" error can be added if GC lag becomes problematic.

## Cross-Phase Decisions

### 18. WAL records key-level messages, not flush events

**Decision**: the WAL records individual key-level operations (`Set(key, value)`, `KillEntry(key)`) and `TxnCommit` markers. It does NOT record buffer-flush events or tree-structural operations (node splits, buffer cascades, etc.). Recovery replays the key-level records through the Bε-tree's `set_at`/`kill_at` path, which re-inserts messages into buffers and triggers flush cascades as needed.

**Why**: key-level recording matches the current WAL format (no format migration). Recovery is simple: replay each record as a `set_at`/`kill_at` call. The WAL is decoupled from tree internals (buffer sizes, ε parameter, flush order); changing any of those in the future does not require a WAL format migration. The tradeoff is that recovery re-does the buffering and flushing work, which is slower than directly reconstructing the tree structure, but recovery speed is not a primary concern for RUMPS.

**Alternatives considered**:
- *Flush-level recording* (record the resulting node states after flushes): faster recovery, but tightly couples the WAL format to tree internals (buffer capacity, flush cascade order, node layout). Any change to the Bε-tree parameters would require a WAL migration or versioned recovery logic. Can be added as an optimization later if recovery time becomes a problem.

## Deferred Tuning

- **ε parameter**: ε = 0.5 is the default (Decision 3). The right value for RUMPS's workload (hierarchical keys, variable-size values, mixed read/write) needs profiling with realistic data. This is a knob, not a design gap; the architecture is ε-agnostic.

## Additional Phase A Risks

**[`DeleteSubtree` prefix interaction during flush]** when a `DeleteSubtree(key=[1])` cascades into a child buffer that contains `Set(key=[1,"a"])`, the `DeleteSubtree` must annihilate the `Set` during the merge (Decision 5 specifies this). The implementation must do a prefix scan of the target buffer during merge, not just a point lookup. This is O(buffer_size) per `DeleteSubtree` message per flush step, but buffer sizes are small.
*Mitigation*: the prefix scan is bounded by `buf_capacity`. The buffered-writes spec explicitly requires this annihilation behavior (see "Message resolution within a batch").

## Additional Phase B Risks

**[Buffer memory under concurrent COW snapshots]** each active snapshot holds a root that may reference internal nodes with non-empty buffers. Under COW, two snapshots may hold different versions of the same logical node, each with its own buffer contents. Total buffer memory is bounded by `active_snapshots * modified_internal_nodes * buf_capacity * avg_entry_size`. For Phase A (single writer), this is trivially bounded. For Phase B, the `max_concurrent` transaction limit bounds `active_snapshots`, and epoch-based GC ensures old versions are reclaimed promptly. No global memory pressure flush is needed initially; if profiling shows buffer memory growing unexpectedly, a pressure flush (force cascade on the largest buffers) can be added without changing the architecture.
