## MODIFIED Requirements (Phase B)

### Requirement: Transaction commit
`txn.commit` SHALL commit the transaction identified by the `"txn"` field. On success, the response SHALL be `{"ok": true}`. On conflict or other commit failure, the appropriate error response SHALL be returned.

The commit protocol SHALL execute these steps in order:
1. Apply buffered writes against the transaction's private COW root chain via direct B-tree calls (`btree.set_at` / `btree.kill_at`, not through `Database::set_with_txn` / `kill_with_txn`); under the Bε-tree, each `set_at` inserts a message into the private root's buffer (COW-cloning the root; flush cascades produce additional COW nodes as needed); this produces final COW roots and a per-transaction dirty node set (all `NodeId`s allocated during COW operations in this commit)
2. Validate the write set against recently committed transactions (`validate_and_record`; unchanged)
3. WAL append: write `Set`/`KillEntry` records for all buffered writes, plus `TxnCommit` record
4. WAL sync (ensures durability before modifying shared state)
5. Batched atomic root swap: acquire `Database::roots` write lock once; for each global the transaction modified, CAS `Database::roots[name]` from the snapshot's original root to the transaction's COW root; if any CAS fails (root was changed by a concurrent commit), the commit SHALL fail with a write conflict error; all CAS operations occur within the same lock acquisition
6. Register old roots for GC (push `GcCandidate { name, root: old_root, epoch }` for each replaced root)
7. Flush only the committing transaction's new (COW) pages to disk (using the per-transaction dirty node set, not the global `DirtyPageTracker`)
8. Mark the transaction as completed in the `TransactionManager`
9. Run GC pass (reclaim candidates whose epoch is older than all active snapshots)

#### Scenario: Successful commit
- **WHEN** a request contains `{"op": "txn.commit", "txn": "<token>"}` and the transaction has no conflicts
- **THEN** the server calls `Transaction::commit().await` and returns `{"ok": true}`

#### Scenario: Commit with write conflict (key-level)
- **WHEN** `txn.commit` is called and the transaction has a write-write conflict detected by `validate_and_record` (key-level)
- **THEN** the server returns `409` with the conflict error details; no root swap or WAL write occurs

#### Scenario: Commit with write conflict (root-level)
- **WHEN** `txn.commit` is called and key-level validation passes but the root CAS fails (another transaction swapped the root since this transaction's snapshot)
- **THEN** the server returns `409` with a write conflict error; the WAL records for this transaction are discarded (or a rollback record is appended)

#### Scenario: Commit already committed transaction
- **WHEN** `txn.commit` is called with a token for an already-committed transaction
- **THEN** the server returns `410` with an error indicating the transaction is not active

#### Scenario: Root swap conflict
- **WHEN** transaction A and transaction B both started from root `10` for `^X`, B commits first (swapping to root `25`), and then A attempts to commit
- **THEN** A's root swap fails because `Database::roots[^X]` is now `25`, not `10`; A receives a write conflict error

#### Scenario: Concurrent commits to different globals
- **WHEN** transaction A writes only to `^X` and transaction B writes only to `^Y`, and both commit concurrently
- **THEN** both commits succeed; their root swaps do not conflict (the root swap lock is held briefly for the batch, not per-global); each commit flushes only its own COW pages

#### Scenario: Crash between WAL sync and page flush
- **WHEN** the system crashes after step 4 (WAL sync) but before step 7 (page flush)
- **THEN** on recovery, WAL replay reconstructs the committed transaction's writes by replaying the key-level records through the Bε-tree's `set_at`/`kill_at` path; the COW roots are re-derived from replayed operations; no data is lost

#### Scenario: Crash before WAL sync
- **WHEN** the system crashes before step 4 (WAL sync) completes
- **THEN** the transaction is not durable; on recovery, the WAL does not contain a `TxnCommit` record for this transaction, so its writes are discarded; `Database::roots` was never modified (root swap had not occurred); any COW nodes allocated during the commit are orphaned and reclaimed by GC

### Requirement: Transaction storage
Active transactions SHALL be stored in a concurrent map keyed by UUID, associated with their owning session ID. The server SHALL support concurrent requests using different transactions. Concurrent transactions writing to different globals SHALL be able to commit in parallel without serialization.

#### Scenario: Multiple transactions on one session
- **WHEN** a session starts two transactions
- **THEN** both are tracked independently with their own tokens and can be used concurrently

#### Scenario: Parallel commits to disjoint globals
- **WHEN** transaction A writes to `^PATIENT` and transaction B writes to `^ORDER`, and both commit at the same time
- **THEN** both commits succeed without blocking each other; the root swaps, WAL appends, and flushes proceed concurrently (the root swap lock is shared only briefly for the batched CAS)

### Requirement: Per-transaction dirty node tracking
Each transaction SHALL maintain a set of `NodeId`s that it allocated during COW operations (the "dirty set"). Every call to `NodeCache::clone_node` during the commit's B-tree operations SHALL add the new `NodeId` to this set. At flush time (step 7), only pages corresponding to `NodeId`s in this set are flushed to disk.

#### Scenario: Dirty set tracks COW allocations
- **WHEN** a transaction's commit applies 5 writes, causing 3 COW node allocations (3 root clones; most writes only clone the root under the Bε-tree) and 1 flush cascade (cloning 1 additional child)
- **THEN** the transaction's dirty set contains 4 `NodeId`s

#### Scenario: Flush scoped to dirty set
- **WHEN** two transactions commit concurrently, A with dirty set `{100, 101, 102}` and B with dirty set `{200, 201}`
- **THEN** A's flush writes pages for nodes `100, 101, 102` only; B's flush writes pages for nodes `200, 201` only; they do not interfere
