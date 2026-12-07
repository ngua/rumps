## Why

Transactions are not isolated and commits are not atomic to readers. `Transaction::commit` streams its writes into the shared B-tree one key at a time while other tasks read the same nodes, and transaction reads go to the live tree rather than a snapshot, so any reader, in or out of a transaction, can observe half of a commit. Structural changes mutate shared nodes in place through `NodeCache::modify`, so concurrent commits to the same global race on splits, merges and root updates. The `Snapshot` type is an unused stub.

The commit path also does far more work than durability requires. Every commit flushes all dirty pages, rewrites the whole allocator bitmap and the registry, and fsyncs the data file on top of the WAL fsync; every `set` performs a root-to-leaf read to log an undo value nothing uses; every `kill` reads its entire subtree to log one record per entry. The WAL is never checkpointed, so every open replays the full history, and flushes overwrite pages and the single superblock in place, so a crash mid-flush can leave a torn image.

Memory is unbounded. The node cache never evicts: every node created or loaded stays resident, and `max_memory_bytes` is stored but never enforced, so a database cannot be larger than RAM. Eviction needs every node to be writable, and today it is not: a node is exactly one page, nothing limits key or value size, and a node that outgrows its page fails with "node too large for page".

## What Changes

- **Copy-on-write B-tree**: no operation modifies a node that a published version can reach; a commit copies each node it touches once, however many keys it writes, and records the nodes it replaces as garbage
- **Published versions and pinning**: committed state is a chain of immutable versions; transactions pin one at start and read only from it; reads outside transactions pin per call; `collect` streams pin for their whole lifetime
- **Commit pipeline**: one short sequencer validates, assigns the commit timestamp and enqueues the WAL batch; applies then run in parallel across names and in timestamp order within a name; commits are published in timestamp order after WAL durability; commit is cancellation safe; failures after sequencing poison the database
- **Kill-aware conflict detection**: a `kill` conflicts with concurrent writes and kills beneath or above it. **BREAKING**: such pairs previously both committed and one silently clobbered the other
- **Write buffer fix**: a `kill` removes the buffered writes it supersedes. **BREAKING**: `set ^A{1,"x"}` followed by `kill ^A{1}` in one transaction no longer leaves `^A{1,"x"}` behind
- **Redo-only, batched WAL**: `Set` drops `old`; `KillEntry` becomes one logical `Kill` record; one append per commit. **BREAKING**: WAL format version `2`
- **Checkpointing**: commits never write the data file; a background checkpointer writes shadow images behind a dual superblock; the WAL is truncated at each checkpoint; recovery replays only what follows the last image. **BREAKING**: data file format version `2`
- **Garbage reclamation**: retired nodes are freed once no pin can reach them; pages of the durable image are reused only after the next checkpoint
- **Local writes outside transactions** become implicit commits, so `collect` over a local is a snapshot too and concurrent `increment`s never lose updates; a failed `increment` returns its error without poisoning the database
- **Bounded node memory**: `max_memory_bytes` is enforced. Clean nodes are evicted with CLOCK; dirty nodes, including locals and garbage held by long pins, are spilled to pages no durable image references, then evicted; loads and applies wait when spilling falls behind. **BREAKING**: disk-backed databases default to `512 MiB` and can no longer be unlimited. In-memory databases stay unlimited by default; with a limit, writes over it fail with `StorageError::MemoryLimitExceeded`
- **Every node fits on disk**: a node larger than a page continues in an overflow extent. **BREAKING**: keys over `1 KiB` and values over `max_value_bytes` (default `1 MiB`) fail at write time with `KeyTooLarge` or `ValueTooLarge`
- **Diagnostics**: `DatabaseStats` reports pinned versions, unreclaimed garbage and node memory

## Capabilities

### New Capabilities

- `mvcc-snapshots`: published versions, snapshot reads for transactions, per-call pins for reads outside transactions, lifetime pins for `collect` streams
- `commit-pipeline`: write buffer kill ordering, conflict detection, the sequencer, per-name apply order, ordered publication, cancellation safety, poisoning, implicit local commits
- `cow-btree`: copy-on-write node operations, one copy per node per commit, batched apply per name, retirement of replaced nodes
- `node-reclamation`: releasing garbage when no pin can reach it, background reclamation, page reuse rules, diagnostics
- `checkpointing`: WAL-only commit durability, redo-only batched WAL, shadow-image checkpoints, WAL truncation, recovery from the last image
- `node-cache`: the memory budget, eviction, spilling, backpressure, limits for in-memory databases, overflow extents, key and value size limits

### Modified Capabilities

- `btree-cursor`: a cursor reads one pinned, immutable version instead of loading "the current version" of nodes modified under it
- `session-management`: the shared in-memory database for locals gets a configurable memory limit
- `server-errors`: HTTP statuses for `KeyTooLarge`, `ValueTooLarge`, `MemoryLimitExceeded` and `Poisoned`

## Impact

- **`transaction.rs`**: write buffer kill handling; `Snapshot` replaced by a pinned version; `TransactionManager`'s `committed_writes`, `validate_and_record` and `cleanup_old_commits` replaced by the sequencer; commit pipeline; `GcCandidate` and `Epoch` removed
- **`database.rs`**: `roots` becomes `ArcSwap<Version>`; reads pin; `set_with_txn`, `kill_with_txn` and `flush_with_txn` removed; local writes become implicit commits; recovery starts from the last image; `dump` holds the checkpoint lock
- **`btree.rs`**: `ApplyCtx`, `Garbage` and `BTree::apply`; every mutation path converted to copy on write; `NodeCache::modify` and `try_modify` removed; kills retire subtrees instead of walking them; `NodeCache` rewritten with node states, CLOCK eviction, accounting and backpressure; the spiller
- **`wal.rs`, `wal/writer.rs`, `wal/recovery.rs`**: record changes, `append_batch`, format version `2`
- **`engine/file.rs`, `engine/superblock.rs`, `page/allocator.rs`**: checkpoint procedure, `live` and `image` bitmaps, copy-on-write metadata pages, dual superblock, file I/O via `spawn_blocking`, overflow extents and contiguous allocation, spill writes
- **Dependencies**: `arc-swap`, `imbl`
- **Public API**: new `StorageError` variants `Poisoned`, `KeyTooLarge`, `ValueTooLarge` and `MemoryLimitExceeded`; new `DatabaseStats` fields; new builder options for checkpoint triggers and `max_value_bytes`; `max_memory_bytes` enforced; behavior changes marked **BREAKING** above; `ConflictStrategy` unchanged
- **`rumps-server`**: `session.locals_max_memory_bytes` sets the limit on `locals_db`; the new errors are mapped to HTTP statuses; NDJSON `collect` streams hold a pin for as long as the response is open
