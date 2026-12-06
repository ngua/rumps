## MODIFIED Requirements

### Requirement: Transaction commit
`txn.commit` SHALL commit the transaction identified by the `"txn"` field. On success, the response SHALL be `{"ok": true}`. On conflict or other commit failure, the appropriate error response SHALL be returned.

The commit protocol SHALL execute these steps in order:
1. Apply buffered writes against the transaction's private COW root chain via direct B-tree calls (not through `Database::set_with_txn` / `kill_with_txn`); this produces final COW roots and a per-transaction dirty node set
2. Validate the write set against recently committed transactions (`validate_and_record`; unchanged)
3. WAL append: write `Set`/`KillEntry` records for all buffered writes, plus `TxnCommit` record
4. WAL sync (ensures durability before modifying shared state)
5. Batched atomic root swap: acquire `Database::roots` write lock once; for each global the transaction modified, CAS `Database::roots[name]` from the snapshot's original root to the transaction's COW root; if any CAS fails (root was changed by a concurrent commit), the commit SHALL fail with a write conflict error; all CAS operations occur within the same lock acquisition
6. Register old roots for GC
7. Flush only the committing transaction's new (COW) pages to disk
8. Mark the transaction as completed in the `TransactionManager`
9. Run GC pass

#### Scenario: Successful commit
- **WHEN** a request contains `{"op": "txn.commit", "txn": "<token>"}` and the transaction has no conflicts
- **THEN** the server calls `Transaction::commit().await` and returns `{"ok": true}`

#### Scenario: Commit with write conflict
- **WHEN** `txn.commit` is called and the transaction has a write conflict (key-level or root-level)
- **THEN** the server returns `409` with the conflict error details

#### Scenario: Commit already committed transaction
- **WHEN** `txn.commit` is called with a token for an already-committed transaction
- **THEN** the server returns `410` with an error indicating the transaction is not active

#### Scenario: Root swap conflict
- **WHEN** transaction A and transaction B both started from root `10` for `^X`, B commits first (swapping to root `25`), and then A attempts to commit
- **THEN** A's root swap fails because `Database::roots[^X]` is now `25`, not `10`; A receives a write conflict error

#### Scenario: Concurrent commits to different globals
- **WHEN** transaction A writes only to `^X` and transaction B writes only to `^Y`, and both commit concurrently
- **THEN** both commits succeed; their root swaps do not conflict (the root swap lock is held briefly for the batch, not per-global)

#### Scenario: Crash between WAL sync and page flush
- **WHEN** the system crashes after step 4 (WAL sync) but before step 7 (page flush)
- **THEN** on recovery, WAL replay reconstructs the committed transaction's writes; the COW roots are re-derived from replayed operations; no data is lost

#### Scenario: Crash before WAL sync
- **WHEN** the system crashes before step 4 (WAL sync) completes
- **THEN** the transaction is not durable; on recovery, the WAL does not contain a `TxnCommit` record for this transaction, so its writes are discarded; `Database::roots` was never modified (root swap had not occurred)

### Requirement: Transaction storage
Active transactions SHALL be stored in a concurrent map keyed by UUID, associated with their owning session ID. The server SHALL support concurrent requests using different transactions. Concurrent transactions writing to different globals SHALL be able to commit in parallel without serialization.

#### Scenario: Multiple transactions on one session
- **WHEN** a session starts two transactions
- **THEN** both are tracked independently with their own tokens and can be used concurrently

#### Scenario: Parallel commits to disjoint globals
- **WHEN** transaction A writes to `^PATIENT` and transaction B writes to `^ORDER`, and both commit at the same time
- **THEN** both commits succeed without blocking each other; the root swaps, WAL appends, and flushes proceed concurrently (the root swap lock is shared only briefly for the batched CAS)
