## ADDED Requirements

### Requirement: `delete` removes the value at one key

`Transaction::delete(name, key)` and `Database::delete(name, key)` SHALL return `Result<()>`, and SHALL remove the value at `key` and nothing else. Entries of the key's descendants SHALL be kept, and no other entry SHALL be looked up, created, modified or removed. Deleting a key that has no value SHALL remove nothing and SHALL succeed. `Database::delete` on a local SHALL be an implicit commit, and on a global SHALL fail with `StorageError::GlobalRequiresTransaction`.

#### Scenario: Descendants are kept

- **WHEN** `^X` holds `{1,2,3} = "a"` and `{1,2,3,4} = "b"`, and a transaction deletes `^X{1,2,3}` and commits
- **THEN** `get ^X{1,2,3}` returns `None`, `get ^X{1,2,3,4}` returns `"b"`, and `data ^X{1,2,3}` returns `HasDescendants`

#### Scenario: Deleting the last key under a prefix

- **WHEN** `^X` holds only `{1,2,3} = "a"`, and a transaction deletes `^X{1,2,3}` and commits
- **THEN** `^X` is empty, and `data ^X{1}` and `data ^X{1,2}` return `NoData`

#### Scenario: Siblings are kept

- **WHEN** `^X` holds `{1,2,3} = "a"` and `{1,2,4} = "b"`, and a transaction deletes `^X{1,2,3}` and commits
- **THEN** `get ^X{1,2,4}` returns `"b"`, and `data ^X{1}` and `data ^X{1,2}` return `HasDescendants`

#### Scenario: Deleting a key with no value

- **WHEN** a transaction deletes `^X{9}`, which has no value, and commits
- **THEN** the commit succeeds and every key of `^X` reads back unchanged

#### Scenario: Deleting a local

- **WHEN** `Database::delete` is called on a local key that has a value
- **THEN** the value is gone when the call returns, and the key's descendants are kept

#### Scenario: Deleting a global outside a transaction

- **WHEN** `Database::delete` is called on a global key
- **THEN** it fails with `GlobalRequiresTransaction` and nothing is removed

### Requirement: A buffered delete hides only its own key

`Transaction::delete` SHALL replace a `Set` or `Delete` buffered at its key with `WriteOp::Delete`, and SHALL replace a `KillSubtree` or `KillSet` buffered at its key with `WriteOp::KillSubtree`, since the kill already removed the value. Reads within the transaction SHALL treat the snapshot entry at that key as absent, and SHALL NOT hide entries beneath it. A later `set` of the key SHALL replace the buffered delete, and a later `kill` of the key or of a prefix SHALL remove it like any other buffered write.

#### Scenario: Set then delete

- **WHEN** a transaction sets `^X{1} = "a"` and then deletes `^X{1}`
- **THEN** `get ^X{1}` returns `None` inside the transaction and after commit

#### Scenario: Delete then set

- **WHEN** a transaction deletes `^X{1}` and then sets `^X{1} = "b"`
- **THEN** `get ^X{1}` returns `"b"` inside the transaction and after commit

#### Scenario: Descendants stay visible inside the transaction

- **WHEN** `^X` holds `{1} = "a"` and `{1,2} = "b"`, and a transaction deletes `^X{1}` and then calls `get`, `data` and `collect` over `^X`
- **THEN** `get ^X{1}` returns `None`, `data ^X{1}` returns `HasDescendants`, and `collect` yields `({1,2}, "b")` and nothing for `{1}`

#### Scenario: Kill after delete

- **WHEN** a transaction deletes `^X{1,2}` and then kills `^X{1}`
- **THEN** no key under `^X{1}` exists inside the transaction or after commit

#### Scenario: Delete after kill

- **WHEN** a transaction kills `^X{1}` and then deletes `^X{1,2}`
- **THEN** no key under `^X{1}` exists after commit, and the commit succeeds

#### Scenario: Delete of a killed key

- **WHEN** `^X` holds `{1,2}`, and a transaction kills `^X{1}` and then deletes `^X{1}`
- **THEN** no key under `^X{1}` exists inside the transaction or after commit

#### Scenario: Delete after kill then set of the same key

- **WHEN** `^X` holds `{1,2}`, and a transaction kills `^X{1}`, sets `^X{1} = "a"`, and then deletes `^X{1}`
- **THEN** no key under `^X{1}` exists inside the transaction or after commit

### Requirement: A delete conflicts like a set

A delete of key `k` SHALL check and record the same conflict marks as a `set` of `k`. Under `ConflictStrategy::Abort`, it SHALL conflict with a concurrent commit that sets or deletes `k`, and with a concurrent commit that kills `k` or any ancestor of `k`. It SHALL NOT conflict with concurrent writes to descendants or siblings of `k`.

#### Scenario: Concurrent set of the same key

- **WHEN** `A` deletes `^X{1}`, `B` concurrently sets `^X{1}`, and `A` commits first
- **THEN** `B`'s commit fails with `WriteConflict`

#### Scenario: Concurrent kill of an ancestor

- **WHEN** `A` deletes `^X{1,2}`, `B` concurrently kills `^X{1}`, and `B` commits first
- **THEN** `A`'s commit fails with `WriteConflict`

#### Scenario: Concurrent write beneath

- **WHEN** `A` deletes `^X{1}` and `B` concurrently sets `^X{1,2}`
- **THEN** both commit, `^X{1}` has no value, and `^X{1,2}` has `B`'s value

### Requirement: A delete is one WAL record and one apply operation

A delete SHALL be logged as one `WalRecord::Delete { txn_id, name, key }`, and producing it SHALL NOT require reading the tree. `BTree::apply` SHALL apply it as `Op::Delete`, which SHALL NOT fail because of the key it carries. `Op::Delete(k)` and `Op::Kill(k)` SHALL share one range removal: `Kill(k)` SHALL remove `k` and every key that starts with `k`, never bounded by `k.prefix_upper_bound()`, and `Delete(k)` SHALL remove `[k, k]`, with the same merging and rebalancing. Recovery SHALL replay `Delete` records through `apply`. An in-memory database over its memory limit SHALL accept commits that only delete or kill.

#### Scenario: Recovery replays a delete

- **WHEN** a transaction deletes `^X{1}` and commits under `OnCommit`, and the process is killed before any checkpoint
- **THEN** after reopening, `get ^X{1}` returns `None` and the key's descendants are intact

#### Scenario: Deleting an entry in an internal node

- **WHEN** a commit deletes a key whose entry sits in an internal node
- **THEN** the tree stays balanced, every other key reads back, and the root the apply started from still reads the old contents

#### Scenario: Delete over the memory limit

- **WHEN** an in-memory database with a limit is over it and `Database::delete` is called on a local
- **THEN** the delete succeeds
