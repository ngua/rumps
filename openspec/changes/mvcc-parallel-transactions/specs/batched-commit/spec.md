## ADDED Requirements

Phase 0.

### Requirement: Batched write application

The commit path SHALL apply a transaction's writes for a global as a single batched operation via `BTree::apply_batch(root, &Batch) -> Result<NodeId>`. It SHALL NOT stream writes key by key through `Database::set_with_txn` / `kill_with_txn`.

`Batch` SHALL be a dedicated type carrying point entries, tombstone ranges, and the commit LSN together:

- `entries`: point messages, sorted by key, at most one per key
- `tombstones`: subtree-delete ranges, sorted by start and non-overlapping
- `lsn`: the commit LSN carried by every entry and tombstone in the batch

A slice of point entries SHALL NOT be the parameter type, because a subtree delete is not a point message and cannot be expressed as one. `Batch::build` SHALL be the only constructor, so that the sorting, deduplication, and single-LSN invariants hold by construction rather than by convention.

In Phase 0 the key fields of `BufferEntry` and `Tombstone` SHALL be `Key`. They become `EncodedKey` in Phase A, when the encoding exists; Phase 0 SHALL NOT be specified in terms of `EncodedKey`.

#### Scenario: One root modification per global per commit

- **WHEN** a transaction with `1000` buffered writes to `^A` commits
- **THEN** exactly one root modification occurs for `^A`, not `1000`

#### Scenario: Multiple globals batched independently

- **WHEN** a transaction writes to `^A` and `^B` and commits
- **THEN** two batches are built and two `apply_batch` calls are made, one per global

#### Scenario: Deduplicated writes

- **WHEN** a transaction sets `^A{ 1 }` three times before committing
- **THEN** the batch contains one entry for key `[1]`, carrying the last value

#### Scenario: A kill is carried as a tombstone, not an entry

- **WHEN** a transaction kills `^A{ 1 }` and sets `^A{ 2 }`, then commits
- **THEN** the batch for `^A` holds one entry for key `[2]` and one tombstone covering `[1]`; the kill is not representable as a `Message`

### Requirement: Intra-transaction write ordering

The transaction write buffer SHALL record the order of operations within the transaction: `BTreeMap<(Name, Key), (Tick, WriteOp)>`, where `Tick` is a per-transaction counter incremented on every `set`, `delete`, and `kill`. The separate `deleted_subtrees` set SHALL be removed; a kill is `WriteOp::KillSubtree` carrying its `Tick`.

`Batch::build` SHALL resolve each `KillSubtree` at tick `t` against buffered writes to its descendants:

- a descendant write with tick `< t` SHALL be dropped from the batch
- a descendant write with tick `> t` SHALL be kept
- the kill SHALL become one tombstone over the killed key's range

Reads within the transaction (`get`, `data`, `order`, `query`, `collect`) SHALL resolve buffered state by the same tick ordering. A buffered write SHALL NOT unconditionally take precedence over a buffered kill of its ancestor.

#### Scenario: Set then kill of the ancestor

- **WHEN** a transaction sets `^A{ 1,"x" } = 1` and then kills `^A{ 1 }`
- **THEN** `^A{ 1,"x" }` is absent both when read inside the transaction and after commit

#### Scenario: Kill then set of a descendant

- **WHEN** a transaction kills `^A{ 1 }` and then sets `^A{ 1,"x" } = 1`
- **THEN** `^A{ 1,"x" }` has its value both when read inside the transaction and after commit

#### Scenario: Nested kills

- **WHEN** a transaction kills `^A{ 1,2 }`, sets `^A{ 1,2,3 } = 1`, and then kills `^A{ 1 }`
- **THEN** every key under `^A{ 1 }` is absent after commit; the last kill supersedes both earlier operations

#### Scenario: Same key resolves by tick, not by operation kind

- **WHEN** a transaction deletes `^A{ 1 }` and then sets `^A{ 1 } = 2`
- **THEN** `^A{ 1 }` has value `2`; the reverse order leaves it absent

### Requirement: Commit durability is the WAL alone

A commit's durability boundary SHALL be "WAL record appended and synced". The commit path SHALL NOT write data pages, SHALL NOT write allocator bitmap pages, SHALL NOT write the registry chain, and SHALL NOT fsync the data file.

#### Scenario: Commit performs one fsync

- **WHEN** a transaction commits with `SyncMode::OnCommit`
- **THEN** exactly one fsync occurs (the WAL); the data file is not synced

#### Scenario: No page writes on commit

- **WHEN** a transaction commits
- **THEN** no data page, bitmap page, or registry page is written to the data file

### Requirement: Background checkpointing

The system SHALL run a background checkpointer that flushes dirty data pages, writes changed bitmap pages, writes the registry chain, fsyncs the data file, and appends a `WalRecord::Checkpoint`. It SHALL be triggered by an interval and by a dirty-page high-water mark. Explicit flush (`Database::flush`, close) SHALL remain available.

#### Scenario: Checkpoint batches many commits

- **WHEN** `100` transactions commit between two checkpoints
- **THEN** the pages they dirtied are written once by the checkpointer, not `100` times

#### Scenario: Recovery between checkpoints

- **WHEN** the system crashes after commits that no checkpoint has covered
- **THEN** recovery replays the WAL from the last checkpoint and reconstructs all committed state, including the `name` to root mapping

### Requirement: Dirty bitmap page tracking

`flush_metadata` SHALL write only bitmap pages that have changed since the last flush. It SHALL NOT serialize and rewrite the entire allocator bitmap.

#### Scenario: Only changed bitmap pages written

- **WHEN** a checkpoint follows commits that allocated pages covered by `2` bitmap pages
- **THEN** `2` bitmap pages are written, not every bitmap page in the database

### Requirement: Redo-only WAL

`WalRecord::Set` SHALL NOT carry an `old` field. Recovery SHALL be pure redo. The write path SHALL NOT perform a read of the existing value for the purpose of logging.

#### Scenario: No pre-write read

- **WHEN** a `Set` is applied during commit
- **THEN** no root-to-leaf descent is performed to capture a previous value

#### Scenario: Aborted transaction needs no undo

- **WHEN** a transaction aborts, or the system crashes before its `TxnCommit` is synced
- **THEN** its writes are discarded without replaying undo information, because the shared tree was never modified

### Requirement: Logical subtree kill records

A `KILL` SHALL be logged as a single `WalRecord::KillSubtree { txn_id, name, key }` record. The per-entry `WalRecord::KillEntry` record SHALL be removed. The kill path SHALL NOT walk the subtree in order to log it.

#### Scenario: One record per kill

- **WHEN** a transaction kills a subtree containing `10^5` entries
- **THEN** one WAL record is written and no subtree walk occurs

#### Scenario: Kill replay

- **WHEN** recovery encounters a `KillSubtree` record for a committed transaction
- **THEN** it replays it through `kill_at`, reproducing the deletion

### Requirement: Batched WAL append

`WalWriter` SHALL provide `append_batch(&[WalRecord]) -> Result<Lsn>` that performs one channel round trip and one reply for the whole batch. The commit path SHALL use it.

#### Scenario: One round trip per commit

- **WHEN** a transaction with `1000` writes commits
- **THEN** one `append_batch` call is made, not `1000` `append` calls

### Requirement: The commit LSN is assigned by the WAL append

The commit LSN SHALL be assigned at the WAL's ordering point, inside `append_batch`, and returned to the caller. It SHALL be stamped into the records that append writes, so recovery reads it back rather than inferring it from replay position. There SHALL NOT be a separate LSN counter allocated before the append.

The commit protocol order SHALL therefore be: build batches, validate and record, `append_batch` (assigning the LSN), sync, apply each batch stamped with the returned LSN.

LSN order SHALL be the only order that governs message resolution. The order in which commits reach a given global's apply lock SHALL NOT affect the resolved state.

#### Scenario: LSN order matches log order

- **WHEN** two transactions commit concurrently and receive LSNs `5` and `6`
- **THEN** their records appear in the log in LSN order, and the record carrying LSN `5` precedes the one carrying LSN `6`

#### Scenario: Recovery reconstructs the same LSN

- **WHEN** recovery replays a committed transaction's records
- **THEN** every message is stamped with the LSN read from the record, which equals the LSN used before the crash, so every key resolves to the same value it resolved to before the crash

#### Scenario: Apply order does not change the outcome

- **WHEN** a commit with LSN `5` kills `^FOO{ 1 }`, a commit with LSN `6` sets `^FOO{ 1,"x" }`, and the two reach `^FOO`'s apply lock in either order
- **THEN** `^FOO{ 1,"x" }` is present afterwards in both cases, because resolution follows LSN `5 < 6` and not arrival order

#### Scenario: Buffer receives out-of-order sequence numbers

- **WHEN** a node's buffer receives a batch stamped LSN `6` and then a batch stamped LSN `5`
- **THEN** the buffer remains sorted by `(key, seq)` and resolution still returns the highest `seq` per key; the implementation does not assume ascending arrival

### Requirement: Lock-free root map

`Database::roots` SHALL be an `ArcSwap<Arc<BTreeMap<Name, NodeId>>>`. Read operations SHALL resolve roots without acquiring a lock. Installing new roots SHALL be a copy-on-write replace performed under a commit mutex.

#### Scenario: Reads take no lock

- **WHEN** a read operation resolves a global's root
- **THEN** it performs a single atomic load; no read-write lock is acquired

#### Scenario: Snapshot needs no clone

- **WHEN** a transaction starts and captures the root map
- **THEN** it retains an `Arc` to the current map; the map is not cloned entry by entry

### Requirement: Fingerprint-based conflict validation

Write-write conflict detection SHALL use a sharded concurrent map from a `64`-bit fingerprint of `(name, key)` to the timestamp of the last transaction that wrote it. Validation SHALL be `O(|write_set|)` lock-free lookups. It SHALL NOT hold a single global lock across a scan of recent commits, and it SHALL NOT retain a per-transaction set of `(Name, Key)` pairs.

Reclamation of stale fingerprints SHALL run on a background task against a watermark, not on the commit path.

Every committing transaction SHALL record its write set, whatever its `ConflictStrategy`. `ConflictStrategy::Overwrite` SHALL skip the validation step only; it SHALL NOT skip recording.

#### Scenario: Validation does not serialize commits

- **WHEN** two transactions with disjoint write sets validate concurrently
- **THEN** neither blocks the other

#### Scenario: Overlapping writes still conflict

- **WHEN** transaction `A` commits a write to `^X{ 1 }` after transaction `B` started, and `B` also writes `^X{ 1 }`
- **THEN** `B`'s validation fails with a write conflict

#### Scenario: Fingerprint collision is safe

- **WHEN** two distinct keys hash to the same fingerprint
- **THEN** the later transaction may abort spuriously and retry; no update is lost

#### Scenario: `Overwrite` still records

- **WHEN** transaction `A` with `ConflictStrategy::Overwrite` commits a write to `^X{ 1 }`, and transaction `B` with `ConflictStrategy::Abort` then validates a write to `^X{ 1 }`
- **THEN** `B`'s validation fails; `A`'s write is visible to validation even though `A` performed none

### Requirement: Kill-range conflict detection

`ConflictStrategy` SHALL offer three variants: `Abort` (the default, key-level conflicts), `AbortOnKill` (key-level conflicts plus kill-range overlap), and `Overwrite` (no validation). `Merge` SHALL NOT be introduced.

Alongside the fingerprint map, the system SHALL retain the key ranges of committed `KillSubtree` operations with their commit LSNs, reclaimed by the same background watermark sweep. Under `AbortOnKill`, validation SHALL additionally fail when:

- a kill range committed after the transaction's snapshot covers any key in its write set, or
- the transaction's own kill range covers a key written by a transaction that committed after its snapshot

Under `Abort` and `Overwrite`, kill-range overlap SHALL NOT be a conflict; the outcome is resolved by LSN and therefore by commit order.

#### Scenario: Kill-range overlap aborts under `AbortOnKill`

- **WHEN** transaction `A` kills `^ORDER{ 42 }`, transaction `B` with `AbortOnKill` writes `^ORDER{ 42,"ITEM",7 }`, and `A` commits first
- **THEN** `B`'s validation fails with a write conflict, although no key appears in both write sets

#### Scenario: Kill-range overlap in the other direction

- **WHEN** transaction `B` writes `^ORDER{ 42,"ITEM",7 }` and commits, and transaction `A` with `AbortOnKill` then commits a kill of `^ORDER{ 42 }`
- **THEN** `A`'s validation fails

#### Scenario: Default strategy is unaffected

- **WHEN** the same pair commits under `ConflictStrategy::Abort`
- **THEN** both succeed, and the outcome follows LSN order

#### Scenario: Disjoint kills do not conflict

- **WHEN** transaction `A` kills `^ORDER{ 42 }` and transaction `B` with `AbortOnKill` writes `^ORDER{ 43,"ITEM",1 }`
- **THEN** both commit; the ranges do not overlap

#### Scenario: No kills means no added cost

- **WHEN** a transaction with `AbortOnKill` validates in a window during which no kill has committed
- **THEN** the retained kill-range list is empty and validation performs the same work as `Abort`

### Requirement: Cursor-based `$ORDER` and `$QUERY`

`order_internal` and `query_internal` SHALL be implemented on `Cursor` (seek once, then advance). They SHALL NOT perform a fresh root-to-leaf descent per step.

#### Scenario: `$ORDER` loop cost

- **WHEN** an `$ORDER` loop iterates over `N` siblings
- **THEN** total node accesses are `O(N)`, not `O(N * height)`

#### Scenario: `$QUERY` traversal cost

- **WHEN** `$QUERY` walks `N` successive keys
- **THEN** each step is `O(1)` amortized rather than `O(height)`

### Requirement: File I/O off the async runtime

Blocking file operations (`read_exact_at`, `write_all_at`, `sync_all`) SHALL NOT be called directly inside `async fn`s on a runtime worker. They SHALL be dispatched via `spawn_blocking` or an equivalent.

#### Scenario: Page read does not stall a worker

- **WHEN** a node is read from disk during a tree traversal
- **THEN** the blocking read runs off the runtime worker thread
