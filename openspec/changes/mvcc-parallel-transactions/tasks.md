## Phase A: Bε-tree (Write-Optimized B-tree)

### A1. Node buffer infrastructure

- [ ] A1.1 Add `Message` enum to `node.rs`: `Set(NodeData)`, `Delete`, `DeleteSubtree`
- [ ] A1.2 Add `BufferEntry` struct to `node.rs`: `{ key: Key, msg: Message, seq: u64 }`; `seq` is a per-transaction monotonic counter that resolves ordering when multiple messages target the same key (highest `seq` wins)
- [ ] A1.3 Add `buffer: SmallVec<[BufferEntry; BUF_INLINE_CAP]>` field to `Node`; the buffer is always sorted by `(key, seq)`; leaf nodes always have an empty buffer (messages are applied directly at the leaf, never buffered there)
- [ ] A1.4 Derive buffer capacity and pivot capacity from `min_degree` and ε (default ε = 0.5); store these as fields on `BTree`, not per-node; `buf_capacity = (2 * min_degree - 1)` (same order as max keys; the exact formula `B^(1-ε)` can be refined later during tuning); add a `BUF_INLINE_CAP` const analogous to the existing `INLINE_CAP`
- [ ] A1.5 Update node serialization/deserialization in `page.rs` to include the `buffer` field; the serialized format is: existing fields (`keys`, `children`, `values`, `is_leaf`) followed by the buffer (a length-prefixed sequence of `BufferEntry`); empty buffers serialize as length 0
- [ ] A1.6 Add `Node::buffer_insert(&mut self, entry: BufferEntry)` method that inserts the entry into the buffer in sorted position (binary search for insertion point, then `SmallVec::insert`); this is a pure mutation method (Phase A still uses in-place mutation; COW wrapping happens in Phase B)
- [ ] A1.7 Add `Node::buffer_scan(&self, key: &Key) -> Option<&BufferEntry>` method that binary-searches the buffer for the given key and returns the entry with the highest `seq` if any match; returns `None` if no entry matches
- [ ] A1.8 Add `Node::buffer_range(&self, start: &Key, end: &Key) -> &[BufferEntry]` method (or equivalent iterator) that returns all buffer entries within the given key range, in sorted order
- [ ] A1.9 Verify all existing tests still pass (the `buffer` field is empty everywhere; no behavioral change yet)

### A2. Buffered write path

- [ ] A2.1 Implement `BTree::buffer_write(&self, root: NodeId, key: Key, msg: Message, seq: u64) -> Result<NodeId>`: load the root node, call `buffer_insert` with the new entry, check if the buffer exceeds capacity; if not, return the (now-modified) root; if overflow, call `flush_buffer` on the root and return the resulting root
- [ ] A2.2 Implement `BTree::flush_buffer(&self, node_id: NodeId) -> Result<NodeId>`: partition the node's buffer entries by child (binary-search each entry's key against the node's pivot keys to determine which child it belongs to); select the child with the largest partition; move those entries from the parent's buffer to the child:
  - If the child is a leaf: apply the messages directly to the leaf's `keys`/`values` arrays (see A2.3)
  - If the child is internal: merge the entries into the child's buffer (sorted merge); if the child's buffer overflows, recurse on the child
  - After flushing, if the child (leaf or internal) has split, propagate the split upward into the parent's pivot/children arrays
  - Return the (modified) node
- [ ] A2.3 Implement `BTree::apply_messages_to_leaf(&self, leaf_id: NodeId, msgs: &[BufferEntry]) -> Result<NodeId>`: apply a sorted batch of messages to a leaf node; for each message (in `seq` order per key):
  - `Set(data)`: if the key exists in the leaf, update its value; if not, insert the key+value in sorted position
  - `Delete`: if the key exists, remove it; if not, no-op
  - `DeleteSubtree`: remove the key and all keys in the leaf that are prefixed by this key
  - After applying all messages, check if the leaf overflows (too many keys) and split if needed; also check for underflow and signal merge if needed
  - Return the (modified) leaf
- [ ] A2.4 Implement message resolution: when multiple messages for the same key arrive in one batch, resolve by `seq` (highest wins); a `Delete`/`DeleteSubtree` with higher `seq` annihilates a preceding `Set`; a `Set` with higher `seq` overrides a preceding `Delete`; a `DeleteSubtree` with any `seq` annihilates all buffered `Set`/`Delete` messages whose keys are prefixed by the `DeleteSubtree`'s key (within the same batch)
- [ ] A2.5 Rewrite `BTree::set_at` to use `buffer_write` instead of calling `set_internal` -> `set_at_node` -> `insert_non_full_with_data`; the new path is: `set_at(root, key, value, ctx)` constructs a `Message::Set(NodeData)` and calls `buffer_write(root, key, msg, ctx.next_seq())`; return the new root
- [ ] A2.6 Rewrite `BTree::kill_at` to use `buffer_write` instead of calling `kill_internal` -> `remove_prefix_range`; the new path constructs a `Message::DeleteSubtree` and calls `buffer_write`
- [ ] A2.7 Remove the old direct-insertion code paths: `set_at_node`, `insert_non_full`, `insert_non_full_with_data`, `set_internal` (the parts that do direct tree traversal; some coordination logic may remain)
- [ ] A2.8 Remove the old direct-deletion code paths: `kill_internal`, `remove_prefix_range`, and their helper methods
- [ ] A2.9 Remove `ensure_ancestors` and `update_ancestors_after_kill`; ancestor (`has_descendants`) maintenance is now handled during message application at flush time (see A2.3 and A2.10)
- [ ] A2.10 Implement ancestor maintenance at flush time: when applying a `Set` message to a leaf and the key has parent prefixes that don't yet have entries in the tree, inject `Set(NodeData::with_descendants())` messages for those prefixes into the appropriate parent node's buffer (or apply directly if the parent is the node currently being flushed); when a `Delete`/`DeleteSubtree` removes the last descendant of a key, clear the ancestor's `has_descendants` flag during the same flush pass
- [ ] A2.11 Verify all existing B-tree tests pass with the new buffered write path (no behavioral change, only structural); in particular: single-key insert, bulk insert, insert causing splits at multiple levels, insert into empty tree, insert duplicate key (update)

### A3. Read path with buffer resolution

- [ ] A3.1 Update `BTree::get_internal`: at each internal node on the read path, before descending to the child, call `buffer_scan(key)` on the node; if a matching entry is found, resolve it immediately:
  - `Set(data)`: return the data's value (do not descend further)
  - `Delete`: return `None` (the key has been deleted; do not descend further)
  - `DeleteSubtree`: return `None` (the key and all its descendants have been deleted)
  - If no match, descend to the child as usual
- [ ] A3.2 Update `BTree::data_internal` with the same buffer-scanning logic for `$DATA` semantics; at each internal node, check the buffer for messages targeting the requested key; for `$DATA`, additionally do a prefix scan on the buffer to check for descendant keys (any buffered `Set` message whose key is prefixed by the target key implies `has_descendants = true`; a `DeleteSubtree` at or above the target key implies no descendants)
- [ ] A3.3 Update `BTree::collect_at` / `Cursor`: at each level on the scan path, the cursor collects the buffer entries within the scan range (via `buffer_range`); during iteration, the cursor merges these buffer entries with the child subtree's entries in sorted order; buffer entries win on key collisions (by `seq`); `Delete` and `DeleteSubtree` messages suppress entries from the child subtree; `DeleteSubtree` additionally suppresses all child entries whose keys are prefixed by the delete key
- [ ] A3.4 Verify: point reads return correct values when the value is only in a buffer (not yet flushed to leaf)
- [ ] A3.5 Verify: point reads return `None` when a `Delete` message is buffered but the key still exists in the leaf
- [ ] A3.6 Verify: range scans correctly merge buffered entries with leaf entries, in the right order
- [ ] A3.7 Verify: `$DATA` returns correct `has_descendants` when descendants exist only as buffered `Set` messages
- [ ] A3.8 Verify: `$DATA` returns `0` when a `DeleteSubtree` is buffered for a key whose leaf still has the value and descendants

### A4. Split/merge with buffer partitioning

- [ ] A4.1 Update `split_child` (or equivalent split logic): when an internal node splits, partition its buffer entries between the two halves; all entries with keys < split pivot go to the left half, entries with keys >= split pivot go to the right half; the split is an O(buffer_size) scan (binary search for the pivot in the sorted buffer, then split the `SmallVec`)
- [ ] A4.2 Update merge/rebalance: when two sibling nodes merge, combine their buffers via sorted merge; the resulting buffer may overflow, in which case a flush cascade is triggered immediately on the merged node
- [ ] A4.3 Update `shrink_root_chain`: if the root has a single child and an empty buffer, collapse the root; if the root has a non-empty buffer, flush the buffer before collapsing (or move the buffer to the child if the child is the new root)
- [ ] A4.4 Verify: splits correctly partition buffer entries; after split, no entry appears in both halves
- [ ] A4.5 Verify: merges correctly combine buffers; the merged buffer is sorted and respects `seq` ordering

### A5. Integration and regression

- [ ] A5.1 Run the full existing test suite; fix any regressions from the Bε-tree conversion
- [ ] A5.2 Add targeted Bε-tree tests:
  - Write N keys, then read them all back (buffer not yet flushed; values should be found in buffers)
  - Write enough keys to trigger flush cascades, then read them all back (values should be in leaves)
  - Interleave writes and reads to verify buffer resolution at each level
  - Write, then `KILL`, then read to verify `DeleteSubtree` resolution from buffer
  - Write, flush (by filling buffer), write more, verify both old (leaf) and new (buffer) values are correct
  - Range scan with entries in both buffers and leaves
  - `$DATA` with ancestors only in buffers
- [ ] A5.3 Benchmark write throughput: N sequential inserts, N random inserts; compare against baseline (pre-Bε-tree)
- [ ] A5.4 Benchmark read throughput: N point reads after N writes; N range scans; compare against baseline; quantify the buffer-scanning overhead

## Phase B: COW MVCC

### B1. COW node operations

- [ ] B1.1 Remove `NodeCache::modify` and `NodeCache::try_modify` (15 call sites in `btree.rs`); add `NodeCache::clone_node(id: NodeId) -> Result<(NodeId, Node)>` that loads the node, clones it, allocates a new `NodeId` via `NodeAllocator`, inserts the clone at the new ID, and returns both the new ID and a mutable reference/owned copy for further mutation before re-insertion
- [ ] B1.2 Rewrite `buffer_write` for COW: instead of mutating the root node in-place (`cache.modify(root, |n| n.buffer_insert(...))`), call `clone_node(root)` to get a new root with a new `NodeId`, mutate the clone's buffer, insert it, and return the new `NodeId`
- [ ] B1.3 Rewrite `flush_buffer` for COW: each node modified during the cascade (the parent whose buffer is drained, the child that receives messages, any leaf that has messages applied) is cloned to a new `NodeId`; the original nodes are untouched
- [ ] B1.4 Rewrite `apply_messages_to_leaf` for COW: clone the leaf to a new `NodeId` before applying messages
- [ ] B1.5 Rewrite split logic for COW: `split_child` produces two new `NodeId`s for the halves and a new parent node with a fresh `NodeId`; the original pre-split node is untouched
- [ ] B1.6 Rewrite merge/rebalance for COW: merged node and updated parent get new `NodeId`s; originals untouched
- [ ] B1.7 Rewrite `shrink_root_chain` for COW: returns new root chain without mutating existing nodes
- [ ] B1.8 Verify all existing tests pass with COW (no behavioral change, only structural)
- [ ] B1.9 Verify: after a write, the original root `NodeId` still resolves to the pre-write state in the cache; the new root `NodeId` resolves to the post-write state

### B2. Snapshot isolation wiring

- [ ] B2.1 Add epoch counter to `TransactionManager` (atomic `u64`, incremented on each `register`)
- [ ] B2.2 Populate `Snapshot::roots` from `Database::roots` at `TransactionBuilder::start`; record epoch in `Snapshot`
- [ ] B2.3 Add per-transaction mutable root map (`txn_roots: HashMap<Name, NodeId>`) to `Transaction`, initialized from `Snapshot::roots`
- [ ] B2.4 Reroute `Transaction::get` (and `data`, `order`, `query`, `collect`) to resolve roots from `txn_roots` instead of `Database::roots`
- [ ] B2.5 Reroute `Transaction::commit` to call `btree.set_at()` / `btree.kill_at()` directly against the private root chain, threading the returned root through sequential calls per-global; do NOT go through `Database::set_with_txn` / `kill_with_txn` (which touch shared roots)
- [ ] B2.6 Refactor or remove `Database::set_with_txn` / `kill_with_txn`: either remove them entirely (if the commit path no longer needs them) or refactor to accept/return a root `NodeId` without touching `Database::roots`
- [ ] B2.7 Verify snapshot isolation: test that a transaction does not see writes committed after it started

### B3. Commit protocol

- [ ] B3.1 Restructure `Transaction::commit` to follow the revised protocol:
  1. Apply buffered writes to private COW roots (direct B-tree calls)
  2. `validate_and_record` (key-level conflict detection)
  3. WAL append: `Set`/`KillEntry` records + `TxnCommit`
  4. WAL sync
  5. Batched atomic root swap (single `Database::roots` write-lock acquisition; CAS per modified global)
  6. Register old roots for GC
  7. Flush committing transaction's COW pages
  8. Complete transaction in `TransactionManager`
  9. GC pass
- [ ] B3.2 Implement batched root swap: acquire `Database::roots` write lock once, iterate modified globals, CAS each from snapshot root to COW root; on any failure, release lock and fail with `WriteConflict`
- [ ] B3.3 Track per-transaction dirty `NodeId` set (nodes created by COW during this transaction); every `clone_node` call adds the new `NodeId` to this set
- [ ] B3.4 Scope `flush_with_txn` to flush only the committing transaction's dirty node set, not the global `DirtyPageTracker`
- [ ] B3.5 Verify concurrent commits to disjoint globals succeed in parallel (integration test)
- [ ] B3.6 Verify concurrent commits to the same global with overlapping keys produce a write conflict (integration test)
- [ ] B3.7 Verify crash recovery: WAL replay reconstructs committed COW trees correctly after crash between WAL sync and page flush

### B4. Garbage collection

- [ ] B4.1 Add GC queue structure: `Vec<GcCandidate>` behind a lock on `TransactionManager` (or a new `GcManager`); `GcCandidate` contains `name: Name`, `root: NodeId`, `epoch: u64`
- [ ] B4.2 Implement diff-walk: given `old_root` and `current_root`, walk both trees in parallel, stop at shared `NodeId`s (same `NodeId` in both trees means the entire subtree is shared), collect `NodeId`s reachable only from `old_root`
- [ ] B4.3 Implement `reclaim`: deallocate collected exclusive nodes from `NodeCache` and (for disk-backed trees) from `NodeAllocator` via `deallocate`, making those pages available for reuse
- [ ] B4.4 Integrate GC trigger at end of `Transaction::commit` (after flush), reclaiming candidates whose epoch is strictly less than the minimum epoch of all currently active snapshots
- [ ] B4.5 Test GC: verify nodes exclusive to an old root are deallocated after all referencing snapshots end; verify shared nodes (same `NodeId` reachable from both old and current root) are preserved
- [ ] B4.6 Test GC idempotency: running GC twice with no intervening commits reclaims nothing

### B5. Integration and regression

- [ ] B5.1 Run full existing test suite; fix any regressions from the COW / snapshot changes
- [ ] B5.2 Add concurrent transaction stress test: N transactions writing to M globals with controlled overlap; verify no data corruption
- [ ] B5.3 Benchmark single-transaction write throughput before and after COW; verify no regression vs Phase A baseline (COW on Bε-tree should be cheap; most writes only clone the root)
- [ ] B5.4 Benchmark concurrent transaction throughput (N parallel writers to disjoint globals); verify improvement over baseline (pre-COW serialized commits)
