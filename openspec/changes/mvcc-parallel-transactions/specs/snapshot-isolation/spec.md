## ADDED Requirements

Phase B.

### Requirement: Snapshot root capture

When a transaction starts via `TransactionBuilder::start`, `Snapshot::roots` SHALL be populated from a single `ArcSwap` load of the current root map, retaining an `Arc` to it. The map SHALL NOT be cloned entry by entry, and no lock SHALL be acquired. The snapshot SHALL be immutable for the lifetime of the transaction.

#### Scenario: Snapshot captures current roots

- **WHEN** the root map contains `{^A: 10, ^B: 20}` as a transaction starts
- **THEN** the transaction's snapshot resolves `^A` to `10` and `^B` to `20`

#### Scenario: Snapshot is immutable after creation

- **WHEN** another transaction commits and changes `^A`'s root from `10` to `15`
- **THEN** the first transaction's snapshot still resolves `^A` to `10`

#### Scenario: Snapshot is `O(1)`

- **WHEN** a transaction starts against a database with `10^4` globals
- **THEN** capturing the snapshot performs one atomic load and no per-entry work

### Requirement: Snapshot roots are for reads only

The snapshot root SHALL be used for every read operation (`get`, `data`, `order`, `query`, `collect`). It SHALL NOT be used as the base for the commit's write application, and it SHALL NOT be used as a compare-and-swap expectation at commit.

#### Scenario: Reads use the snapshot root

- **WHEN** a transaction reads `^B{ 1 }` having never written to `^B`
- **THEN** the read traverses from the root captured at transaction start, not the current live root

#### Scenario: Read does not see concurrent commits

- **WHEN** transaction `A` starts, transaction `B` commits a write to `^A{ 2 }`, and then `A` reads `^A{ 2 }`
- **THEN** `A` does not see `B`'s value; `B`'s COW nodes are reachable only from `B`'s new root

#### Scenario: Read sees own writes

- **WHEN** a transaction sets `^A{ 1 } = "x"` and then reads `^A{ 1 }`
- **THEN** the read returns `"x"` from the transaction's write buffer

#### Scenario: Read sees own writes in order

- **WHEN** a transaction sets `^A{ 1,"x" } = 1`, kills `^A{ 1 }`, and then reads `^A{ 1,"x" }`
- **THEN** the read returns `None`, because buffered reads resolve by tick rather than letting any buffered write outrank a later kill of its ancestor

### Requirement: Writes rebase onto the current root

At commit, for each global the transaction modified, the commit path SHALL take that global's apply lock, read the **current** root from the live root map, apply the batch against that root, and install the result. A root that changed since the transaction's snapshot SHALL NOT be treated as a conflict.

The system SHALL NOT compare-and-swap the root from the snapshot value, and SHALL NOT fail a commit because the root moved.

#### Scenario: Disjoint writes to the same global both commit

- **WHEN** transaction `A` writes `^PATIENT{ 1,"NAME" }` and transaction `B` writes `^PATIENT{ 999,"DOB" }`, both from the same snapshot root, and both commit
- **THEN** both commits succeed; neither aborts, and both writes are present afterwards

#### Scenario: Rebase onto a moved root

- **WHEN** transaction `A` snapshotted `^X` at root `10`, transaction `B` commits moving it to `25`, and then `A` commits
- **THEN** `A` applies its batch to root `25` and installs the result; `A` does not receive a write conflict

#### Scenario: Overlapping keys still conflict

- **WHEN** transaction `A` and transaction `B` both write `^X{ 1 }` and `B` commits first
- **THEN** `A`'s validation fails with a write conflict; the conflict is detected at key level, not at root level

### Requirement: Correctness of rebasing

Rebasing SHALL NOT make the outcome depend on the order in which commits take a global's apply lock. Resolution SHALL follow the commit LSN, which the WAL append assigns, so two commits applied in either order resolve identically.

Rebasing is admissible because validation has already established that no other transaction committed a write to any key in this transaction's write set since its snapshot, and because a batch of messages applies identically to any root of the same tree.

#### Scenario: Validation precedes apply

- **WHEN** a commit reaches the apply step
- **THEN** its write set has already been validated and recorded, so no concurrently committed transaction wrote any key it writes

#### Scenario: Kill not covered by key-level validation

- **WHEN** transaction `A` kills `^FOO{ 1 }` and transaction `B` concurrently inserts `^FOO{ 1,"x" }`, and `B` commits first so it holds the lower LSN
- **THEN** both commit, `A`'s tombstone carries the higher `seq` and suppresses `B`'s insert, and the outcome matches commit order; a caller that wants to be told rather than resolved can select `ConflictStrategy::AbortOnKill`

#### Scenario: Kill loses to a later insert

- **WHEN** transaction `A` kills `^FOO{ 1 }` and commits, and transaction `B` then commits an insert of `^FOO{ 1,"x" }` with a higher LSN
- **THEN** `^FOO{ 1,"x" }` is present afterwards, whichever order the two batches reached `^FOO`'s apply lock in

### Requirement: Per-global apply locks

The system SHALL hold a per-global apply lock (sharded by `Name`) across the read of the current root, the batch application, and the installation of the new root. The critical section SHALL perform no disk I/O in the non-cascading case.

#### Scenario: Apply critical section is short

- **WHEN** a commit applies a batch that does not overflow the root's buffer
- **THEN** the critical section performs one node clone and one map replace, with no page read or write

#### Scenario: Disjoint globals do not contend

- **WHEN** transaction `A` commits to `^X` and transaction `B` commits to `^Y` concurrently
- **THEN** they take different apply locks and do not block each other

#### Scenario: Cascade runs outside the commit

- **WHEN** a batch application causes the root's buffer to exceed its budget
- **THEN** a cascade is queued for the background flusher; the commit does not run the cascade unless buffer memory exceeds the high-water mark

### Requirement: Private COW nodes are invisible before installation

COW nodes created during a commit's apply step SHALL be unreachable from any other transaction's snapshot root until the new root is installed.

#### Scenario: Private nodes unreachable

- **WHEN** transaction `A` creates COW nodes `[25, 26, 27]` with final root `27`
- **THEN** transactions holding older snapshot roots cannot reach `25`, `26`, or `27`, because those nodes are reachable only via root `27`, which is not in the live root map until installation completes
