## Phase 0: Engine (structure-independent)

Phase 0 lands before any tree-structure work so that Phase A is measured against an honest baseline.

### P0.1 Baseline capture

- [ ] P0.1.1 Add benchmarks for: random single-key writes; bulk commit (`10^4` keys in one transaction); `@kill` of a `10^5`-entry subtree; point reads; `order` loop over `10^5` siblings; `data`; range scan of `10^5` entries
- [ ] P0.1.2 Each benchmark runs in two configurations: memory-resident, and with a dataset deliberately larger than `max_memory_bytes` (the latter is the configuration the gates are judged on)
- [ ] P0.1.3 Record the pre-change numbers in the change directory as the Phase 0 baseline

### P0.2 Intra-transaction ordering

Lands before the batch work: `Batch::build` depends on it, and the Bε-tree's tombstone resolution is specified in terms of it.

- [ ] P0.2.1 Change `Transaction::writes` to `BTreeMap<(Name, Key), (Tick, WriteOp)>` with a per-transaction `Tick` counter incremented on every `set`, `delete`, and `kill`; remove `deleted_subtrees` and fold `KillSubtree` into the buffer with its tick
- [ ] P0.2.2 Resolve buffered reads by tick in `Transaction::get`, `data`, `order`, `query`, and `collect`; a buffered write no longer unconditionally outranks a buffered kill of its ancestor
- [ ] P0.2.3 Verify `@set ^A{1, "x"} 1` then `@kill ^A{1}` leaves `^A{1, "x"}` absent, inside the transaction and after commit; verify the reverse order leaves it present; verify nested kills
- [ ] P0.2.4 Expect existing tests that assert "buffered sets after kills are visible" to fail; they encode the bug, so update them and record the semantic change in the commit message

### P0.3 Batch apply at commit

- [ ] P0.3.1 Add `Batch { entries, tombstones, lsn }` with `Batch::build(lsn, writes)` as its only constructor, upholding: entries sorted by key and deduplicated, tombstones sorted and disjoint, one `lsn` for the batch, and the tick resolution from P0.2; in Phase 0 the key fields are `Key`, becoming `EncodedKey` in A1
- [ ] P0.3.2 Add `BTree::apply_batch(&self, root: NodeId, batch: &Batch) -> Result<NodeId>`; in Phase 0 this walks the tree once per batch. The parameter is **not** `&[BufferEntry]`: a subtree delete is not a point message and cannot be expressed as one
- [ ] P0.3.3 Rewrite `Transaction::commit` to build one `Batch` per global and make one `apply_batch` call per global
- [ ] P0.3.4 Remove the per-key streaming through `Database::set_with_txn` / `kill_with_txn`; refactor or remove those methods
- [ ] P0.3.5 Verify a transaction with `N` writes to one global performs one root modification, not `N`
- [ ] P0.3.6 Verify a transaction that kills `^A{ 1 }` and sets `^A{ 2 }` produces one entry and one tombstone

### P0.4 WAL-only commit durability

- [ ] P0.4.1 Split `FileStorageEngine::flush_with_resolver` into `checkpoint()` (dirty data pages, changed bitmap pages, registry chain, data fsync, `WalRecord::Checkpoint`) and remove all of it from the commit path
- [ ] P0.4.2 Add a background checkpointer task with an interval and a dirty-page high-water trigger; `Database::flush` remains available for explicit flush and close
- [ ] P0.4.3 Add dirty **bitmap page** tracking to `DirtyPages`; `flush_metadata` writes only changed bitmap pages instead of serializing and rewriting the whole bitmap
- [ ] P0.4.4 Move registry writes off the commit path (`update_root` no longer calls `registry_insert`); the registry is written at checkpoint and roots between checkpoints are re-derived by WAL replay
- [ ] P0.4.5 Move blocking `read_exact_at` / `write_all_at` calls out of `async fn`s into `spawn_blocking`
- [ ] P0.4.6 Verify a commit performs exactly one fsync (the WAL), asserted via a counting test harness, not just measured
- [ ] P0.4.7 Verify recovery after a crash between commit and checkpoint reconstructs all committed state

### P0.5 Redo-only WAL

- [ ] P0.5.1 Remove `old: Option<NodeData>` from `WalRecord::Set`; bump the WAL format version
- [ ] P0.5.2 Remove the pre-write `get_internal` descent that existed only to capture `old`
- [ ] P0.5.3 Replace `WalRecord::KillEntry` (one record per deleted key) with `WalRecord::KillSubtree { txn_id, name, key }`; update recovery to replay it through `kill_at`
- [ ] P0.5.4 Remove the `collect_at` subtree walk from the kill path; a `@kill` no longer reads its subtree to log it
- [ ] P0.5.5 Add `Lsn(u64)` as a newtype; add `WalWriter::append_batch(&[WalRecord]) -> Result<Lsn>`: one channel round trip and one reply per commit instead of per record
- [ ] P0.5.6 Assign the commit LSN **inside** `append_batch`, at the log's ordering point, stamp it into the records written, and return it; there is no separate LSN counter read before the append, so the log order, the `seq` the tree resolves by, and the order recovery replays in are one order
- [ ] P0.5.7 Have recovery read the `Lsn` back from each record rather than inferring it from replay position; verify a replayed database resolves every key exactly as it did before the crash
- [ ] P0.5.8 Verify `@kill` of a `10^5`-entry subtree writes one WAL record

### P0.6 Cursor-based `order` and `query`

- [ ] P0.6.1 Reimplement `order_internal` on `Cursor` (seek once, then advance) instead of `find_successor_with_prefix` per step; remove `order_skip_same`'s repeated descents
- [ ] P0.6.2 Reimplement `query_internal` on `Cursor`
- [ ] P0.6.3 Verify an `order` loop over `N` siblings performs `O(N)` total node accesses, not `O(N * height)`

### P0.7 Root map and conflict validation

- [ ] P0.7.1 Change `Database::roots` from `Arc<RwLock<BTreeMap<Name, NodeId>>>` to `ArcSwap<Arc<BTreeMap<Name, NodeId>>>`; reads take no lock; installation is a copy-on-write replace under a commit mutex
- [ ] P0.7.2 Replace `validate_and_record`'s global write lock and retained per-transaction `HashSet<(Name, Key)>` with a sharded `DashMap<u64, TransactionTimestamp>` keyed by a `64`-bit fingerprint of `(name, key)`
- [ ] P0.7.3 Replace `cleanup_old_commits`'s per-commit scan of the active map with an incrementally maintained watermark swept by a background task
- [ ] P0.7.4 Record the write set for **every** committing transaction regardless of `ConflictStrategy`; `Overwrite` skips validation only. Verify an `Overwrite` commit still causes a concurrent `Abort` transaction writing the same key to conflict
- [ ] P0.7.5 Add `ConflictStrategy::AbortOnKill`; retain committed kill keys with their LSNs alongside the fingerprint map, reclaimed by the same watermark sweep
- [ ] P0.7.6 Under `AbortOnKill`, fail validation when a kill committed after the snapshot covers a key in the write set, or when this transaction's kill covers a key written by a transaction that committed after its snapshot. In Phase 0 "covers" is `key.starts_with(killed)`; A1 replaces it with a range comparison on `EncodedKey`, which is the same predicate on the encoded form
- [ ] P0.7.7 Verify conflict detection still rejects overlapping writes and admits disjoint ones; verify validation does no allocation per key; verify `Abort` and `AbortOnKill` do identical work when no kill has committed

### P0.8 Phase 0 gate

- [ ] P0.8.1 Run the full test suite
- [ ] P0.8.2 Re-run P0.1 benchmarks; record the Phase 0 numbers as the Phase A baseline
- [ ] P0.8.3 Confirm no read-path regression against the pre-change baseline

## Phase A: Bε-tree (Write-Optimized B-tree)

### A1. Key encoding and node capacity

- [ ] A1.1 Add `EncodedKey(SmallVec<[u8; 48]>)` and `EncodedKeyRef<'a>(&'a [u8])` in `rumps-types`, with `Ord` derived from byte order alone, plus `Key::encode` / `Key::decode`. Not a bare `Vec<u8>`: the newtype is what keeps `Ord` on `EncodedKey`, `memcmp` on its bytes, and `Ord` on `Key` a single relation
- [ ] A1.1a Encode per variant: `Boolean` as one byte; `Number` as the order-preserving `8`-byte `f64` form (sign bit flipped when positive, all bits inverted when negative) with `NaN` canonicalized to one bit pattern and sorting above all finite values to match `OrderedFloat`; `Char` as UTF-8; `String` escaped (`0x00` to `0x00 0xFF`) and terminated (`0x00 0x00`); `Json` as the escaped, terminated encoding of `Value::to_string()`, which is what `Ord for Subscript` compares. Keep the `serde_json` `preserve_order` feature off so that rendering stays canonical
- [ ] A1.1b Add `EncodedKey::prefix_successor`: the shortest byte string greater than every extension of the receiver, formed by incrementing the last byte below `0xFF` and truncating
- [ ] A1.2 Property tests, landed **before** any tree code depends on the encoding:
  - order-preserving: `enc(a).cmp(enc(b)) == a.cmp(b)` over every pair of subscript types, including `Number` across the integer/float boundary (`-10 < 0 < 1.5 < 10 < 100`), `NaN`, empty strings, strings containing `0x00`, and nested JSON
  - round trip: `decode(encode(k)) == k` for the same corpus
  - prefix-free: no encoded subscript is a byte-prefix of a different one; assert specifically that `enc(["AB"])` does not prefix `enc(["ABC"])`
  - prefix-closed: `enc(a)` prefixes `enc(b)` **iff** `b` is a descendant of `a`; assert `enc(["AB"])` prefixes `enc(["AB","X"])` and not `enc(["ABC"])`
  - `prefix_successor` bounds the subtree exactly: every extension of `enc(k)` is strictly below it, and nothing outside the subtree falls in `[enc(k), prefix_successor(enc(k)))`
- [ ] A1.2a Change `Batch`'s key fields (`BufferEntry.key`, `Tombstone.start` / `end`) from `Key` to `EncodedKey`; switch the `AbortOnKill` covering predicate from `starts_with` to the range comparison
- [ ] A1.3 Store node pivots and leaf keys front-coded (shared-prefix length plus suffix); add a slotted page layout written by `memcpy`, retiring `encode_node`'s bincode plus LZ4 per page
- [ ] A1.4 Add contiguous extent allocation to `PageAllocator`; a node occupies `NODE_PAGES` contiguous pages (default `16`, giving `64KB` nodes); `NodeId` continues to name the extent's first `PageId`
- [ ] A1.5 Derive capacity from bytes, not `min_degree`: `pivot_budget = e * usable_node_bytes` and `buffer_budget = (1 - e) * usable_node_bytes`, stored on `BTree`; `min_degree` is retained **only** as the underflow invariant (a node keeps at least `min_degree - 1` pivots); default `e = 0.5`
- [ ] A1.6 Retune `Node::INLINE_CAP` so a typical node at the new fanout does not heap-spill
- [ ] A1.7 Verify: a `64KB` node holds on the order of `10^3` buffer entries, not `5`; assert the entry count in a test so a capacity regression is caught

### A2. Node buffer and tombstone infrastructure

- [ ] A2.1 Add `Message` enum to `node.rs`: `Set(NodeDataRef)`, `Delete`; subtree deletion is **not** a message variant
- [ ] A2.2 Add `NodeDataRef`: either an inline `Value` (below `INLINE_VALUE_MAX`, default `256` bytes) or a `BlobId` naming an overflow extent; add blob extent allocation, read, and free
- [ ] A2.2a Uphold the blob ownership invariant: a `BlobId` is referenced by exactly one buffer entry or leaf value per tree version. Flush moves a `Set`, split partitions entries, tombstone fan-out copies only tombstones (which carry no `NodeDataRef`), and a COW clone copies a reference into a version that supersedes the original. No operation duplicates a reference
- [ ] A2.3 Add `BufferEntry { key: EncodedKey, msg: Message, seq: Lsn }`; `seq` is the commit LSN returned by `append_batch`, not a per-transaction counter and not a bare `u64`, so ordering is total across transactions and identical in recovery
- [ ] A2.4 Add `Tombstone { start: EncodedKey, end: EncodedKey, seq: Lsn }`, the half-open range `[enc(k), prefix_successor(enc(k)))` covering a killed subtree
- [ ] A2.5 Add `buffer: SmallVec<[BufferEntry; _]>` (sorted by `(key, seq)`) and `tombstones: SmallVec<[Tombstone; _]>` to `Node`; leaf nodes always have both empty
- [ ] A2.6 Account buffer occupancy in **bytes** against `buffer_budget`, never as an entry count
- [ ] A2.7 Update node serialization to include both fields; empty collections serialize as length `0`
- [ ] A2.8 Add `Node::buffer_merge(&mut self, entries: &[BufferEntry])`: a single sorted merge, `O(B + k)`; do **not** provide a per-entry sorted insert (that is `O(B)` per message and `O(B^2)` per buffer fill). The merge must not assume the incoming `seq` exceeds every `seq` already present; commits reach a global's apply lock in arbitrary order
- [ ] A2.9 Add `Node::buffer_scan(&self, key) -> Option<&BufferEntry>` (binary search, highest `seq` among matches)
- [ ] A2.10 Add `Node::covering_tombstone(&self, key) -> Option<Lsn>`: the highest `seq` of any tombstone range covering `key`; returns immediately when `tombstones` is empty
- [ ] A2.11 Add `Node::buffer_range(&self, start, end) -> &[BufferEntry]`
- [ ] A2.12 Verify all existing tests still pass (both collections are empty everywhere; no behavioral change yet)

### A3. Buffered write path

- [ ] A3.1 Reimplement `BTree::apply_batch` for the Bε-tree: modify the root node once, sorted-merge the batch's entries into its buffer, append its tombstone ranges, then flush if either budget is exceeded
- [ ] A3.2 Derive ancestor messages from the batch: for each written key emit `Set(prefix, NodeData::with_descendants())` for each proper prefix, then deduplicate; this involves **no tree access**; a transaction writing `10^3` keys under `^A{123}` contributes one ancestor message, not `10^3`
- [ ] A3.3 Implement `BTree::flush_buffer(&self, node_id) -> Result<NodeId>`: handle tombstones first, then point messages
- [ ] A3.4 Tombstone handling during flush: a tombstone whose range **fully covers a child's pivot range** removes that child pointer and frees the whole subtree without pushing the message down; a tombstone **partially overlapping** children is copied into each overlapped child's tombstone list (it fans out; it does not select one child); a tombstone reaching a leaf removes the covered keys
- [ ] A3.5 Point-message partitioning: partition buffer entries by child via binary search on pivots; select the child with the largest partition **in bytes** (ties leftmost); move that partition to the child; merge into an internal child's buffer, or apply to a leaf's keys and values
- [ ] A3.6 Recurse when the receiving child's buffer exceeds its budget; propagate splits upward
- [ ] A3.7 Implement `BTree::apply_messages_to_leaf(&self, leaf_id, msgs) -> Result<NodeId>`: `Set` inserts or updates in sorted position, `Delete` removes, then check overflow and split, or underflow and signal merge
- [ ] A3.7a Enqueue `GcCandidate::Blob` wherever a `BlobId`'s single logical reference is dropped: a `Set` or `Delete` applied over a leaf value holding one, a merge or flush dropping a lower-`seq` `Set` superseded by a higher-`seq` one, and a tombstone removing a covered leaf key. Never free a blob extent inline; an older snapshot may still read the superseded version
- [ ] A3.8 Message resolution within a batch: highest `seq` wins per key; a covering tombstone suppresses a descendant `Set` **only when the tombstone's `seq` is strictly higher**. Both intra-transaction kill orderings are already settled by `Batch::build` (P0.2), so equal `seq` means the `Set` survives and `@set` then `@kill` never reaches the tree as a pair; blanket annihilation of descendants is incorrect
- [ ] A3.9 Rewrite `BTree::set_at` as a single-entry `apply_batch`; rewrite `BTree::kill_at` to append a tombstone range
- [ ] A3.10 Remove `set_at_node`, `insert_non_full`, `insert_non_full_with_data`, and the direct-traversal parts of `set_internal`
- [ ] A3.11 Remove `kill_internal`, `remove_prefix_range`, and their helpers
- [ ] A3.12 Remove `ensure_ancestors` and `update_ancestors_after_kill`; `has_descendants` becomes conservative ("may have descendants"), verified lazily by `data` rather than cleared eagerly on delete
- [ ] A3.13 Verify existing B-tree tests pass: single-key insert, bulk insert, splits at multiple levels, insert into empty tree, duplicate key update

### A4. Read path with buffer and tombstone resolution

- [ ] A4.1 Update `BTree::get_internal`: at each internal node, check `covering_tombstone(key)` (one branch when `tombstones` is empty), then `buffer_scan(key)`; a `Set` with `seq` above any covering tombstone returns its value, a `Delete` or a higher-`seq` covering tombstone returns `None`, both terminating the descent; otherwise descend, carrying the highest covering tombstone `seq` down so the check is done once per level
- [ ] A4.2 Update `BTree::data_internal`: resolve the value component as in A4.1; a resolved `Set` with `has_descendants = false` reports no descendants; a resolved `Set` with `has_descendants = true` is confirmed by a **single bounded prefix probe** (one cursor seek to the first key after `key` prefixed by `key`), because the flag is conservative; a highest-`seq` covering tombstone reports `0`; do **not** prefix-scan every buffer on the path
- [ ] A4.3 Change `StackEntry` to hold `Arc<Node>` (pinning the node), an index `Range` naming the in-range window of its buffer, a merge position within that window, and the highest covering tombstone `seq` inherited from above; it loses `Copy`. Do **not** hold a borrowed `&[BufferEntry]`: the entries live in an `Arc<Node>` owned by the `NodeCache`, which B2 makes evictable, so a borrow cannot be held across a scan's await points
- [ ] A4.3a Merge buffer entries with child-subtree entries in sorted order; buffer entries win on key collisions by `seq`; `Delete` suppresses the matching key; a tombstone suppresses every key in its range with lower `seq`
- [ ] A4.4 Confirm `order_internal` and `query_internal` (already on `Cursor` from P0.6) inherit buffer and tombstone resolution with no separate implementation
- [ ] A4.5 Verify: point reads return values held only in a buffer
- [ ] A4.6 Verify: point reads return `None` for a buffered `Delete` over a live leaf key
- [ ] A4.7 Verify: point reads return `None` under a covering tombstone, and return the value when a higher-`seq` `Set` overrides it
- [ ] A4.8 Verify: range scans merge buffered entries with leaf entries in the correct order, and tombstones suppress whole ranges
- [ ] A4.9 Verify: `order` and `query` skip buffered-deleted and tombstoned siblings, and see buffered-only siblings
- [ ] A4.10 Verify: `data` reports `has_descendants` when descendants exist only as buffered `Set` messages, and `0` under a covering tombstone
- [ ] A4.11 Verify: the per-level read cost is one binary search when `tombstones` is empty (assert no prefix-probe loop on the common path)

### A5. Split and merge

- [ ] A5.1 Update split: buffer entries below the split pivot go left, the rest go right; tombstone ranges are clipped at the pivot and copied to whichever halves they still overlap
- [ ] A5.2 Update merge/rebalance: sorted-merge buffers, concatenate tombstone lists; cascade immediately if the merged buffer exceeds its budget
- [ ] A5.3 Update `shrink_root_chain`: flush or hand down the root's buffer and tombstones before collapsing
- [ ] A5.4 Verify: after a split no buffer entry appears in both halves, and no tombstone range is lost or widened
- [ ] A5.5 Verify: merged buffers are sorted and respect `seq` ordering

### A6. Phase A gate

- [ ] A6.1 Run the full test suite
- [ ] A6.2 Add targeted Bε-tree tests: write `N` keys then read all back (unflushed, resolved from buffers); write enough to trigger cascades then read all back; interleave writes and reads; write then `@kill` then read; write, flush, write more, verify both leaf and buffer values; range scan spanning buffers and leaves; `data` with ancestors only in buffers; `@kill` covering whole children (pivot-level subtree drop); large values via blob extents; both intra-transaction kill orderings from P0.2 re-verified through the buffered path; a batch stamped with a lower `Lsn` merged after one stamped higher
- [ ] A6.3 Re-run the P0.1 benchmarks on the **larger-than-memory** configuration against the Phase 0 baseline and meet every gate below; Phase A does not land otherwise, because behavioral specs cannot catch a performance inversion:
  - Random single-key write throughput: at least `3x`
  - Bulk commit throughput (`10^4` keys per transaction): at least `3x`
  - `@kill` of a `10^5`-entry subtree: at least `10x`
  - Point read: no worse than `10%` slower
  - `order` loop over `10^5` siblings: no worse than `5%` slower
  - `data`: no worse than `10%` slower
  - Range scan of `10^5` entries: no worse than `10%` slower

## Phase B: COW MVCC

### B1. COW node operations

- [ ] B1.1 Remove `NodeCache::modify` and `NodeCache::try_modify`; add `NodeCache::clone_node(id) -> Result<(NodeId, Node)>` (load, clone, allocate a fresh `NodeId`, return both for mutation before re-insertion)
- [ ] B1.2 Rewrite `apply_batch` for COW: clone the root once per global per commit, merge the batch into the clone's buffer, insert, return the new `NodeId`
- [ ] B1.3 Rewrite `flush_buffer`, `apply_messages_to_leaf`, split, merge/rebalance, and `shrink_root_chain` for COW; every modified node gets a fresh `NodeId` and originals are untouched
- [ ] B1.4 Track the per-transaction dirty node set, and filter it to nodes reachable from the **final** root per global; nodes superseded within the same commit are deallocated, never flushed
- [ ] B1.5 Verify all existing tests pass with COW
- [ ] B1.6 Verify: after a write the original root `NodeId` still resolves to the pre-write state and the new root to the post-write state
- [ ] B1.7 Verify: a commit with `N` writes to one global allocates one node (plus cascade nodes), not `N`

### B2. `NodeCache` eviction

- [ ] B2.1 Track clean and dirty nodes separately in `NodeCache`; enforce `max_memory_bytes` (currently only surfaced via `has_memory_limit()`)
- [ ] B2.2 Evict clean nodes (re-readable from disk) under a CLOCK or segmented-LRU policy; pin dirty nodes until the checkpointer writes them
- [ ] B2.3 Verify: a working set larger than `max_memory_bytes` does not grow the cache without bound, and dirty nodes are never evicted before being written

### B3. Snapshot isolation and rebase

- [ ] B3.1 Add an epoch counter to `TransactionManager` (atomic `u64`, advanced on each `register`)
- [ ] B3.2 Populate `Snapshot::roots` at `TransactionBuilder::start` from a single `ArcSwap` load (no lock, no clone); record the epoch
- [ ] B3.3 Route `Transaction::get`, `data`, `order`, `query`, and `collect` through the snapshot roots; reads never consult the live root map
- [ ] B3.4 Add a per-global apply lock (sharded by `Name`)
- [ ] B3.5 Implement rebase-on-current-root: at commit, per modified global, take the apply lock, read the **current** root, `apply_batch` against it, and install the result; a root that moved since the snapshot is **not** a conflict, because `validate_and_record` has already established there is no write-write conflict and a batch applies identically to any root
- [ ] B3.6 Do **not** implement a snapshot-root CAS, and do not add `ConflictStrategy::Merge`; both exist only to work around the serialization that rebasing removes
- [ ] B3.7 Verify snapshot isolation: a transaction does not see writes committed after it started
- [ ] B3.8 Verify: two transactions writing **disjoint keys in the same global** both commit; neither aborts
- [ ] B3.9 Verify: two transactions writing the **same key** conflict, and the loser retries or aborts per `ConflictStrategy`

### B4. Commit protocol

- [ ] B4.1 Restructure `Transaction::commit`:
  1. Build one `Batch` per global from the write buffer (tick resolution from P0.2); derive ancestor messages; write blob extents for large values
  2. Validate and record the write set (fingerprint lookups, plus kill ranges under `AbortOnKill`)
  3. WAL `append_batch`: redo records plus `TxnCommit`; the append assigns and returns the commit LSN, which is stamped into each `Batch`
  4. WAL sync
  5. Per modified global: apply lock, read current root, `apply_batch`, install into the `ArcSwap` map, queue `GcCandidate::Root` for the old root
  6. Mark completed; deallocate COW nodes superseded within this commit
- [ ] B4.2 Confirm no data-page flush, bitmap write, registry write, or data fsync occurs on the commit path (from P0.4), and that no LSN counter is read before the append
- [ ] B4.3 Implement deferred flush cascades: buffer overflow queues a background cascade (run under the same per-global apply lock); a commit blocks on a cascade only when total buffer memory exceeds a high-water mark
- [ ] B4.4 Verify the apply critical section performs no disk I/O in the non-cascading case
- [ ] B4.5 Verify concurrent commits to disjoint globals succeed in parallel
- [ ] B4.6 Verify crash recovery: WAL replay after a crash between WAL sync and checkpoint reconstructs committed state
- [ ] B4.7 Verify: a crash before WAL sync leaves the shared tree untouched and orphans only reclaimable COW nodes

### B5. Garbage collection

- [ ] B5.1 Make `GcCandidate` an **enum**, not a struct with a flag:
  - `Root { name, root, epoch }`: a superseded version. Diff-walk against the global's current root; free exclusive nodes; **do not** free the blobs they reference, because those references moved into the current tree
  - `Subtree { root, epoch }`: a subtree dropped at a pivot. Free every node unconditionally (no diff-walk; nothing shares it) **and** free every blob those nodes reference, because they hold the last reference
  - `Blob { id, epoch }`: a blob whose single logical reference was dropped (A3.7a)
- [ ] B5.1a A commit pushes `Root` candidates and returns; a cascade that drops a covered child pushes `Subtree`. GC must have no code path that frees blobs for a `Root` candidate; that is the one direction that destroys live data
- [ ] B5.2 Maintain the oldest-active-snapshot watermark **incrementally** as transactions register and complete; do not recompute it by scanning the active map per commit
- [ ] B5.3 Implement the diff-walk for `Root`: walk `old_root` against the current root, stopping at any shared `NodeId` (same id means the whole subtree is shared), collecting exclusively reachable nodes
- [ ] B5.4 Implement `reclaim`: remove collected nodes from `NodeCache` and deallocate their extents via `NodeAllocator::deallocate`; free blob extents only from a `Blob` candidate or from a `Subtree` candidate's nodes. Do not determine blob liveness by searching the live tree; the ownership invariant (A2.2a) makes each blob reach the queue exactly once
- [ ] B5.5 Run GC on a **background task** draining the queue, not inline in `commit`
- [ ] B5.6 Reclaim orphaned COW nodes from failed commits via the transaction's dirty set
- [ ] B5.7 Test: exclusive nodes are deallocated once all referencing snapshots end; shared nodes are preserved
- [ ] B5.8 Test: GC is idempotent; a second run with no intervening commits reclaims nothing
- [ ] B5.9 Test both blob directions: kill a subtree of `100` out-of-line values and assert every extent returns to the allocator (no leak); overwrite one key's large value repeatedly, let GC retire the superseded roots, and assert the current value still reads back (no premature free)

### B6. Phase B gate

- [ ] B6.1 Run the full test suite
- [ ] B6.2 Concurrent stress test: `N` transactions across `M` globals with controlled overlap; verify no corruption and no spurious aborts on disjoint keys
- [ ] B6.3 Meet the Phase B gates against the Phase A baseline:
  - Single-transaction write throughput: no regression
  - `N` parallel writers to the **same** global: throughput scales with `N` up to the point of key-level conflict
  - Commit latency: exactly one fsync (the WAL), asserted
