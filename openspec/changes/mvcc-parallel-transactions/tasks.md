## Phase A: COW MVCC

### A1. COW B-tree foundations

- [ ] A1.1 Remove `NodeCache::modify` and `NodeCache::try_modify`; add `NodeCache::clone_node(id) -> Result<(NodeId, Arc<Node>)>` that clones the node, allocates a new `NodeId`, inserts the clone, and returns both
- [ ] A1.2 Rewrite `BTree::set_at_node` to use COW: each node on the insertion path is cloned to a new `NodeId`; unmodified children keep their original IDs
- [ ] A1.3 Rewrite B-tree split logic under COW: `split_child` produces two new `NodeId`s for the halves and a new parent entry; original pre-split node is untouched
- [ ] A1.4 Rewrite `BTree::kill_internal` / `remove_prefix_range` to use COW: each modified node on the deletion path is cloned; merge/rebalance produces new `NodeId`s
- [ ] A1.5 Rewrite `BTree::ensure_ancestors` to use COW (ancestor creation during hierarchical `set`)
- [ ] A1.6 Update `BTree::shrink_root_chain` and `update_ancestors_after_kill` for COW (return new root chain without mutating existing nodes)
- [ ] A1.7 Verify all existing B-tree unit tests pass with the COW implementation (no behavioral change, only structural)

### A2. Snapshot isolation wiring

- [ ] A2.1 Add epoch counter to `TransactionManager` (atomic `u64`, incremented on each `register`)
- [ ] A2.2 Populate `Snapshot::roots` from `Database::roots` at `TransactionBuilder::start`; record epoch in `Snapshot`
- [ ] A2.3 Add per-transaction mutable root map (`txn_roots: HashMap<Name, NodeId>`) to `Transaction`, initialized from `Snapshot::roots`
- [ ] A2.4 Reroute `Transaction::get` (and `data`, `order`, `query`, `collect`) to resolve roots from `txn_roots` instead of `Database::roots`
- [ ] A2.5 Reroute `Transaction::commit` to call `btree.set_at()` / `btree.kill_at()` directly against the private root chain, threading the returned root through sequential calls per-global; do NOT go through `Database::set_with_txn` / `kill_with_txn` (which touch shared roots)
- [ ] A2.6 Refactor or remove `Database::set_with_txn` / `kill_with_txn`: either remove them entirely (if the commit path no longer needs them) or refactor to accept/return a root `NodeId` without touching `Database::roots`
- [ ] A2.7 Verify snapshot isolation: test that a transaction does not see writes committed after it started

### A3. Commit protocol

- [ ] A3.1 Restructure `Transaction::commit` to follow the revised protocol:
  1. Apply buffered writes to private COW roots (direct B-tree calls)
  2. `validate_and_record` (key-level conflict detection)
  3. WAL append: `Set`/`KillEntry` records + `TxnCommit`
  4. WAL sync
  5. Batched atomic root swap (single `Database::roots` write-lock acquisition; CAS per modified global)
  6. Register old roots for GC
  7. Flush committing transaction's COW pages
  8. Complete transaction in `TransactionManager`
  9. GC pass
- [ ] A3.2 Implement batched root swap: acquire `Database::roots` write lock once, iterate modified globals, CAS each from snapshot root to COW root; on any failure, release lock and fail with `WriteConflict`
- [ ] A3.3 Track per-transaction dirty `NodeId` set (nodes created by COW during this transaction)
- [ ] A3.4 Scope `flush_with_txn` to flush only the committing transaction's dirty node set, not the global `DirtyPageTracker`
- [ ] A3.5 Verify concurrent commits to disjoint globals succeed in parallel (integration test)
- [ ] A3.6 Verify concurrent commits to the same global with overlapping keys produce a write conflict (integration test)
- [ ] A3.7 Verify crash recovery: WAL replay reconstructs committed COW trees correctly after crash between WAL sync and page flush

### A4. Garbage collection

- [ ] A4.1 Add GC queue structure: `Vec<GcCandidate>` behind a lock on `TransactionManager` (or a new `GcManager`)
- [ ] A4.2 Implement diff-walk: given `old_root` and `current_root`, walk both trees in parallel, stop at shared `NodeId`s, collect `NodeId`s reachable only from `old_root`
- [ ] A4.3 Implement `reclaim`: deallocate collected exclusive nodes from `NodeCache` and (for disk-backed trees) from `NodeAllocator`
- [ ] A4.4 Integrate GC trigger at end of `Transaction::commit` (after flush), reclaiming candidates older than the oldest active snapshot's epoch
- [ ] A4.5 Test GC: verify nodes exclusive to an old root are deallocated after all referencing snapshots end; verify shared nodes are preserved

### A5. Integration and regression

- [ ] A5.1 Run full existing test suite; fix any regressions from the COW / snapshot changes
- [ ] A5.2 Add concurrent transaction stress test: N transactions writing to M globals with controlled overlap; verify no data corruption
- [ ] A5.3 Benchmark single-transaction write throughput before and after; verify no regression
- [ ] A5.4 Benchmark concurrent transaction throughput (N parallel writers to disjoint globals); verify improvement over baseline

## Phase B: Bε-tree (Write-Optimized B-tree)

### B1. Node buffer infrastructure

- [ ] B1.1 Add `Message` enum to `node.rs`: `Set(NodeData)`, `Delete`, `KillSubtree`
- [ ] B1.2 Add `buffer: SmallVec<[(Key, Message), N]>` field to `Node`; keep sorted by key
- [ ] B1.3 Update node serialization/deserialization in `page.rs` to include the buffer
- [ ] B1.4 Choose ε parameter (target ~0.5); derive pivot capacity and buffer capacity from `min_degree` and ε

### B2. Buffered write path

- [ ] B2.1 Implement `BTree::buffer_write(root, key, msg) -> NodeId`: insert message into root's buffer via COW (clone root, insert into buffer, return new root)
- [ ] B2.2 Implement `BTree::flush_buffer(node_id, child_idx) -> NodeId`: move messages destined for `child_idx` from parent buffer to child buffer via COW; recurse if child overflows
- [ ] B2.3 Rewrite `set_at` to use `buffer_write` instead of direct top-down insertion
- [ ] B2.4 Rewrite `kill_internal` to buffer a `KillSubtree` message instead of immediate subtree removal

### B3. Read path with message draining

- [ ] B3.1 Update `get_internal`: at each internal node, scan buffer for pending messages on the target key; most recent message wins
- [ ] B3.2 Update `data_internal`: same buffer scan for `$DATA` semantics
- [ ] B3.3 Update `collect_at` / cursor: at each level, merge the node's buffer entries with child iteration; this is the most complex change

### B4. Split/merge with buffers

- [ ] B4.1 Update `split_node`: partition buffer entries between the two halves based on the median pivot
- [ ] B4.2 Update merge/rebalance: combine buffers from merged siblings
- [ ] B4.3 Handle `KillSubtree` messages during flush cascade: a pending kill must annihilate `Set` messages for keys in its subtree within the same buffer

### B5. Integration

- [ ] B5.1 Verify all Phase A tests pass with the Bε-tree backend
- [ ] B5.2 Benchmark write throughput: N inserts, batch inserts, mixed read/write; compare Phase A vs Phase B
- [ ] B5.3 Benchmark read throughput: point reads and range scans; quantify overhead of buffer scanning
- [ ] B5.4 Tune ε parameter based on benchmark results
- [ ] B5.5 Update WAL strategy if needed (key-level vs buffer-level recording)
