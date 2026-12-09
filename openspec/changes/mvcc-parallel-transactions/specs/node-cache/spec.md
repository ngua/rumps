## ADDED Requirements

### Requirement: Node memory is bounded on disk-backed databases

On a disk-backed database, the bytes charged to resident nodes SHALL NOT exceed `max_memory_bytes`, except by the nodes owned by in-flight applies, the nodes readers hold outside the cache, and one spill batch. `max_memory_bytes` SHALL default to `512 MiB` and SHALL NOT accept an unlimited setting. Each node SHALL be charged an estimate of its heap size when it enters the cache.

#### Scenario: Reading a global larger than the budget

- **WHEN** a `collect` reads every entry of a global whose nodes total `4` times `max_memory_bytes`
- **THEN** it yields every entry, and the resident total never exceeds the bound above

#### Scenario: Writing more than the budget between checkpoints

- **WHEN** commits create dirty nodes totalling `4` times `max_memory_bytes` before any checkpoint runs
- **THEN** every commit succeeds, every value reads back, and the resident total never exceeds the bound above

#### Scenario: A long pin does not hold memory

- **WHEN** a `collect` stream stays open while commits retire nodes totalling `4` times `max_memory_bytes`
- **THEN** the resident total never exceeds the bound above, and the stream completes with the entries of its pinned version

#### Scenario: No unlimited setting

- **WHEN** a disk-backed database is created or reconfigured without a memory limit, or with an unlimited one
- **THEN** it uses the default `512 MiB`

### Requirement: Clean nodes are evicted without I/O

The node cache SHALL hold only immutable nodes. A node SHALL be clean when an identical copy is on disk, and dirty otherwise. When the resident total exceeds the budget, the task that pushed it over SHALL evict clean nodes by CLOCK: a cache hit SHALL set the entry's referenced bit without taking a lock, and SHALL store the bit only when it is clear, and a sweep SHALL evict clean entries whose bit is clear and clear the bit of the others. Eviction SHALL perform no I/O. An evicted node SHALL be reloaded from its pages when it is next needed.

#### Scenario: Evicted node is reloaded

- **WHEN** a node is evicted and a later read reaches it
- **THEN** the node is loaded from disk with the same contents

#### Scenario: Recently used nodes survive a sweep

- **WHEN** a sweep passes a clean entry whose referenced bit is set
- **THEN** the entry stays resident and its bit is cleared

#### Scenario: Commits write no pages to evict

- **WHEN** a commit's apply pushes the resident total over the budget
- **THEN** the commit evicts clean nodes or queues dirty ones, and writes no page itself

### Requirement: Dirty nodes are spilled before eviction

A dirty node whose referenced bit is clear during a sweep SHALL be queued for a background spiller, which SHALL write it to its own pages and then mark it clean. A spilled node's pages SHALL NOT be referenced by the durable image, so spilling SHALL be allowed at any time. A node SHALL be written at most once, whether by a spill or a checkpoint; a checkpoint that reaches a node being spilled SHALL wait for the spill. Locals on a disk-backed database SHALL be spilled like any other node.

#### Scenario: Crash after spills

- **WHEN** nodes are spilled and the process is killed before the next checkpoint
- **THEN** reopening the database loses no committed transaction, and no spilled page is allocated after the reopen

#### Scenario: Checkpoint after a spill

- **WHEN** a node reachable from the checkpointed version was spilled before the checkpoint
- **THEN** the checkpoint includes its pages in the image without writing it again

#### Scenario: Locals larger than the budget

- **WHEN** locals totalling `4` times `max_memory_bytes` are written on a disk-backed database
- **THEN** every write succeeds, every value reads back, the resident total never exceeds the bound above, and no local page is part of any image

### Requirement: A spill never writes freed pages

The reclaimer SHALL remove a node's cache entry before releasing its pages, and removing an entry whose spill is in flight SHALL wait for that write to finish.

#### Scenario: Node freed during its spill

- **WHEN** the reclaimer frees a node while the spiller is writing it
- **THEN** the node's pages are released only after the write finishes, and no page allocated after the release is overwritten by the spill

### Requirement: Backpressure when spilling falls behind

When the resident total exceeds the budget and a sweep finds no clean node to evict, a task that would add a node to the cache, by loading one after a miss or by finishing an apply, SHALL wait until spilled nodes have been evicted. A task SHALL NOT wait when no resident node is evictable or spillable.

#### Scenario: Write burst faster than the disk

- **WHEN** commits create dirty nodes faster than the spiller can write them
- **THEN** applies wait, the resident total stays within the bound, and `DatabaseStats` counts the waits

#### Scenario: Apply larger than the budget

- **WHEN** a single commit creates more dirty nodes than `max_memory_bytes` allows
- **THEN** its apply completes, and its nodes are spilled afterwards

### Requirement: Every node can be written to disk

A node whose encoding is larger than one page's payload SHALL continue in an overflow extent of contiguous pages, allocated the first time the node is written and recorded in its first page's header with the encoded length. Overflow pages SHALL be allocated only where both the `live` and `image` bitmaps are clear. Freeing a node SHALL free its overflow extent. Decoding SHALL bound a node by the length in its header, not by the configured size limits.

#### Scenario: Node with large values

- **WHEN** a leaf holds five values of `500 KiB` each and is checkpointed, evicted and read again
- **THEN** it is written to its first page and an overflow extent, and reads back with the same contents

#### Scenario: Freed node with an overflow extent

- **WHEN** a node with an overflow extent is freed after a reopen, when its extent is not known in memory
- **THEN** the reclaimer reads the extent from the node's first page and frees all of its pages

#### Scenario: Lowering the value limit

- **WHEN** a database holding a `1 MiB` value is reopened with `max_value_bytes` set to `64 KiB`
- **THEN** the value still reads back, and new writes over `64 KiB` fail

### Requirement: Keys and values have size limits

`Database::set` and `Transaction::set` SHALL fail with `StorageError::KeyTooLarge` when the encoded key exceeds `1 KiB`, and with `StorageError::ValueTooLarge` when the encoded value exceeds `max_value_bytes`, a `DatabaseBuilder` option defaulting to `1 MiB`. The check SHALL happen before anything is buffered or sequenced, and SHALL NOT poison the database. The builder SHALL reject a configuration in which a node of `2 * min_degree - 1` maximal entries exceeds a quarter of `max_memory_bytes`.

#### Scenario: Value over the limit

- **WHEN** `Transaction::set` is called with a `2 MiB` value under the default limit
- **THEN** it fails with `ValueTooLarge`, nothing is buffered, and the transaction can continue

#### Scenario: Key over the limit

- **WHEN** `Database::set` is called on a local with a key whose encoding exceeds `1 KiB`
- **THEN** it fails with `KeyTooLarge` and the database is not poisoned

#### Scenario: Budget too small for the limits

- **WHEN** a database is built with `max_value_bytes` of `1 MiB`, `min_degree` `3` and `max_memory_bytes` of `8 MiB`
- **THEN** building fails with an invalid configuration error

### Requirement: In-memory databases enforce a limit by rejecting writes

An in-memory database SHALL NOT evict, and its `max_memory_bytes` SHALL be unlimited by default. When a limit is set, a commit that sets or increments SHALL fail with `StorageError::MemoryLimitExceeded` before the sequencer while the resident total exceeds the limit. Commits that only kill or delete SHALL always be accepted. `MemoryLimitExceeded` SHALL NOT poison the database.

#### Scenario: Write over the limit

- **WHEN** an in-memory database with a limit is over it and `Database::set` is called on a local
- **THEN** it fails with `MemoryLimitExceeded`, and the database is not poisoned

#### Scenario: Kill over the limit

- **WHEN** an in-memory database with a limit is over it and `Database::kill` is called
- **THEN** the kill succeeds, and once its garbage is reclaimed, writes are accepted again

#### Scenario: No limit by default

- **WHEN** an in-memory database is built without a limit
- **THEN** no write is rejected for memory

### Requirement: Node memory diagnostics

`DatabaseStats` SHALL report the resident node bytes, the budget, the dirty node bytes, and the number of evictions, spills and backpressure waits.

#### Scenario: Spills are visible

- **WHEN** commits write more than the budget between checkpoints
- **THEN** `DatabaseStats` reports a non-zero spill count and a resident total within the bound
