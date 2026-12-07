## Why

Three independent problems exist in the storage engine, and their ordering matters:

1. **Commit-path redundancy**: every commit writes data pages, rewrites the *entire* allocator bitmap, writes the registry chain, and fsyncs the data file, on top of the WAL fsync. The commit path also applies writes one key at a time (a root-to-leaf descent per key just to capture WAL undo state), and `@kill` reads its entire subtree to emit one WAL record per deleted key. None of this is required for durability; the WAL already provides it. These costs are independent of the tree structure and dominate commit latency today.

2. **Write amplification**: the current B-tree performs `O(height)` node modifications per key write. Any COW scheme turns these into `O(height)` node *allocations* per write; for write-heavy transactions the cumulative cost is significant.

3. **Concurrency unsafety**: the B-tree mutates shared nodes in-place via `DashMap` + `Arc::make_mut`, so two commits touching the same global race on structural modifications (splits, merges), root updates, and flush. The `Snapshot` struct exists as a stub (`roots: HashMap<Name, NodeId>`, always empty) but is never wired up.

Solving concurrency first would mean rewriting all tree traversal and mutation code for COW semantics, then throwing most of it away when the Bε-tree replaces direct top-down insertion with buffered writes. Solving the Bε-tree first without fixing the commit path would measure the Bε-tree against an inflated baseline and hide a regression. So: Phase 0 fixes the commit path and the hot read paths, Phase A does the Bε-tree rewrite, Phase B layers COW and MVCC on top.

## What Changes

### Phase 0: Engine (structure-independent)

- **Batch apply at commit**: `BTree::apply_batch(root, &Batch)` replaces per-key `set_with_txn` / `kill_with_txn` streaming; one root modification per global per commit instead of one per key. `Batch` carries point entries, tombstone ranges, and the commit LSN together, because a slice of point messages cannot express a `@kill`
- **Intra-transaction write ordering**: the write buffer becomes `BTreeMap<(Name, Key), (Tick, WriteOp)>` and `deleted_subtrees` is removed, so a `@kill` is ordered against writes to its descendants. Today `@set ^A{1, "x"} 1` followed by `@kill ^A{1}` leaves `^A{1, "x"}` visible, which is wrong in MUMPS and is the premise the Bε-tree's tombstone resolution was being built on
- **WAL-only commit durability**: the commit path no longer flushes data pages, bitmap pages, or the registry, and no longer fsyncs the data file; a background checkpointer does that work and emits `WalRecord::Checkpoint`
- **Dirty bitmap-page tracking**: `flush_metadata` writes only changed bitmap pages instead of the whole bitmap
- **Redo-only WAL**: `WalRecord::Set` drops its `old` field (removing a root-to-leaf descent per write); `KillEntry` is replaced by a single logical `KillSubtree` record; `WalWriter::append_batch` replaces per-record channel round trips and **assigns the commit LSN** at the log's ordering point, so the order the tree resolves by and the order recovery replays in are the same order
- **Cursor-based `order` / `query`**: `order_internal` and `query_internal` move from a fresh root-to-leaf descent per step onto `Cursor`
- **`ArcSwap` root map**: `Database::roots` stops being an `RwLock`, so reads take no lock and snapshots need no clone
- **Fingerprint conflict validation**: `validate_and_record`'s global lock and retained per-transaction `HashSet<(Name, Key)>` are replaced by a sharded fingerprint map; `ConflictStrategy::Overwrite` skips validation but still records
- **`ConflictStrategy::AbortOnKill`**: a third variant that also aborts when a concurrently committed `@kill` range covers a key in the write set, or vice versa; the one conflict class key-level validation structurally cannot see
- **Blocking I/O off the runtime**: `read_exact_at` / `write_all_at` calls inside `async fn`s move to `spawn_blocking`

### Phase A: Bε-tree (write-optimized B-tree)

- **Byte-budgeted capacity**: node and buffer capacity derive from node size in bytes and `e`, not from `min_degree`; `min_degree` survives only as the underflow invariant
- **Multi-page nodes**: a node occupies a contiguous extent (default `16` pages, `64KB`), making buffers large enough for the amortization to materialize
- **Order-preserving key encoding**: engine-internal keys become `EncodedKey`, a newtype whose `Ord` **is** `memcmp`, with front-coded prefix compression and a slotted page layout, retiring per-page bincode and LZ4. The encoding is prefix-free per subscript, so a subtree is exactly the set of byte-extensions of its key and a `@kill` is one half-open range
- **Internal-node message buffers**: each internal `Node` gains a sorted byte-budgeted buffer of `Set` / `Delete` messages
- **Separate range tombstones**: subtree deletes become half-open key ranges in a per-node `tombstones` list, not point messages in the buffer
- **Blob extents**: values at or above `INLINE_VALUE_MAX` are stored out of line and referenced by id, so buffered messages stay small and bounded. A `BlobId` has exactly one logical reference per tree version, which is what makes reclamation decidable without refcounting
- **Commit-LSN sequencing**: `seq` becomes `Lsn`, the commit LSN, making ordering total across transactions and independent of the order commits reach each global's apply lock
- **Lazy write propagation with pivot-level subtree drop**: messages cascade downward when buffers fill; a tombstone fully covering a child's range frees that subtree instead of pushing the message down
- **Read-path message resolution**: reads, `data`, `order`, `query`, and range scans resolve buffers and tombstones at each level
- **Ancestor messages derived from the batch**: `ensure_ancestors` / `update_ancestors_after_kill` are removed; ancestor `Set(with_descendants)` messages are computed and deduplicated from the write batch with no tree access, and `has_descendants` becomes conservative
- **Write/kill path replacement**: `set_at_node`, `insert_non_full`, `insert_non_full_with_data`, `kill_internal`, `remove_prefix_range` are removed
- **Split/merge updates**: splits partition buffers and clip tombstone ranges; merges combine both

### Phase B: COW MVCC

- **COW node operations**: all node modifications produce new `NodeId`s; unmodified subtrees are shared via `Arc`
- **`NodeCache` changes**: `modify` / `try_modify` are replaced by clone-and-insert; the cache gains eviction of clean nodes, dirty-node pinning, and enforcement of `max_memory_bytes`
- **Snapshot wiring**: `Snapshot.roots` is populated at transaction start; reads go through the snapshot root
- **Rebase on the current root**: writes are **not** CAS'd from the snapshot root; at commit each modified global takes a short apply lock, reads the current root, applies the batch to it, and installs the result, so concurrent commits to the *same* global proceed in parallel
- **Commit protocol**: build batch, validate, allocate LSN, WAL append, WAL sync, per-global apply and install; no page flush
- **Deferred flush cascades**: buffer overflow queues a background cascade rather than running it inside the commit
- **Background garbage collection**: garbage is queued as a `GcCandidate` enum (`Root`, `Subtree`, `Blob`) and reclaimed by a background task against an incrementally maintained oldest-snapshot watermark; diff-walks stop at shared `NodeId`s. The variants exist because a superseded root must **not** free the blobs its nodes reference while a killed subtree must

## Capabilities

### New Capabilities

- `batched-commit` (Phase 0): batched write application, WAL-only commit durability, background checkpointing, redo-only WAL, and fingerprint conflict validation
- `buffered-writes` (Phase A): byte-budgeted internal-node message buffers, range tombstones, blob values, and lazy flush cascade; replaces direct top-down B-tree insertion and deletion
- `cow-btree` (Phase B): copy-on-write Bε-tree node operations
- `snapshot-isolation` (Phase B): snapshot roots for reads, rebase-on-current-root for writes
- `node-gc` (Phase B): background epoch-based garbage collection of unreachable node versions

### Modified Capabilities

- `transaction-management` (Phase B): commit protocol changes from "apply writes to shared tree then flush" to "build batch, WAL sync, per-global apply and install"

## Impact

### Phase 0

- **`database.rs`**: `set_with_txn` / `kill_with_txn` collapse into a batch-apply call; `update_root` stops writing the registry; `roots` becomes an `ArcSwap`
- **`transaction.rs`**: `writes` becomes `BTreeMap<(Name, Key), (Tick, WriteOp)>` and `deleted_subtrees` is removed; `Batch` and `Batch::build` added; `commit` builds one batch per global; `validate_and_record` becomes fingerprint-based and gains kill-range checking; `cleanup_old_commits` becomes a background watermark sweep
- **`btree.rs`**: `apply_batch` added; `order_internal` / `query_internal` reimplemented on `Cursor`
- **`engine/file.rs`**: `flush_with_resolver` splits into `checkpoint()` and nothing on the commit path; `flush_metadata` writes only dirty bitmap pages; file I/O moves to `spawn_blocking`
- **`wal.rs` / `wal/writer.rs` / `wal/recovery.rs`**: `Set` loses `old`; `KillEntry` becomes `KillSubtree`; records carry `Lsn`; `append_batch` added and returns the assigned `Lsn`; format version bumped
- **Public API**: `ConflictStrategy` gains `AbortOnKill`, which is additive. Intra-transaction `@kill` ordering becomes correct, which is observable: a `@set` under a subsequently killed subtree is no longer visible

### Phase A

- **`key.rs`** (`rumps-types`): `EncodedKey` / `EncodedKeyRef` added, with `Key::encode` / `Key::decode` and `EncodedKey::prefix_successor`; `Ord` on `EncodedKey` is byte order
- **`node.rs`**: `Node` gains `buffer` and `tombstones`; `Message` (`Set(NodeDataRef)`, `Delete`), `BufferEntry`, `Tombstone`, `NodeDataRef`, `BlobId`, and `Lsn` added; keys stored front-coded; leaf nodes carry neither buffer nor tombstones
- **`transaction.rs`**: `Batch`'s key fields change from `Key` to `EncodedKey`
- **`btree.rs`**: direct-insertion and direct-deletion paths removed and replaced by `apply_batch` plus `flush_buffer`; `get_internal`, `data_internal`, `collect_at`, `Cursor`, `order_internal`, `query_internal` updated for buffer and tombstone resolution; `split_child` and merge paths updated; `ensure_ancestors` / `update_ancestors_after_kill` removed
- **`page.rs` / `page/allocator.rs`**: contiguous extent allocation for multi-page nodes and blob extents; slotted page layout
- **Public API**: no breaking changes; signatures of `BTree::set_at` / `kill_at` / `get_at` / `collect_at` unchanged

### Phase B

- **`btree.rs`**: `NodeCache::modify` / `try_modify` removed; all mutation sites rewritten for COW; `NodeCache` gains clean/dirty tracking and eviction; `StackEntry` holds `Arc<Node>` plus a buffer index range and loses `Copy`
- **`database.rs`**: per-global apply locks; root installation into the `ArcSwap` map
- **`transaction.rs`**: `Snapshot` populated at start; commit protocol restructured; `GcCandidate` becomes an enum and candidates are queued
- **Public API**: no breaking changes in Phase B; `ConflictStrategy::Merge` is not introduced
