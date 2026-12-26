## ADDED Requirements

### Requirement: Committed state is published as immutable versions

The database SHALL expose committed state only through published versions. A version SHALL map each name to the root of its tree and SHALL carry the timestamp of the last commit it includes. A version SHALL include every commit whose timestamp is at or below its own and no commit above it. No reader SHALL observe part of a commit.

#### Scenario: A commit becomes visible all at once

- **WHEN** a transaction sets `^A{1}`, `^A{2}` and `^B{1}` and commits while another task repeatedly reads all three keys in a transaction of its own
- **THEN** each pass of reads observes either all three new values or none of them

#### Scenario: Versions are prefixes of the commit order

- **WHEN** the commits with timestamps `5` and `6` finish in the order `6`, `5`
- **THEN** no version includes `6` without also including `5`

### Requirement: Transactions read a pinned snapshot

`TransactionBuilder::start` SHALL pin the current version and SHALL set the transaction's start timestamp to that version's timestamp. `Transaction::get`, `data`, `order`, `query` and `collect` SHALL resolve against the pinned version merged with the transaction's write buffer. The transaction SHALL hold the pin until it commits, rolls back or is dropped.

#### Scenario: Later commits are invisible

- **WHEN** transaction `T` starts, another transaction then commits `^A{1} = "new"`, and `T` reads `^A{1}`
- **THEN** `T` sees the value `^A{1}` had before the other commit

#### Scenario: Repeatable reads

- **WHEN** `T` reads `^A{1}` twice and a commit changing `^A{1}` is published between the two reads
- **THEN** both reads return the same value

#### Scenario: Consistent across names

- **WHEN** a transaction commits writes to both `^A` and `^B`, and transaction `T` reads both keys
- **THEN** `T` sees both writes or neither

#### Scenario: Own writes are visible

- **WHEN** `T` sets `^A{1} = "x"` and then reads `^A{1}`
- **THEN** the read returns `"x"`

### Requirement: Reads outside transactions pin per call

`Database::get`, `data`, `order` and `query` SHALL pin the current version for the duration of the call and SHALL read only from it.

#### Scenario: A read does not straddle a commit

- **WHEN** `Database::data` runs on `^A{1}` while a commit that sets `^A{1}` and `^A{1,"x"}` is being published
- **THEN** the result reflects exactly one version, either before or after that commit

### Requirement: `collect` streams own their pin

A stream returned by `Database::collect`, `Transaction::collect` or `Database::entries` SHALL read only from the version pinned when the stream was created. The stream SHALL own that pin, an `Arc<Version>` held in the stream's state, and SHALL release it when the stream ends or is dropped, whichever comes first. A `Transaction::collect` stream SHALL hold its own reference to the transaction's version, so releasing it SHALL NOT release the transaction's pin. No node reachable from the pinned version SHALL be freed while the stream holds its pin.

`BTree::entries_at` SHALL carry the pin in its stream's state without reading it, so the tree layer SHALL NOT depend on `Version`; `Database::entries` SHALL be the only caller that chooses what the pin is.

Pinning SHALL NOT change the shape of the returned stream. `Database::collect` SHALL return `Result<impl Stream<Item = Result<(Key, Value)>> + Send + '_>`, `Database::entries` SHALL return `BoxStream<'_, Result<(Key, Value)>>`, and `Transaction::collect` SHALL keep its signature with the same item type. The returned streams SHALL be `Unpin`, so that callers can poll them with `StreamExt::next` and compose them with stream combinators without pinning them.

#### Scenario: Concurrent commits do not affect an open stream

- **WHEN** a forward `collect` over `^A` has yielded half of its entries, and other transactions then insert keys ahead of its position, kill keys ahead of its position, and split and merge nodes along its path
- **THEN** the stream yields exactly the entries of its pinned version that follow its position, with no key repeated or skipped

#### Scenario: A stream outlives many commits

- **WHEN** a stream is held open across `10^4` commits that rewrite every node it has not yet visited
- **THEN** it completes with the entries of its pinned version, and no node it needed was freed

#### Scenario: Dropping a stream releases its pin

- **WHEN** a stream is dropped before it is exhausted
- **THEN** its pin is released, and nodes retired after its version become reclaimable once no other pin can reach them

#### Scenario: An exhausted stream releases its pin

- **WHEN** a stream has yielded its last item and returned `None`, but is not dropped
- **THEN** its pin is released, and nodes retired after its version become reclaimable once no other pin can reach them

#### Scenario: A transaction's stream does not release the transaction's pin

- **WHEN** a `Transaction::collect` stream is exhausted or dropped while its transaction is still open
- **THEN** the transaction still reads from the version it pinned at start

#### Scenario: Streams compose without pinning

- **WHEN** a caller polls a `collect` stream with `StreamExt::next`, and chains `map`, `try_filter` and `try_collect` on another, without `pin_mut!` or `Box::pin`
- **THEN** both compile and yield the entries of the pinned version

### Requirement: Committed writes are visible to later reads

When `Transaction::commit` returns `Ok`, the commit SHALL be included in the current version, so that every pin taken afterwards sees it.

#### Scenario: Read after commit

- **WHEN** a transaction commits `^A{1} = "x"` and the caller then calls `Database::get` on `^A{1}`
- **THEN** it returns `"x"`

### Requirement: Pinning is constant time

Taking a pin SHALL be a single atomic load of the current version, with no lock and no work proportional to the number of names.

#### Scenario: Many globals

- **WHEN** a transaction starts on a database with `10^4` globals
- **THEN** the pin is taken without copying or iterating the root map
