## MODIFIED Requirements

Phase B.

### Requirement: Transaction commit

`txn.commit` SHALL commit the transaction identified by the `"txn"` field. On success, the response SHALL be `{"ok": true}`. On conflict or other commit failure, the appropriate error response SHALL be returned.

The commit protocol SHALL execute these steps in order:

1. Build one `Batch` per modified global from the write buffer, resolving kill-versus-descendant ordering by tick; derive ancestor `Set(prefix, with_descendants())` messages from the batch and deduplicate them; write blob extents for values at or above `INLINE_VALUE_MAX`
2. Validate and record the write set via fingerprint lookups, plus kill-range checks under `ConflictStrategy::AbortOnKill`
3. WAL `append_batch`: redo records (`Set`, `KillSubtree`) plus `TxnCommit`. The append **assigns and returns the commit LSN**, which is then stamped into each `Batch` as the `seq` of every message in the commit
4. WAL sync
5. For each modified global: take that global's apply lock, read the **current** root, `apply_batch` against it, install the new root into the root map, and push `GcCandidate::Root` for the old root
6. Mark the transaction completed in the `TransactionManager`; deallocate COW nodes superseded within this commit

The commit path SHALL NOT write data pages, write allocator bitmap pages, write the registry chain, or fsync the data file. It SHALL NOT compare-and-swap roots from the snapshot, and SHALL NOT run a GC pass or a flush cascade inline.

There SHALL NOT be a separate LSN allocation step before the WAL append: one order must govern the log, the tree's `seq` resolution, and recovery.

#### Scenario: LSN comes from the append

- **WHEN** a transaction commits
- **THEN** the `seq` stamped on its messages is the value `append_batch` returned, and no counter was read before the append

#### Scenario: Successful commit

- **WHEN** a request contains `{"op": "txn.commit", "txn": "<token>"}` and the transaction has no conflicts
- **THEN** the server calls `Transaction::commit().await` and returns `{"ok": true}`

#### Scenario: Commit with write conflict

- **WHEN** `txn.commit` is called and validation finds a write-write conflict
- **THEN** the server returns `409` with the conflict details; no WAL write and no root installation occurs

#### Scenario: Commit already committed transaction

- **WHEN** `txn.commit` is called with a token for an already-committed transaction
- **THEN** the server returns `410` with an error indicating the transaction is not active

#### Scenario: Commit performs one fsync

- **WHEN** a transaction commits under `SyncMode::OnCommit`
- **THEN** exactly one fsync occurs (the WAL); the data file is not synced

#### Scenario: Moved root is not a conflict

- **WHEN** transaction `A` and transaction `B` both started from root `10` for `^X`, `B` commits first installing root `25`, and then `A` commits
- **THEN** `A` applies its batch to root `25` and succeeds; it does not receive a write conflict

#### Scenario: Concurrent commits to the same global

- **WHEN** transaction `A` writes only `^X{ 1 }` and transaction `B` writes only `^X{ 2 }`, and both commit concurrently
- **THEN** both succeed, serialized only for the duration of `^X`'s apply lock, and both writes are present afterwards

#### Scenario: Concurrent commits to different globals

- **WHEN** transaction `A` writes only to `^X` and transaction `B` only to `^Y`, and both commit concurrently
- **THEN** both succeed without contending, since they take different apply locks

#### Scenario: Crash between WAL sync and checkpoint

- **WHEN** the system crashes after step `4` but before the checkpointer has written the affected pages
- **THEN** recovery replays the redo records from the last checkpoint through `apply_batch`, re-stamping each batch with the LSN read from its record, reconstructing the roots; no committed data is lost and every key resolves as it did before the crash

#### Scenario: Crash before WAL sync

- **WHEN** the system crashes before step `4` completes
- **THEN** the WAL contains no `TxnCommit` for the transaction, so its writes are discarded; the root map was never modified; any COW nodes it allocated are orphaned and reclaimed

### Requirement: Batched write application at commit

The commit path SHALL apply each global's writes as a single `apply_batch` call. It SHALL NOT stream writes key by key through `Database::set_with_txn` / `kill_with_txn`, and it SHALL NOT modify the root once per write.

#### Scenario: One root modification per global

- **WHEN** a transaction with `1000` writes to `^A` commits
- **THEN** exactly one root node is allocated for `^A` (plus any cascade nodes), not `1000`

#### Scenario: No per-write read

- **WHEN** a `Set` is applied during commit
- **THEN** no root-to-leaf descent is performed to capture a previous value for logging

#### Scenario: Kill does not walk its subtree

- **WHEN** a transaction kills a subtree containing `10^5` entries and commits
- **THEN** one `KillSubtree` WAL record is written and no subtree walk occurs

### Requirement: Transaction storage

Active transactions SHALL be stored in a concurrent map keyed by UUID, associated with their owning session ID. The server SHALL support concurrent requests using different transactions. Concurrent transactions writing disjoint keys SHALL be able to commit in parallel, whether or not they target the same global.

#### Scenario: Multiple transactions on one session

- **WHEN** a session starts two transactions
- **THEN** both are tracked independently with their own tokens and can be used concurrently

#### Scenario: Parallel commits within one global

- **WHEN** `N` transactions each write distinct keys in `^PATIENT` and commit at the same time
- **THEN** all `N` succeed, and throughput scales with `N` up to the point of key-level conflict

### Requirement: Per-transaction dirty node tracking

Each transaction SHALL track the `NodeId`s it allocated during COW operations. The set SHALL be filtered to nodes reachable from the final root of each modified global; superseded nodes SHALL be deallocated rather than retained. The checkpointer uses this tracking to know which pages are outstanding; the commit path SHALL NOT flush them.

#### Scenario: Dirty set excludes superseded nodes

- **WHEN** a commit allocates `5` nodes of which `2` are superseded within the same commit
- **THEN** the dirty set holds `3` nodes and the other `2` are deallocated

#### Scenario: Pages written by the checkpointer

- **WHEN** two transactions commit concurrently and the checkpointer later runs
- **THEN** it writes the union of their outstanding pages once, in page order; neither commit wrote pages itself

### Requirement: Conflict strategies

`ConflictStrategy` SHALL offer `Abort` (the default), `AbortOnKill`, and `Overwrite`. A `Merge` strategy SHALL NOT be introduced; rebasing onto the current root (see the snapshot-isolation capability) removes the structural conflicts such a strategy would have resolved.

`AbortOnKill` SHALL behave as `Abort` and additionally fail when a concurrently committed kill range covers a key in this transaction's write set, or when this transaction's kill range covers a key written by a transaction that committed after its snapshot. The kill-range checks are specified in the `batched-commit` capability.

`Overwrite` SHALL skip validation only. It SHALL still record its write set, so that other transactions detect conflicts against it.

#### Scenario: Abort on key-level conflict

- **WHEN** a transaction with `ConflictStrategy::Abort` loses a key-level conflict
- **THEN** it fails with a write conflict error and is retriable

#### Scenario: Overwrite skips validation but records

- **WHEN** a transaction with `ConflictStrategy::Overwrite` commits
- **THEN** its own validation is skipped, its writes win by LSN order, and its write set is recorded so a concurrent `Abort` transaction writing the same key still conflicts

#### Scenario: `AbortOnKill` catches a concurrent kill

- **WHEN** a transaction with `ConflictStrategy::AbortOnKill` writes `^ORDER{ 42,"ITEM",7 }` and a concurrently committed transaction killed `^ORDER{ 42 }`
- **THEN** it fails with a write conflict, although the two write sets share no key

#### Scenario: Default strategy keeps commit-order resolution

- **WHEN** the same pair commits under `ConflictStrategy::Abort`
- **THEN** both succeed and the outcome follows LSN order
