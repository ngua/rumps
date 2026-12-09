## ADDED Requirements

### Requirement: A kill removes the buffered writes it supersedes

`Transaction::kill` SHALL remove every buffered write for the killed key and its descendants before buffering the kill. Writes buffered after the kill SHALL be kept. A `set` of a key with a buffered kill SHALL keep the kill and buffer its value with it, as `WriteOp::KillSet`, and SHALL NOT make the snapshot entries beneath that key visible again. Reads within the transaction SHALL treat a snapshot entry as absent when its key, or any prefix of its key, has a buffered kill. A buffered write SHALL be visible only if no kill of the same key or one of its prefixes was buffered after it. A commit SHALL apply a kill and a value buffered together at one key as the kill followed by the set.

#### Scenario: Set then kill

- **WHEN** a transaction sets `^A{1,"x"} = 1` and then kills `^A{1}`
- **THEN** `^A{1,"x"}` is absent when read inside the transaction and after commit

#### Scenario: Kill then set

- **WHEN** a transaction kills `^A{1}` and then sets `^A{1,"x"} = 1`
- **THEN** `^A{1,"x"}` is `1` inside the transaction and after commit, and every other key under `^A{1}` is absent

#### Scenario: Kill then set of the same key

- **WHEN** `^A` holds `{1,"y"}`, and a transaction kills `^A{1}` and then sets `^A{1} = 5`
- **THEN** `^A{1}` is `5` and `^A{1,"y"}` is absent, inside the transaction and after commit

#### Scenario: Kill then set of the same key, then a set beneath it

- **WHEN** `^A` holds `{1,"y"}`, and a transaction kills `^A{1}`, sets `^A{1} = 5`, and then sets `^A{1,"x"} = 1`
- **THEN** `^A{1}` is `5`, `^A{1,"x"}` is `1` and `^A{1,"y"}` is absent, inside the transaction and after commit

#### Scenario: Nested kills

- **WHEN** a transaction kills `^A{1,2}`, sets `^A{1,2,3} = 1`, and then kills `^A{1}`
- **THEN** no key under `^A{1}` exists after commit

#### Scenario: `collect` inside the transaction

- **WHEN** a transaction sets `^A{1,"x"}`, kills `^A{1}`, and then calls `collect` over `^A`
- **THEN** the stream yields no key under `^A{1}`

#### Scenario: Kill of a key whose last subscript has no successor

- **WHEN** `^A` holds `{1,true,"a"}`, `{1,5}` and `{1,"s"}`, and a transaction sets `^A{1,true,"b"}` and `^A{1,7}`, and then kills `^A{1,true}`
- **THEN** `^A{1,5}`, `^A{1,7}` and `^A{1,"s"}` are visible and nothing under `^A{1,true}` is, in every read inside the transaction and after commit

#### Scenario: Kill of a key's only descendant

- **WHEN** `^A` holds only `{1,"y"}` and `{2}`, and a transaction kills `^A{1,"y"}`
- **THEN** inside the transaction `data ^A{1}` returns `NoData`, and `order` over `^A` returns `2` and then nothing

### Requirement: Transaction reads do not read killed entries

`Transaction::data`, `order`, `query` and `collect` SHALL read a bounded number of the snapshot entries a buffered kill hides, whatever the size of the killed subtree: the first entry each scan reaches under the kill, and, in reverse, the killed key itself when the snapshot holds an entry for it, since the scan reopens just below that key. A snapshot entry that no buffered kill hides SHALL cost no allocation and no more than one lookup among the buffered kills of its name. A read SHALL NOT visit a buffered write outside its own key range, other than the writes under a key it was asked to start after, as `order` is.

#### Scenario: A large killed subtree

- **WHEN** `^A{1}` has `10^5` descendants and a transaction kills `^A{1}` and then reads `^A` with `data`, `order`, `query` and `collect` in both directions
- **THEN** each read reads at most two entries under `^A{1}`

### Requirement: Write-write conflicts abort the later committer

Under `ConflictStrategy::Abort`, a commit SHALL fail with `WriteConflict` when a transaction that committed with a timestamp above its start timestamp wrote a key it writes. Commits with disjoint write sets SHALL both succeed, whether or not they write the same global.

#### Scenario: Same key

- **WHEN** transactions `A` and `B` start, both set `^X{1}`, and `A` commits first
- **THEN** `B`'s commit fails with `WriteConflict` naming `^X{1}`

#### Scenario: Disjoint keys in one global

- **WHEN** `A` sets `^P{1,"NAME"}` and `B` concurrently sets `^P{999,"DOB"}`
- **THEN** both commit, and both values are present afterwards

#### Scenario: A write already in the snapshot does not conflict

- **WHEN** `A` commits `^X{1}`, then `B` starts, sets `^X{1}` and commits
- **THEN** `B`'s commit succeeds

#### Scenario: Writes to a node and its descendants do not conflict

- **WHEN** `A` sets `^X{1,"a"}` and `B` concurrently sets `^X{1,"b"}` and `^X{1}`
- **THEN** both commit

### Requirement: Kills conflict with concurrent writes beneath and above them

Under `ConflictStrategy::Abort`, a kill of key `k` SHALL conflict with a concurrent commit that writes or kills `k` or any descendant of `k`, and with a concurrent commit that kills any ancestor of `k`. Detection SHALL use point lookups on marks derived from each written key and its prefixes, not range scans.

#### Scenario: Kill committed first

- **WHEN** `A` kills `^O{42}`, `B` concurrently sets `^O{42,"ITEM",7}`, and `A` commits first
- **THEN** `B`'s commit fails with `WriteConflict`

#### Scenario: Write committed first

- **WHEN** `B` sets `^O{42,"ITEM",7}` and commits, and `A`, which started before `B` committed, then commits a kill of `^O{42}`
- **THEN** `A`'s commit fails with `WriteConflict`

#### Scenario: Overlapping kills

- **WHEN** `A` kills `^O{42}` and `B` concurrently kills `^O{42,"ITEM"}`
- **THEN** whichever commits second fails with `WriteConflict`

#### Scenario: Disjoint subtrees

- **WHEN** `A` kills `^O{42}` and `B` concurrently sets `^O{43,"ITEM",1}`
- **THEN** both commit

#### Scenario: Killing a whole global

- **WHEN** `A` kills `^O{}` and `B` concurrently sets any key of `^O`
- **THEN** whichever commits second fails with `WriteConflict`

### Requirement: Overwrite skips validation and still records

Under `ConflictStrategy::Overwrite`, a commit SHALL skip conflict checks and SHALL still record its marks, so that concurrent `Abort` transactions conflict with it.

#### Scenario: Overwrite commits through a conflict

- **WHEN** `A` commits `^X{1}`, and `B` with `Overwrite`, which started before `A` committed, sets `^X{1}` and commits
- **THEN** `B`'s commit succeeds and `^X{1}` holds `B`'s value

#### Scenario: Abort transactions still conflict with Overwrite

- **WHEN** `A` with `Overwrite` commits `^X{1}`, and `B` with `Abort`, which started before `A` committed, sets `^X{1}` and commits
- **THEN** `B`'s commit fails with `WriteConflict`

### Requirement: Conflict tracking is bounded

Conflict records SHALL be discarded once their commit timestamp is at or below the timestamp of the oldest pinned version. Without long-lived pins, the number of records SHALL NOT grow with the number of commits.

#### Scenario: Records are pruned

- **WHEN** `10^5` transactions commit one after another, with no other transaction or stream open
- **THEN** after the last commit, the retained records cover only the most recent commits, not all `10^5`

### Requirement: Commits are ordered by a single sequencer

A commit with writes SHALL compute and deduplicate its marks and build its WAL records before entering the sequencer. It SHALL then, in one critical section, validate its marks, receive the next commit timestamp, record its marks, and enqueue all of its WAL records, its writes followed by `TxnCommit`, as one batch. No mark SHALL be hashed and no WAL record built while the sequencer is held. The order of commits in the WAL SHALL equal timestamp order, and each commit's records SHALL be contiguous. A transaction without writes SHALL NOT enter the sequencer.

#### Scenario: Log order matches timestamp order

- **WHEN** many transactions commit concurrently
- **THEN** reading the WAL back yields each commit's records as one contiguous run, in increasing timestamp order

#### Scenario: Failed validation leaves no trace

- **WHEN** a commit fails validation
- **THEN** it receives no timestamp, records no marks and writes nothing to the WAL

#### Scenario: Read-only commit

- **WHEN** a transaction that buffered no writes commits
- **THEN** it does not enter the sequencer, and its pin is released

### Requirement: Applies run in parallel across names and in order within a name

After the sequencer, a commit SHALL apply its writes with one `BTree::apply` call per name it wrote. Applies to different names SHALL run concurrently. Applies to the same name SHALL run one at a time, in timestamp order, each on the root produced by the previous one. An apply SHALL NOT wait for the WAL fsync, including the fsync of earlier commits to the same name.

#### Scenario: Different globals do not wait on each other

- **WHEN** `A` writes only `^X`, `B` writes only `^Y`, and both have passed the sequencer
- **THEN** `B`'s apply does not wait for `A`'s

#### Scenario: Same global applies in order

- **WHEN** `A` with timestamp `5` and `B` with timestamp `6` write disjoint keys of `^P`
- **THEN** `B`'s apply starts from the root produced by `A`'s, and the published tree contains both writes

#### Scenario: Same global apply overlaps an earlier fsync

- **WHEN** `A` and then `B` commit to `^P` under `OnCommit`, and `A`'s WAL fsync has not completed when `A`'s apply finishes
- **THEN** `B`'s apply runs without waiting for that fsync

#### Scenario: Applying matches replay

- **WHEN** a database is reopened after concurrent commits and replays them from the WAL
- **THEN** every tree has the same contents as in the last published version before the reopen

### Requirement: Commits are published after durability, in timestamp order

Under `SyncMode::OnCommit` and `SyncMode::Immediate`, a commit SHALL be published only after its WAL records are fsynced; under `Periodic` and `Relaxed`, it SHALL be published after its apply. Each publication SHALL advance over the contiguous run of completed commits that follows the current version, as one new version. `Transaction::commit` SHALL return only after its commit is published. Concurrent commits SHALL share WAL fsyncs.

#### Scenario: Not visible before the fsync

- **WHEN** a commit under `OnCommit` has applied and its WAL fsync has not completed
- **THEN** no reader can see its writes

#### Scenario: Out-of-order completion

- **WHEN** commit `6` finishes its apply and fsync before commit `5` finishes its apply
- **THEN** neither is published until `5` is ready, and then both are published in one version

#### Scenario: Group fsync

- **WHEN** `100` transactions commit concurrently under `OnCommit`
- **THEN** fewer fsyncs than commits are performed, and each commit returns after an fsync covering its records

### Requirement: Commit is cancellation safe

Once a commit has passed the sequencer, dropping the future returned by `Transaction::commit` SHALL NOT stop the commit or delay other commits. The commit SHALL then either be published, as an empty commit if it was an implicit `increment` that failed, or poison the database.

#### Scenario: Timeout during commit

- **WHEN** a transaction's timeout fires after its commit passed the sequencer, and other transactions then commit to the same global
- **THEN** the timed-out commit is published, and the later commits apply after it and are published

### Requirement: Failures after sequencing poison the database

When a commit fails after receiving its timestamp through an engine failure, a WAL write or fsync error or an error returned by `BTree::apply`, the database SHALL enter a poisoned state. That commit and every later commit SHALL fail with `StorageError::Poisoned`. Published versions SHALL remain readable. Reopening the database SHALL recover from the WAL. An error caused by the caller's input SHALL NOT poison the database; after the sequencer, the only such error is a failed implicit `increment`.

#### Scenario: WAL fsync failure

- **WHEN** the WAL fsync covering a commit fails
- **THEN** that commit fails, later commits fail with `StorageError::Poisoned`, and reads outside transactions still return the last published state

### Requirement: Local writes outside transactions are implicit commits

`Database::set`, `delete`, `kill` and `increment` on a local SHALL be applied as commits that skip validation, record marks, write nothing to the WAL and do not wait for their own durability. They SHALL be published in timestamp order like every other commit, before the call returns.

`Database::increment` SHALL read the current value from the root delivered by its baton, after every earlier apply to the name, and SHALL apply the new value as a `Set`, so that concurrent increments of one key never lose updates. When computing the new value fails, the increment SHALL pass the delivered root on unchanged, SHALL complete as an empty commit, SHALL return the error to its caller, and SHALL NOT poison the database.

#### Scenario: Concurrent increments

- **WHEN** `100` tasks concurrently call `Database::increment` by `1` on the same local key
- **THEN** the final value is `100`

#### Scenario: Increment of a non-numeric value

- **WHEN** `Database::increment` is called on a local key whose value is a string
- **THEN** it fails with `WrongValueType`, the value is unchanged, the database is not poisoned, and later commits, including commits to the same local, succeed

#### Scenario: Increment overflow

- **WHEN** `Database::increment` by `1` is called on a local key whose value is `i64::MAX`
- **THEN** it fails with `IntegerOverflow`, the value is unchanged, and the database is not poisoned

#### Scenario: Concurrent increments around a failure

- **WHEN** tasks concurrently increment a local key by `1`, and one of them sets the key to a string between two of the increments
- **THEN** every increment sequenced after that `set` fails with `WrongValueType`, every increment sequenced before it succeeds, and no later commit is delayed or fails because of the failures

#### Scenario: Published behind an earlier durable commit

- **WHEN** a local `set` is sequenced after a global commit, in the same `Database`, whose `OnCommit` fsync has not completed
- **THEN** the local write is not visible until that global commit is published

#### Scenario: Visible on return

- **WHEN** `Database::set` on a local returns
- **THEN** a subsequent `Database::get` returns the new value

#### Scenario: Not logged

- **WHEN** locals are written outside a transaction on a disk-backed database
- **THEN** no WAL record is written for them
