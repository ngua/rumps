## ADDED Requirements

### Requirement: Commit durability is the WAL alone

The commit path SHALL NOT write the data file and SHALL NOT fsync it. Under `SyncMode::OnCommit`, a commit SHALL be durable once its WAL records are fsynced. Spills by the background spiller are not part of the commit path.

#### Scenario: Commit writes no pages

- **WHEN** a transaction commits on a disk-backed database
- **THEN** no node page, bitmap page, registry page or superblock is written, and the data file is not fsynced

#### Scenario: Durable after a crash

- **WHEN** a commit returns under `OnCommit` and the process is killed before any checkpoint
- **THEN** reopening the database restores the commit

### Requirement: The WAL is redo-only with one append per commit

`WalRecord::Set` SHALL NOT carry an `old` value, and SHALL carry the `Value` it sets in place of `new: NodeData`. A kill SHALL be logged as one `WalRecord::Kill { txn_id, name, key }`, and `WalRecord::KillEntry` SHALL be removed. Producing either record SHALL NOT require reading the tree. A commit SHALL append all of its records with one `WalWriter::append_batch` call. The WAL file format version SHALL be `2`, and opening a version `1` WAL SHALL fail with a format version error.

#### Scenario: Large kill

- **WHEN** a transaction kills a subtree with `10^5` entries and commits
- **THEN** exactly one `Kill` record is written for it, and the subtree is not read

#### Scenario: Set without a prior read

- **WHEN** a transaction sets a key and commits
- **THEN** the commit does not read the key's previous value

#### Scenario: Version `1` WAL rejected

- **WHEN** a database whose WAL files have format version `1` is opened
- **THEN** opening fails with a format version error

### Requirement: Checkpoints write shadow images

A checkpoint SHALL make a pinned version durable as a new image without writing any page that the durable image references. It SHALL walk from the version's global roots, descending only into nodes whose first page is not in the durable image, and SHALL include every node it visits in the new image, writing those not already on disk; nodes already spilled SHALL NOT be written again. It SHALL write the registry for its globals and the allocation bitmap, each to pages outside the durable image, then fsync the data file. It SHALL then write the inactive one of two superblock slots with the next generation and the version's WAL sequence, and fsync again. A checkpoint SHALL NOT write local trees, and no page of a local tree SHALL be part of an image. The data file format version SHALL be `2`, and opening a version `1` data file SHALL fail with a format version error.

#### Scenario: Crash during a checkpoint

- **WHEN** the process is killed at any point during a checkpoint
- **THEN** reopening the database uses the previous image plus the WAL and loses no committed transaction

#### Scenario: Only new reachable nodes are written

- **WHEN** a checkpoint runs after commits that modified `10` leaves of a large tree, and nothing was spilled
- **THEN** it writes those leaves and their ancestors, and no other node

#### Scenario: Spilled nodes join the image

- **WHEN** a checkpoint runs after some of the modified leaves were spilled
- **THEN** it writes only the ones not spilled, and the new image includes the pages of all of them

#### Scenario: Superblock selection

- **WHEN** a database is opened
- **THEN** the valid superblock slot with the higher generation is used, and a slot that fails its checksum is ignored

#### Scenario: Locals are not persisted

- **WHEN** a checkpoint runs on a database that has locals
- **THEN** the checkpoint writes no node of a local tree, the new image includes no page of one, and the registry contains only globals

### Requirement: The persisted bitmap covers the image

The bitmap written by a checkpoint SHALL mark every page reachable from the image's roots and every metadata page of the image. The only other pages it marks SHALL be pages retired but still pinned when the checkpoint ran.

#### Scenario: Reachable pages are not reused after a reopen

- **WHEN** a database is reopened after a checkpoint and new nodes are allocated
- **THEN** no page reachable from the recovered roots is allocated again

### Requirement: Background checkpointing

A background task SHALL checkpoint when the first of three thresholds is reached: the WAL written since the last checkpoint exceeds a size (default `64 MiB`), the number of pages allocated since the last checkpoint exceeds a count (default `16384`), or an interval elapses (default `60` seconds). Each threshold SHALL be a `DatabaseBuilder` option. The interval trigger SHALL do nothing when no commit has been published since the last checkpoint. Triggers that fire while a checkpoint is running SHALL cause at most one further checkpoint. `Database::close`, explicit flushes, and dropping the last `Database` handle SHALL also checkpoint. Checkpoints SHALL NOT run concurrently with one another.

#### Scenario: Defaults

- **WHEN** a database is opened without checkpoint options
- **THEN** it checkpoints after `64 MiB` of WAL, after `16384` allocated pages, or after `60` seconds, whichever comes first

#### Scenario: Idle database

- **WHEN** the interval elapses and no commit has been published since the last checkpoint
- **THEN** no checkpoint is written

#### Scenario: Triggers during a checkpoint coalesce

- **WHEN** the WAL and allocated page thresholds are both crossed several times while a checkpoint is running
- **THEN** exactly one further checkpoint runs after it

#### Scenario: Each node is written once per checkpoint

- **WHEN** `100` transactions modify the same leaf between two checkpoints, with memory below the budget
- **THEN** only the leaf's latest version is written, once, by the second checkpoint

### Requirement: The WAL is truncated after a checkpoint

After a checkpoint's superblock is durable, WAL files whose records all precede the checkpoint's WAL sequence SHALL be deleted.

#### Scenario: The WAL does not grow without bound

- **WHEN** commits and checkpoints alternate over many WAL files' worth of records
- **THEN** only WAL files containing records after the last checkpoint remain

### Requirement: Recovery replays from the last image

Opening a database SHALL load the image from the selected superblock slot, then replay in log order every committed transaction whose records follow the slot's WAL sequence, applying each with one `BTree::apply` per name. The superblock's WAL sequence, not any WAL `Checkpoint` record, SHALL determine where replay starts. Transactions without a `TxnCommit` record SHALL be discarded.

#### Scenario: Replay starts after the image

- **WHEN** a database is reopened after a checkpoint at WAL sequence `S` followed by further commits
- **THEN** only transactions whose records follow `S` are replayed

#### Scenario: Crash between the superblock switch and WAL truncation

- **WHEN** the process is killed after a checkpoint's superblock is durable and before its WAL `Checkpoint` record is written
- **THEN** recovery does not replay any transaction that the image already contains

### Requirement: Dump archives a single image

`Database::dump` SHALL checkpoint and SHALL hold the checkpoint lock until the archive is complete.

#### Scenario: Dump during writes

- **WHEN** transactions commit while a dump is in progress
- **THEN** the archive opens as a consistent database that contains at least every commit published before the dump began

### Requirement: File I/O does not block the async runtime

Blocking calls on the data file (`read_exact_at`, `write_all_at`, `sync_all`) SHALL run through `spawn_blocking` or an equivalent, never directly on a runtime worker thread.

#### Scenario: Cache miss

- **WHEN** a read loads a node from disk
- **THEN** the page read runs off the runtime worker thread
