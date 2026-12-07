## Context

The B-tree currently mutates shared nodes in-place via `NodeCache::modify` (`DashMap` + `Arc::make_mut`). All transactions share a single `roots: BTreeMap<Name, NodeId>` on `Database`. The `Snapshot` struct exists with a `roots: HashMap<Name, NodeId>` field but is always constructed empty. `set_at`/`kill_at` already return new root `NodeId`s (the API anticipates COW), but the underlying operations mutate nodes rather than creating new ones.

The WAL is already concurrent-safe (mpsc channel + group commit). Conflict detection (`validate_and_record`) is atomic under a write lock. The gap is between validation and the apply phase: two transactions that pass validation can race on B-tree mutations and root updates for the same global.

Separately, the transaction write buffer (`BTreeMap<(Name, Key), WriteOp>` plus a `deleted_subtrees` set) records no order between a `@kill` and writes to its descendants, so `@set ^A{1, "x"} 1` followed by `@kill ^A{1}` leaves `^A{1, "x"}` visible. That is wrong in MUMPS, and it is the premise the Bε-tree's tombstone resolution would otherwise be built on, so it is fixed in Phase 0 (Decision 1b) before the storage format changes.

This change is split into three phases:

- **Phase 0** (engine): changes that are independent of the tree structure and that dominate commit cost today; batch apply at commit, WAL-only commit durability with a background checkpointer, a redo-only WAL with logical subtree kills, cursor-based `order`/`query`, fingerprint-based conflict validation, and an `ArcSwap` root map. These establish the honest baseline the Bε-tree is measured against.
- **Phase A** (Bε-tree): replace the standard B-tree with a Bε-tree (fractal tree) that buffers writes at internal nodes. Changes the tree structure, the key encoding, and all traversal/mutation code, but not the concurrency model (still in-place mutation via `DashMap`).
- **Phase B** (COW MVCC): convert the Bε-tree from in-place mutation to copy-on-write, wire up snapshot isolation, add epoch-based GC, and revise the commit protocol for parallel commits.

## Goals / Non-Goals

**Goals:**

- Write-optimized storage: amortize per-key write cost from `O(height)` node writes to `O((log_{B^e} N) / (e * B^(1-e)))` I/Os, where `B` is the node's capacity **in entries**
- True snapshot isolation: each transaction reads from a frozen point-in-time view of the tree
- Parallel commits **within a single global**, not only across globals; MUMPS schemas concentrate all data in a handful of very large globals, so cross-global parallelism alone is close to worthless
- Commit latency bounded by one WAL fsync; no data-page writes, bitmap writes, registry writes, or data-file fsync on the commit path
- No read regression: point reads, `data`, `order`, `query`, and range scans must not regress measurably
- MUMPS-correct ordering: a `@kill` is ordered against writes to its descendants both within a transaction (by tick) and across transactions (by commit LSN), and the resolution is identical at runtime and after recovery
- Structural sharing (Phase B): unmodified subtrees are shared across snapshots via `Arc<Node>`, not copied
- Incremental: each phase leaves the system correct and testable independently

**Non-Goals:**

- Serializable isolation (snapshot isolation is the target; write skew is accepted)
- Cross-global atomic commits (each global's tree is independent; atomicity is per-global within a transaction, with the WAL providing crash-recovery atomicity across globals)
- Undo-based rollback (under COW an uncommitted transaction never touches the shared tree, so there is nothing to undo)

## Phase 0 Decisions

### 1. Batch apply at commit: one root modification per global per commit

**Decision**: the commit path applies a transaction's entire write set for a global as a **single batched operation**, not key by key. `BTree` gains:

```
apply_batch(&self, root: NodeId, batch: &Batch) -> Result<NodeId>
```

where `Batch` is a dedicated type, not a slice:

```
pub(crate) struct Batch {
    /// Point messages, sorted by `key`; at most one per key (see Decision 1b).
    entries: Vec<BufferEntry>,
    /// Subtree-delete ranges, sorted by `start`, non-overlapping.
    tombstones: Vec<Tombstone>,
    /// The commit LSN carried by every entry and tombstone in this batch.
    lsn: Lsn,
}
```

A `&[BufferEntry]` **cannot** express a commit, because a subtree delete is deliberately not a `Message` variant (Decision 7); a `@kill` is a `Tombstone`. The two collections must therefore travel together, and `Batch` is what carries the invariants the tree relies on: entries sorted and deduplicated by key, tombstones sorted and disjoint, and one `lsn` for the whole commit. `Batch::build(lsn, writes) -> Result<Batch>` is the only constructor, so an unsorted or multiply-keyed batch is unrepresentable rather than merely forbidden by prose.

In Phase 0 `apply_batch` walks the tree once per batch; in Phase A it becomes a single sorted merge into the root's buffer followed by at most one cascade.

**Phase 0 key representation**: in Phase 0, `BufferEntry.key` and `Tombstone.start` / `end` are `Key`, because the order-preserving encoding does not exist until Phase A (Decision 6). Phase A changes those three fields to `EncodedKey` and nothing else about `Batch`. The tasks sequence this explicitly; `BufferEntry` must not be specified in terms of `EncodedKey` before A1 lands it.

**Why**: `Transaction` already holds its writes in a `BTreeMap<(Name, Key), WriteOp>`, which is sorted and deduplicated by construction (`transaction.rs`). The current commit path streams them through `Database::set_with_txn` one at a time, which does `ensure_root` -> `get_internal` -> `set_at` -> `update_root` per key. Under COW that becomes one root clone, one page allocation, and one flushed page **per key**, of which all but the last are garbage before the commit completes. A `1000`-write transaction allocates `1000` root pages and flushes all `1000`.

Batching makes the cost `O(1)` root modifications per global per commit, and it is a prerequisite for Decision 15 (rebase on the current root), which requires the apply step to be short enough to hold a per-global lock across.

**Consequence**: the per-transaction dirty node set SHALL contain only nodes reachable from the **final** root for each global. Nodes superseded within the same commit are deallocated, never flushed.

### 1b. The write buffer records intra-transaction order

**Decision**: `Transaction::writes` becomes `BTreeMap<(Name, Key), (Tick, WriteOp)>`, where `Tick` is a per-transaction monotonic counter incremented on every `set` / `delete` / `kill`. `Transaction::deleted_subtrees` is removed; a `@kill` is just `WriteOp::KillSubtree` with its `Tick`. `Batch::build` resolves kill-versus-descendant ordering from the ticks, so the batch it produces needs no intra-commit disambiguation and the whole commit carries one `lsn`.

**Why**: this is a correctness bug in the current engine, and the rest of the plan silently depends on it being fixed.

The write buffer is keyed by `(Name, Key)`, so it deduplicates and orders writes to **the same key**. It records nothing about the order of a `@kill` relative to writes to its **descendants**, which are different keys. `Transaction::kill` inserts `KillSubtree` at the killed key and leaves every already-buffered descendant `Set` in place; `Transaction::get` then documents "buffered writes always take precedence (sets after kills are visible)". So today:

```
@set ^A{1, "x"} 1
@kill ^A{1}          ; must remove ^A{1, "x"}
```

leaves `^A{1, "x"}` visible both inside the transaction and after commit. That is wrong in MUMPS, where the two commands are ordered.

Decision 9 asserts the opposite premise: "the batch is built from the transaction's write buffer, which has already resolved the ordering, so the tombstone and the surviving `Set` carry the same `seq` and the `Set` wins by construction". That reasoning is only valid for `@kill` **then** `@set`. With a single `seq` per commit and "a tombstone suppresses only a strictly lower `seq`", `@set` then `@kill` resolves the same way as `@kill` then `@set`; the `Set` wins in both directions. Building the Bε-tree's tombstone resolution on top of that premise would bake a MUMPS semantic violation into the new storage format, which is the one thing a format change must not do.

**Resolution rule** in `Batch::build`, per `(name, killed_key)` with `WriteOp::KillSubtree` at tick `t`:

- a buffered descendant write with tick `< t` is **dropped** from the batch; the kill supersedes it
- a buffered descendant write with tick `> t` is **kept**; it survives the kill
- the kill itself becomes one `Tombstone` over the killed key's range

Nested kills resolve the same way, the inner kill being a descendant write of the outer. The result is a batch whose entries and tombstones are already mutually consistent, so every message in the commit can carry one `lsn` and the "strictly higher `seq` suppresses" rule in the tree never has to adjudicate two messages from the same transaction.

**Consequence**: `Transaction::get`, `data`, `order`, `query`, and `collect` resolve buffered reads by tick as well, so a transaction observes its own `@kill` the way MUMPS specifies. The `(Tick, WriteOp)` pair is what makes that possible; the fix is not expressible while the buffer stores a bare `WriteOp`.

### 2. WAL-only commit durability; background checkpointer

**Decision**: a commit's durability boundary is "WAL record appended and synced". The commit path SHALL NOT write data pages, allocator bitmap pages, registry pages, or fsync the data file. Those move to a background checkpointer that batches many commits and emits a `WalRecord::Checkpoint` when done.

`flush_with_resolver` is split:
- `checkpoint()`: flush dirty data pages, flush changed bitmap pages, flush the registry chain, fsync the data file, append `Checkpoint`
- the commit path calls neither

**Why**: `flush_with_resolver` (`engine/file.rs`) currently flushes dirty pages, then `flush_metadata` (which serializes and rewrites **every** bitmap page, not just changed ones), then `flush_registry_chain`, then `sync_all` on the data file; all of this on every commit, on top of the WAL fsync. Under COW it gets strictly worse: every commit allocates pages, so the bitmap changes every commit, and `update_root` writes the registry on every root change. This is the single largest term in commit latency today and it is pure redundancy; the WAL already makes the commit durable.

It is also what makes large Bε-tree nodes (Decision 5) affordable. Without this, a one-key commit rewrites an entire root node to disk.

**Supporting changes**:
- `DirtyPages` gains dirty **bitmap page** tracking so `flush_metadata` writes only changed bitmap pages
- the registry (the on-disk `name -> root` map) is written at checkpoint, not at commit; between checkpoints, recovery re-derives roots by replaying the WAL from the last checkpoint
- the blocking `read_exact_at` / `write_all_at` calls inside `async fn`s are moved to `spawn_blocking`; with large nodes they stall a tokio worker for correspondingly longer

**Alternatives considered**:
- *Keep per-commit page flush*: simple, but makes commit latency a function of node size and keeps an unnecessary fsync in the critical path.

### 3. Redo-only WAL; logical subtree kills; batch append

**Decision**: three changes to the WAL, all behind one format version bump:

- `WalRecord::Set` drops the `old: Option<NodeData>` field. Recovery is pure redo.
- `WalRecord::KillEntry` (one record per deleted key) is replaced by `WalRecord::KillSubtree { txn_id, name, key }`, a single logical record replayed through `kill_at`.
- `WalWriter` gains `append_batch(&[WalRecord]) -> Result<Lsn>`: one channel round trip and one reply per commit, returning the commit LSN assigned at the log's ordering point (Decision 9).

**Why**: `old` exists for undo on abort. Under COW with WAL-before-install, an aborted or crashed transaction never modified the shared tree, so undo is dead weight; and capturing `old` costs a **full root-to-leaf descent per write** in `set_with_txn`.

`KillEntry` is worse: `kill_with_txn` collects the entire subtree via `collect_at` before the kill, then emits one WAL record per entry. A `@kill` of a `10^6`-entry subtree reads `10^6` entries and writes `10^6` records; the Bε-tree's `DeleteSubtree` message makes the tree operation `O(1)` while the WAL path stays `O(subtree)`, defeating the point entirely.

`append` currently clones the record (a full `Name` + `Key` + `NodeData` clone) and does an mpsc send plus a oneshot round trip **per record**, so an `N`-write commit costs `N` task wakeups.

**Alternatives considered**:
- *Keep the undo fields for abort-time rollback*: unnecessary under COW, and the cost is paid on every write whether or not the transaction aborts.

### 4. `order` and `query` on `Cursor`; `ArcSwap` roots; fingerprint conflict validation

**Decision**: three independent hot-path fixes.

**`order`/`query`**: `order_internal` and `query_internal` are reimplemented on `Cursor` (seek once, then advance) instead of `find_successor_with_prefix`, which performs a fresh root-to-leaf descent per step; `order_skip_same` loops doing more of them. The idiomatic iteration pattern; repeatedly calling `db.order(&name, &prefix, Some(&last))` to walk successive subscripts; is therefore `O(height)` per step today and should be `O(1)` amortized. These are the hottest operations in real workloads.

**`Database::roots`**: `Arc<RwLock<BTreeMap<Name, NodeId>>>` becomes `ArcSwap<Arc<BTreeMap<Name, NodeId>>>`. Every read operation currently takes `roots.read().await`, a cache-line bounce per read under concurrency. With `ArcSwap`, snapshotting the root map is a single atomic load with no lock and no clone, and installing new roots is a copy-on-write replace under a commit mutex. The map holds one entry per global, so the replace is cheap.

**Conflict validation**: `validate_and_record` holds a single global write lock across an `O(recent_commits * |write_set|)` scan, retains a full `HashSet<(Name, Key)>` per committed transaction, and hashes `Key`s (which for a `Subscript::Json` allocates via `to_string()`). `cleanup_old_commits` then takes `active.read()` plus `committed.write()` on every commit. This is replaced by a sharded `DashMap<u64, TransactionTimestamp>` mapping a 64-bit fingerprint of `(name, key)` to the timestamp of the last transaction that wrote it. Validation becomes `O(|write_set|)` lock-free lookups; recording is `O(|write_set|)` lock-free inserts; reclamation is a watermark sweep on a background task. Fingerprint collisions cause spurious aborts, not lost updates, and at 64 bits are negligible.

**Why**: these three are the serialization points and per-operation constants that would otherwise cap the parallelism Phase B is buying.

### 4b. `ConflictStrategy` gains `AbortOnKill`; `Overwrite` records but does not validate

**Decision**: `ConflictStrategy` becomes three variants:

```
pub enum ConflictStrategy {
    #[default]
    Abort,          // key-level conflicts abort
    AbortOnKill,    // key-level conflicts, plus kill-range overlap, abort
    Overwrite,      // nothing aborts; last commit by LSN wins
}
```

`ConflictStrategy::Merge` is still **not** introduced; rebasing (Decision 18) removes the structural conflicts it existed to resolve.

**`Overwrite` skips validation but still records.** The fingerprint map is both the validation input and the record of who wrote what, so "skip validation" and "skip recording" are one line apart in an implementation and a plausible reading of the original "validation is skipped". They are not interchangeable: if an `Overwrite` transaction does not record its writes, a concurrent `Abort` transaction writing the same key sees no conflict and commits, and whichever applies second silently discards the other's update. The current implementation already records unconditionally; the spec has to say so, because the fingerprint rewrite is an opportunity to lose that.

**Why `AbortOnKill`**: key-level fingerprint validation cannot see a conflict between a `@kill` and an insert into the killed range; the two touch different keys. The `snapshot-isolation` spec documents the resolution (the later LSN wins, so the outcome matches commit order) and under snapshot isolation that is admissible, since every outcome corresponds to some serial order and write skew is an accepted non-goal. But for a MUMPS workload it is the one blind spot users are likely to be surprised by:

```
A: @kill ^ORDER{42}                 ; discharge the patient
B: @set ^ORDER{42, "ITEM", 7} "x"     ; add an item
```

Both commit. If `A` has the higher LSN the item vanishes; if `B` does, an item survives under a discharged order. Neither is corruption, and both are legal snapshot isolation, but a caller who wants to be told rather than guess currently has no way to ask.

`AbortOnKill` gives them one at a cost proportional to how rare kills are: alongside the fingerprint map, committed `KillSubtree` ranges are retained as `(EncodedKey, EncodedKey, Lsn)` triples under the same watermark. Validation additionally rejects a transaction when a kill range committed after its snapshot covers any key in its write set, or when its own kill range covers a key written by a transaction that committed after its snapshot. That is `O(|write_set| * |recent kill ranges|)` with a range check per pair, and the kill-range list is empty in the overwhelming majority of windows, so `Abort` and `AbortOnKill` cost the same when nothing was killed.

**Why now rather than later**: the retained kill ranges have to be produced by the commit path and reclaimed by the same watermark sweep as the fingerprints, and the ranges themselves only exist once Decision 6's encoding does. Adding the variant afterwards means reopening the commit path, the validation map, and the watermark; introducing it with them costs one list and one range check.

**Alternatives considered**:
- *Make it the default*: changes the semantics of existing `Abort` callers and adds aborts to workloads that are correct today under commit-order resolution.
- *A general range-conflict mechanism* (interval tree over all writes, not just kills): detects more, costs a structure on the commit path, and buys nothing a MUMPS workload asks for; point writes are already covered at key level.

## Phase A Decisions

### 5. Node and buffer capacity are byte budgets, not functions of `min_degree`

**Decision**: capacity is derived from the **node size in bytes** and `e`, not from `min_degree`:

- `pivot_budget = e * usable_node_bytes`
- `buffer_budget = (1 - e) * usable_node_bytes`

A node splits when its pivot region exceeds `pivot_budget`; a buffer flushes when its entries exceed `buffer_budget`. `min_degree` survives only as the structural underflow invariant (a node must retain at least `min_degree - 1` pivots), not as a capacity source. `Node::INLINE_CAP` is retuned so the common node does not heap-spill at the new fanout.

Nodes are **much larger than one `4096`-byte page**: a node occupies an extent of `NODE_PAGES` contiguous pages (default `16`, giving `64KB` nodes). `NodeId` continues to name the extent's first `PageId`; the allocator gains contiguous-extent allocation.

**Why**: this is the decision that determines whether the Bε-tree is a win or a loss, and the original plan got it backwards. With `buf_capacity = 2 * min_degree - 1` and the default `min_degree = 3`, `B = 5` entries and the fanout is `6`. Substituting into the Bε-tree bound `log_{B^e}(N) / (e * B^(1-e))` with `B = 5`, `e = 0.5`, `N = 10^6`: `B^0.5 = 2.24`, `log_2.24(10^6) = 17.1`, so **about `15` node writes per inserted key**, against roughly `1` leaf write for the B-tree being replaced. A flush step that moves one or two messages and rewrites two nodes to do it is pure loss, and under COW each rewrite is also a page allocation.

The Bε-tree's win is "fewer, larger I/Os", and it requires buffers holding `10^2` to `10^3` messages to materialize; the published implementations use megabyte nodes. At `64KB` per node and roughly `32` bytes per entry, `B` is about `2000`, the fanout is about `45`, and the cost falls to about `0.12` I/Os per insert; that is the order-of-magnitude the proposal claims.

**Why this also matters for reads**: the amortization only pays when the working set exceeds memory. See Decision 22 (`NodeCache` eviction) and the measurement gates; a memory-resident benchmark can only show the Bε-tree's overhead.

**Alternatives considered**:
- *`e = 1`* (no buffer, pure B-tree): equivalent to the current implementation.
- *`e` close to `0`* (huge buffers, tiny fanout): excellent write amortization, deep trees, expensive reads.
- *Keep `4096`-byte nodes*: at `B = 128` entries the Bε-tree is only about `1.3x` better than a same-size B+tree on writes, which does not justify the rewrite.

### 6. Order-preserving key encoding, prefix compression, slotted pages

**Decision**: inside the storage engine, keys are stored as an **order-preserving byte encoding** rather than as `Key` (`Vec<Subscript>` with `String` payloads). Comparison becomes `memcmp`; a move becomes a `memcpy` of one contiguous buffer; a prefix test becomes a byte-prefix test. `Key` remains the public type; encoding and decoding happen at the engine boundary.

The encoding is a named type, not a bare `Vec<u8>`:

```
pub struct EncodedKey(SmallVec<[u8; 48]>);   // owned, in rumps-types
pub struct EncodedKeyRef<'a>(&'a [u8]);      // borrowed, for comparison and prefix tests
```

`EncodedKey` derives `Ord` **from the byte order alone**, so `Ord` on `EncodedKey` and `memcmp` on its bytes and `Ord` on the `Key` it came from are one relation. Making it a newtype rather than `Vec<u8>` is what stops the two orders drifting apart: no code path can compare encodings as anything but bytes, and no `Vec<u8>` that is not a valid encoding can reach a comparison. `SmallVec<[u8; 48]>` keeps the common MUMPS key off the heap.

The encoding must satisfy three properties, and they are the properties the rest of the design silently assumes:

1. **Order-preserving**: `enc(a).cmp(enc(b)) == a.cmp(b)` for all `Key` pairs, reproducing the extended collation order `Boolean` < `Number` < `Char` < `String` < `Json` by tag-prefixing each subscript with its existing `Subscript` discriminant.
2. **Prefix-free per subscript**: no encoded subscript is a byte-prefix of a different encoded subscript. Strings and JSON are therefore **self-terminating**, not raw bytes: escape `0x00` as `0x00 0xFF` and terminate with `0x00 0x00`. Without this, `enc(["AB"])` is a byte-prefix of `enc(["ABC"])`.
3. **Prefix-closed over descendants**: `b` is a descendant of `a` **iff** `enc(a)` is a byte-prefix of `enc(b)`. This follows from `2` and is what makes a subtree a contiguous byte range.

Property `3` is what the whole tombstone design rests on, and property `2` is what buys it. A `@kill` of key `a` becomes the half-open range `[enc(a), succ(enc(a)))`, where `succ` is `EncodedKey::prefix_successor`: the shortest byte string greater than every extension of `enc(a)`, formed by incrementing the last byte below `0xFF` and truncating. Because every encoding ends in the `0x00 0x00` terminator or a fixed-width tag payload, `succ` always exists and never needs an `0xFF` sentinel suffix. Without properties `2` and `3` stated and tested, `@kill ^A{"AB"}` silently deletes `^A{"ABC"}`, and no amount of correct tree code recovers from that.

Per-variant encodings, fixing the cases that are otherwise ambiguous:

- `Boolean`: one byte, `0x00` / `0x01`.
- `Number`: `OrderedFloat<f64>` as the standard order-preserving `8`-byte form (flip the sign bit when positive, invert all bits when negative), so integers and floats interleave in one numeric order and `-10 < 0 < 1.5 < 10 < 100` holds across the int/float boundary. `OrderedFloat` sorts `NaN` above all finite values and the encoding must agree, so `NaN` canonicalizes to a single bit pattern; otherwise two `NaN` subscripts compare equal under `Ord` and unequal under `memcmp`.
- `Char`: UTF-8 bytes, which preserve code-point order, plus the terminator.
- `String`: escaped and terminated as in property `2`.
- `Json`: the escaped, terminated encoding of `serde_json::Value::to_string()`, because that is exactly what `Ord for Subscript` already compares. `serde_json::Map` is a `BTreeMap` in this workspace (the `preserve_order` feature is off), so `to_string()` is canonical and the round trip through `from_str` is exact.

Node pivots and leaf keys are **front-coded** (each key stores the length of its shared prefix with its predecessor plus its own suffix). Nodes use a **slotted page layout** written by `memcpy`, retiring `encode_node`'s bincode-serialize plus LZ4-compress plus fresh `vec![0u8; PAGE_SIZE]` per page per flush.

**Why**: a Bε-tree moves each message down `O(height)` levels by design, so key copies are multiplied by the height; with `Key = Vec<Subscript>` holding heap `String`s, each move is a per-subscript allocation and each comparison walks a `Vec` doing string comparisons. Key representation is the dominant cost in the new write path. Front-coding also recovers a large fraction of node capacity: MUMPS keys share long prefixes (`^PATIENT{123,...}`) and nodes currently store every key in full, which is a large part of why a `4096`-byte page holds so little.

### 7. Node layout: pivots, point-message buffer, range-tombstone list, children

**Decision**: each internal `Node` gains two fields:

- `buffer`: point messages, sorted by `(key, seq)`, holding `Set` and `Delete`
- `tombstones`: a short list of pending subtree deletions as half-open encoded-key ranges `(start, end, seq)`

Leaf nodes have both empty; messages are applied directly to leaf keys and values when they arrive during a flush cascade.

`Message` has two variants: `Set(NodeDataRef)` and `Delete`. `DeleteSubtree` is **not** a buffer message; it is a tombstone range.

**Why**: a key-sorted buffer cannot answer "is there a subtree delete covering my key" with one binary search; the covering check has to probe every proper prefix of the target key, which is `O(depth * log B)` per level rather than the `O(log B)` per level the original plan assumed. At depth `5` and height `5` that is roughly `25` searches per point read, on the hottest path in the engine. Keeping subtree deletes in their own small list (the approach production range-tombstone implementations take) makes the common case a single branch on `tombstones.is_empty()` and the covering check a range comparison.

It also gives the flush path somewhere coherent to put a message that belongs to many children (Decision 9), which a key-partitioned point buffer does not have.

### 8. `Set` messages carry a value reference; large values live in blob extents

**Decision**: `Message::Set` carries `NodeDataRef`, which is either an inline `Value` (below `INLINE_VALUE_MAX`, default `256` bytes) or a `BlobId` naming an overflow extent. Values at or above the threshold are written to a blob extent at commit and referenced by id thereafter. Buffer occupancy is accounted in **bytes** against `buffer_budget` (Decision 5), never as an entry count.

**Why**: nothing in the codebase bounds value size; the only check is `encode_node`'s "node too large for page", which fails at flush time, long after the write was accepted. Five buffered `1KB` values already overflow a `4096`-byte page, and the Bε-tree's entire purpose is to accumulate values in internal nodes, so an unbounded value inside a buffered message turns a latent bug into a routine one. Byte accounting plus blob indirection also keeps the per-message move cost (Decision 6) bounded and independent of value size.

**Blob ownership invariant**: a `BlobId` is referenced by **exactly one** buffer entry or leaf value per tree version. Every tree operation either moves the reference or drops it; none duplicates it:

- a flush **moves** a `Set` message from a parent's buffer into a child's buffer or onto a leaf value
- a split **partitions** buffer entries, so each entry lands in exactly one half
- a tombstone fan-out copies **tombstones**, which carry no `NodeDataRef`, never `Set` messages
- a COW clone copies the reference into the new node version, which supersedes the old one rather than coexisting with it logically

This invariant is what makes blob reclamation decidable without reference counting, and it needs stating because "free the blob when its last reference is removed" (the original phrasing) is not answerable otherwise: under COW a `BlobId` is physically present in every retained version of the node that holds it, so "last reference" cannot be read off the node that is being reclaimed.

**Reclamation**: a blob becomes garbage at exactly one of four events, each of which enqueues `GcCandidate::Blob { id, epoch }` (Decision 21) rather than freeing inline, because an older snapshot may still be reading the superseded version:

1. a `Set` or `Delete` is applied over a leaf value that held a `BlobId`
2. a buffer merge or flush drops a lower-`seq` `Set` superseded by a higher-`seq` one for the same key
3. a tombstone removes a covered leaf key whose value held a `BlobId`
4. GC reclaims a node version that was reachable only from a **killed subtree** root, and enumerates the blobs that version held

Event `4` is the pivot-level subtree drop (Decision 11), where the whole point is not to walk the subtree at flush time; the walk happens later, in GC, where it is already walking those nodes. Critically, GC reclaiming a node as a **superseded version** (`GcCandidate::Root`) must **not** enumerate its blobs, because those references moved into the current tree and are still live. That distinction is the one place blob handling can silently corrupt data, which is why Decision 21 makes it a property of the `GcCandidate` variant rather than a condition an implementer has to re-derive at each call site.

### 9. `seq` is the commit LSN, and the LSN is the WAL's own sequence

**Decision**: `BufferEntry.seq` and `Tombstone.seq` are a newtype `Lsn(u64)`, the **commit LSN**, and that LSN is assigned **at the WAL's ordering point and returned by `append_batch`**; it is not drawn from a separate counter earlier in the commit. The commit protocol is therefore: validate, `append_batch` (which assigns the LSN), sync, then apply the batch stamped with the returned LSN.

**Why a single total order**: buffers hold messages from many committed transactions at once, so a per-transaction counter leaves the order of two transactions' writes to the same key undefined; transaction `A` with `seq = 1` and transaction `B` with `seq = 1` writing key `K` have no resolution.

**Why the WAL must be the one assigning it**: the LSN is what the tree resolves by, so recovery must reconstruct **the same** LSN for every message or it can resolve a key differently from the pre-crash state, which is a durability violation, not just a performance detail. If the LSN came from a counter read before the append, two commits could take `5` and `6` and then reach the log in the order `6, 5`: at runtime the resolution follows `5 < 6`, while a recovery that re-derives `seq` from log order follows the reverse. The `buffered-writes` scenario "recovery reproduces resolution" is only true when LSN order **is** log order, and the cheapest way to guarantee that is to stop having two orders. `append_batch` assigns the LSN under the same serialization that orders the log, stamps it into the records it writes, and returns it; recovery reads it back rather than inferring it.

Because the write buffer is keyed by `(Name, Key)` and `Batch::build` has already resolved kill-versus-descendant order by tick (Decision 1b), there is at most one message per key per commit, so one `Lsn` per commit suffices; it is a field of `Batch`, not of each entry's construction site.

**Consequence: apply order need not match LSN order.** Two commits can be stamped `5` and `6` and reach a global's apply lock in either order. This is correct and is the point of resolving by LSN rather than by arrival: a sorted merge is order-insensitive, "highest `seq` wins" is order-insensitive, and validation has already excluded two commits writing the same key. The one cross-transaction interaction that remains, a `@kill` in one commit against a descendant `@set` in another, resolves by LSN and therefore by **commit order**, identically at runtime and in recovery, whichever order the two commits happened to take the lock in. An implementation must not assume a node's buffer receives messages in ascending `seq`.

**Consequence**: subtree-delete resolution is by `seq`, not absolute. A tombstone suppresses a descendant `Set` only when the tombstone's `seq` is strictly higher. `@kill ^A{1}` followed by `@set ^A{1, "x"} 1` in the same transaction is legal MUMPS and the `@set` survives; the reverse order must lose the `@set`. Both directions are settled in `Batch::build` by tick, not in the tree by `seq` (Decision 1b).

### 10. Write path: batched buffer insertion plus flush cascade

**Decision**: `apply_batch(root, batch)`:

1. Modify the root node once (in Phase A an in-place mutation; in Phase B a COW clone)
2. Sorted-merge the whole batch into the root's buffer, and append any tombstone ranges
3. If the buffer exceeds `buffer_budget`, trigger `flush_buffer`
4. If the root's pivot region exceeds `pivot_budget`, split, partitioning buffer and tombstones

**Why**: a sorted merge of `k` entries into a buffer of `B` is `O(B + k)`. Inserting them one at a time with `SmallVec::insert` at a sorted position is `O(B)` per message, hence `O(B^2)` to fill a buffer; at the node sizes of Decision 5, `B` is in the thousands and that quadratic term dominates.

### 11. Flush cascade: child selection, partitioning, pivot-level subtree drop

**Decision**: when a node's buffer exceeds its budget:

1. Partition buffer entries by child via binary search on the pivots
2. Select the child with the largest partition **in bytes**; ties broken leftmost
3. Move that partition to the child; if the child is a leaf, apply the messages to its keys and values, otherwise sorted-merge them into the child's buffer
4. Recurse if the child's buffer now exceeds its budget
5. Propagate any resulting split upward

Tombstones are handled separately, and before point messages:

- A tombstone whose range **fully covers a child's pivot range** causes that child pointer to be removed and the entire subtree to be freed; the message is not pushed down at all
- A tombstone that **partially overlaps** children is copied into each overlapped child's tombstone list (it fans out, it does not pick one child)
- A tombstone reaching a leaf removes the covered keys

**Why**: selecting the largest partition is what gives the amortized bound, and measuring it in bytes rather than entries is what makes it correct once values vary in size. The pivot-level subtree drop is what makes a large `@kill` genuinely cheap rather than merely deferred: `@kill ^A` frees whole subtrees at the pivots it covers instead of pushing a tombstone into every descendant. Without the fan-out rule, a tombstone spanning `k` children would be delivered to one of them and silently lose the rest.

### 12. Read path: buffer resolution plus tombstone check at each level

**Decision**: `get_at(root, key)` walks root to leaf. At each internal node, in order:

1. If `tombstones` is non-empty, check whether any range covers `key`; record the highest covering `seq`
2. Binary-search `buffer` for `key`; take the highest `seq` match
3. Resolve: a `Set` with `seq` above any covering tombstone returns its value; a `Delete`, or a covering tombstone with higher `seq`, returns `None`; both terminate the descent
4. Otherwise descend, carrying the highest covering tombstone `seq` down

**Why**: the common node has an empty `tombstones` list, so step `1` is one branch and the per-level cost is the single binary search the original design assumed. Carrying the tombstone `seq` down means the covering check is done once per level rather than re-derived.

### 13. Ancestor maintenance is derived from the write batch

**Decision**: `ensure_ancestors` and `update_ancestors_after_kill` are removed. When the commit path builds a batch, it emits, for each written key, a `Set(prefix, NodeData::with_descendants())` message for each proper prefix of that key, then deduplicates. No tree access is involved. Ancestor messages travel and resolve exactly like any other `Set`, merging `has_descendants` by `OR`.

`has_descendants` is treated as **"may have descendants"**. A `Delete` or tombstone does not eagerly clear ancestors' flags; `data` verifies by probing for descendants when the flag is set (Decision 14).

**Why**: `ensure_ancestors` currently performs a full `get_internal` descent per ancestor per write, so writing `^A{1,2,3,4}` costs about four descents before the insert begins. Deriving the messages from the batch is free by comparison, and it deduplicates: a transaction writing `1000` keys under `^A{123}` contributes **one** ancestor message, not `1000`.

The original plan instead injected ancestor messages **upward** into the parent's buffer during a downward leaf flush. That is structurally wrong under COW (the parent has already been cloned and returned by the time the leaf is reached, and an upward injection can re-trigger the cascade it is inside), and it still required a tree lookup at flush time to decide whether the ancestor existed.

Clearing the flag exactly would require a range check on the write path, which is the cost this decision exists to avoid; making the flag conservative moves that cost to `data`, which already has to consult buffers.

### 14. `data` resolution

**Decision**: `data_internal` resolves the value component exactly as `get_at` does (Decision 12). For the descendants component:

- a resolved `Set` whose `has_descendants` is `false` reports no descendants
- a resolved `Set` whose `has_descendants` is `true` is confirmed with a bounded prefix probe (a cursor seek to the first key strictly after `key` that is prefixed by `key`, which resolves buffers and tombstones like any scan) because the flag is conservative
- a covering tombstone with the highest `seq` reports `0`

**Why**: eager ancestor messages (Decision 13) make the positive case a point lookup, which is the common case. The probe is one seek, not a per-level prefix scan of every buffer on the path, which is what the original design required at every level of every `data`.

### 15. Range scans, `order`, and `query` merge buffers at every level

**Decision**: `Cursor` gains, per stack level, the buffer entries of that node within the scan range and the node's covering tombstones. Iteration merges buffer entries with child-subtree entries in sorted order; buffer entries win on key collisions by `seq`; `Delete` suppresses the matching key; a tombstone suppresses every key in its range with lower `seq`.

`StackEntry` carries them by **pinning the node**, not by borrowing a slice out of the cache:

```
pub(crate) struct StackEntry {
    node: Arc<Node>,            // was: NodeId
    idx: usize,
    len: usize,
    buf: Range<usize>,          // the in-range window of `node.buffer`
    buf_idx: usize,             // merge position within `buf`
    tomb: Lsn,                  // highest covering tombstone `seq` inherited down the path
}
```

`StackEntry` consequently loses `Copy`. A `&[BufferEntry]` is not storable here: the entries live inside an `Arc<Node>` owned by the `NodeCache`, which Phase B makes **evictable** (Decision 22), so a borrow into a cache entry has no lifetime to be held across the `await` points of an `order` loop. Holding the `Arc` pins the node against eviction for exactly the levels the cursor is standing on, and an index `Range` into it gives the same `O(1)` window a slice would. Carrying `tomb` down the stack rather than recomputing it is what keeps the covering check at once per level (Decision 12).

`order_internal` and `query_internal` are built on this cursor (already true from Decision 4), so they inherit buffer resolution rather than needing their own.

**Why**: `order` and `query` are the hottest MUMPS operations and were absent from the original design; implementing them on repeated descents would pay the per-level buffer and tombstone cost on every step of every loop.

### 16. Split and merge partition buffers and tombstones

**Decision**: on split, buffer entries below the split pivot go left and the rest go right; tombstone ranges are clipped at the pivot and copied to whichever halves they still overlap. On merge, buffers are sorted-merged and tombstone lists concatenated; if the merged buffer exceeds its budget, a cascade runs immediately. `shrink_root_chain` flushes or hands down the root's buffer and tombstones before collapsing.

## Phase B Decisions

### 17. Path-copying COW over in-place mutation

**Decision**: when a write modifies a node, allocate a new `NodeId`, clone the node, apply the mutation, insert the clone, and propagate the new id upward. Unmodified siblings and subtrees keep their existing `NodeId` and `Arc<Node>`.

**Why**: standard COW, and it preserves structural sharing. Combined with Decision 1 (batch apply), a commit that does not trigger a cascade clones exactly one node per modified global; a cascade adds `O(1)` nodes per step.

**Alternatives considered**:
- *Full-tree snapshot*: `O(n)` memory per snapshot.
- *Undo log*: complex rollback, readers see partial state, and it reintroduces the undo cost Decision 3 removes.

### 18. Reads use snapshot roots; writes rebase onto the current root

**Decision**: a transaction snapshots the root map **for reading only**. At commit, for each modified global, the commit path takes a short per-global apply lock, reads the **current** root, applies the batch to it, and installs the result. A root that moved since the snapshot is not a conflict.

**Why**: this is the difference between parallel commits and per-global serialization. A CAS from the snapshot root aborts any commit whose global was touched by an intervening commit, and in MUMPS all data lives in a handful of enormous globals, so two transactions writing `^PATIENT{1,"NAME"}` and `^PATIENT{999,"DOB"}` would pass key-level validation and then one would abort on the root CAS. Only "concurrent commits to disjoint globals" would ever parallelize, which for real schemas is close to never.

Rebasing is correct here and nearly free: `validate_and_record` has already established there is no write-write conflict, and under the Bε-tree a commit's effect **is** a batch of messages, so applying that batch to root `R'` instead of `R` is the identical operation. Because the apply is a single root modification (Decision 1) and cascades are deferred (Decision 20), the critical section is one node clone with no disk I/O; it does not need to be a CAS at all.

**Consequence**: `ConflictStrategy::Merge` is unnecessary and is dropped from the plan.

### 19. Commit protocol

**Decision**: at commit:

1. Build one `Batch` per global from the write buffer, resolving kill-versus-descendant order by tick (Decision 1b); derive ancestor messages (Decision 13); write blob extents for large values (Decision 8)
2. Validate and record the write set (fingerprint lookups, plus kill ranges under `AbortOnKill`; Decisions 4 and 4b)
3. WAL `append_batch`: redo records plus `TxnCommit`. This **assigns and returns the commit LSN** (Decision 9), which is then stamped into each `Batch`
4. WAL sync
5. Per modified global: take the apply lock, read the current root, `apply_batch`, install the new root into the `ArcSwap` map, register the old root as `GcCandidate::Root` (Decision 21)
6. Mark the transaction completed; deallocate any COW nodes superseded within this commit

No data-page flush, no bitmap write, no registry write, no data fsync (Decision 2).

**Why**: the WAL must be durable before the install so recovery can replay a committed transaction whose pages are not on disk. Installing after the sync, per global, under a microsecond-scale lock, is what makes disjoint and overlapping commits alike proceed in parallel. The LSN is assigned by the append rather than before it so that one order governs the log, the tree's `seq` resolution, and recovery (Decision 9); there is deliberately no separate "allocate LSN" step.

**Crash cases**: a crash before step `4` leaves no `TxnCommit`, so the transaction's records are discarded and the shared tree was never touched; its COW nodes are orphaned and reclaimed. A crash after step `4` replays the redo records from the last checkpoint through `apply_batch`, re-stamping each batch with the LSN read back from the record, reconstructing the roots.

### 20. Flush cascades are deferred and run off the commit path

**Decision**: `apply_batch` inserts into the root buffer and returns. When a node's buffer exceeds its budget it is queued for a background flusher, which performs the cascade under the same per-global apply lock as a commit. A commit blocks on a cascade only when total buffer memory exceeds a high-water mark.

**Why**: this keeps the apply critical section at one node clone (Decision 18) and keeps disk I/O off the commit path (Decision 2). It is also how published Bε-tree implementations work; the cascade is background maintenance, not part of the write.

### 21. Epoch GC runs on a background task

**Decision**: a commit pushes onto a queue and returns. A background task drains it, reclaiming candidates whose epoch is below the **oldest-active-snapshot watermark**, which is maintained incrementally as transactions register and complete, not recomputed by scanning the active map.

`GcCandidate` is an enum, because the three kinds of garbage have genuinely different reclamation rules:

```
pub(crate) enum GcCandidate {
    /// A root superseded by a later commit. Diff-walk against the global's
    /// current root, stopping at shared `NodeId`s; free exclusive nodes.
    /// Does NOT free the blobs those nodes reference.
    Root { name: Name, root: NodeId, epoch: Epoch },
    /// A subtree dropped at a pivot because a tombstone fully covered it.
    /// Free every node unconditionally (no diff-walk; nothing shares it)
    /// AND free every blob those nodes reference.
    Subtree { root: NodeId, epoch: Epoch },
    /// A blob whose single logical reference was overwritten or dropped.
    Blob { id: BlobId, epoch: Epoch },
}
```

**Why an enum rather than one struct**: the difference between `Root` and `Subtree` is not an optimization, it is the correctness boundary from Decision 8. A superseded root's nodes still hold `BlobId`s whose references **moved into the current tree**; freeing those blobs destroys live data. A killed subtree's nodes hold the last reference to theirs; not freeing them leaks every large value ever stored under a killed subtree. One struct with a flag, or a single `reclaim` that decides by inspection, puts an invisible precondition on the hottest correctness path in GC. As an enum, each variant's rule is attached to the only shape that can carry it, and the match is exhaustive.

`Subtree` additionally needs no diff-walk: the pointer was dropped, so by construction no live root reaches it, and walking it against the current tree would only re-discover that.

**Why background**: the original plan ran the diff-walk and the watermark computation inline as step `9` of every commit, which puts a tree walk and a lock-protected scan of the active transaction map on the commit path. Moving both off it costs nothing; the queue already exists in the design.

### 22. `NodeCache` gains eviction and dirty pinning

**Decision**: `NodeCache` tracks clean and dirty nodes separately and enforces `max_memory_bytes`. Clean nodes are evictable (they are re-readable from disk); dirty nodes are pinned until the checkpointer writes them. Eviction is CLOCK or segmented LRU over the clean set.

**Why**: the cache is currently an unbounded `DashMap` with no eviction, and `max_memory_bytes` is only surfaced through `has_memory_limit()`. GC reclaims unreachable versions, but live nodes accumulate until the cache is the entire database. COW multiplies the problem by keeping a version per concurrent snapshot.

This is also what makes the Bε-tree's I/O amortization observable: with every node resident, there is no I/O to amortize, and the measurement gates below cannot be met or missed meaningfully.

### 23. `NodeCache::modify` and `try_modify` are removed

**Decision**: COW operations use `get`, clone, mutate the clone, and `insert` at a fresh `NodeId`. No existing `DashMap` entry is ever modified.

**Why**: concurrent readers of old snapshots keep resolving their own `NodeId`s, and the committing transaction's nodes become visible only when its root is installed.

## Measurement Gates

Phase A does not land unless it meets these on a dataset **deliberately larger than `max_memory_bytes`**, measured against the Phase 0 baseline:

- Random single-key write throughput: at least `3x`
- Bulk commit throughput (`10^4` keys per transaction): at least `3x`
- `@kill` of a `10^5`-entry subtree: at least `10x`
- Point read: no worse than `10%` slower
- `order` loop over `10^5` siblings: no worse than `5%` slower
- `data`: no worse than `10%` slower
- Range scan of `10^5` entries: no worse than `10%` slower

Phase B does not land unless it meets these:

- Single-transaction write throughput: no regression against Phase A
- `N` parallel writers to **the same** global: throughput scales with `N` up to the point of key-level conflict
- Commit latency: one WAL fsync, no data-file fsync (asserted, not just measured)

Behavioral specs cannot catch a performance inversion; without these gates Phase A can pass every test and be an order of magnitude slower.

## Risks / Trade-offs

**[Key encoding is a cross-cutting rewrite]** Decision 6 touches every comparison, serialization, and prefix test in the engine.
*Mitigation*: the encoding is a pure function of `Key` with a round-trip property; land it in Phase A behind `Key::encode`/`Key::decode` with exhaustive round-trip and ordering tests against the existing collation tests before any tree code depends on it.

**[Large nodes increase per-commit COW cost]** a `64KB` node clone per commit is more bytes than a `4096`-byte one.
*Mitigation*: Decision 2 keeps those bytes off the commit path entirely (they are written at checkpoint, amortized over many commits), and Decision 1 makes it one clone per global per commit rather than one per key.

**[Conservative `has_descendants`]** Decision 13 makes `data` pay a probe where the flag is set.
*Mitigation*: the probe is a single cursor seek, and it replaces a per-level prefix scan. The alternative (exact maintenance) puts a range check on every write.

**[Fingerprint collisions]** Decision 4 can abort a transaction that did not actually conflict.
*Mitigation*: `64`-bit fingerprints make this negligible, and the failure mode is a retry, never a lost update.

**[Deferred cascades can accumulate buffer memory]** Decision 20 lets buffers grow between background flushes.
*Mitigation*: the high-water mark makes a commit block on a cascade rather than growing without bound; `max_concurrent` bounds active snapshots and therefore versions.

**[Recovery replays through the buffered path]** Decision 3 keeps the WAL key-level, so recovery redoes buffering and flushing work.
*Mitigation*: recovery replays from the last checkpoint, not from the beginning, and `append_batch` plus `apply_batch` make replay a batched operation. Recovery speed is not a primary concern for RUMPS.

**[Removal scope]** `set_at_node`, `insert_non_full`, `insert_non_full_with_data`, `kill_internal`, `remove_prefix_range`, `ensure_ancestors`, and `update_ancestors_after_kill` are all replaced.
*Mitigation*: the existing test suite covers the behavioral invariants; the new code must pass it unchanged.

**[Intra-transaction kill ordering changes observable behavior]** Decision 1b fixes a case the engine currently gets wrong, so a `@set` followed by a `@kill` of its ancestor stops being visible. Any existing test that encodes the current behavior will fail.
*Mitigation*: that is the intended signal, not a regression; such a test asserts the bug. The fix lands in Phase 0 with its own scenarios, well before the storage format changes, so the semantic change and the format change can be bisected apart.

**[`EncodedKey` correctness is load-bearing for `@kill`]** Decision 6's properties `2` and `3` are what make a subtree a contiguous byte range; if the encoding is not prefix-free, `@kill` silently over-deletes.
*Mitigation*: land `EncodedKey` in A1 with the property tests stated before any tree code depends on it, including an exhaustive descendant/non-descendant pair test over mixed subscript types. This is the one place in the plan where a quiet bug is unrecoverable rather than merely wrong.

**[Blob reclamation has one unsafe direction]** Decision 8 event `4` frees blobs when a killed subtree's nodes are reclaimed; doing the same for a superseded root destroys live values.
*Mitigation*: the `GcCandidate` enum (Decision 21) makes the two cases distinct types rather than a condition, and GC has no code path that can free blobs for a `Root` candidate. A leak test (kill a subtree of large values, assert the extents come back) and a liveness test (overwrite a key with a large value repeatedly, assert the current value reads back) cover both directions.

## Deferred Tuning

- **`e`**: `0.5` is the default. The architecture is `e`-agnostic; the right value for hierarchical keys and variable-size values needs profiling.
- **`NODE_PAGES`**: `16` (`64KB` nodes) is the starting point. Larger nodes improve write amortization and hurt read latency and COW cost.
- **`INLINE_VALUE_MAX`**: `256` bytes is the starting point for blob indirection.
