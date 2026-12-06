## ADDED Requirements (Phase B)

### Requirement: Snapshot root population
When a transaction starts via `TransactionBuilder::start`, the `Snapshot::roots` field SHALL be populated with a clone of the current `Database::roots` mapping (name to root `NodeId`). This snapshot SHALL be immutable for the lifetime of the transaction.

#### Scenario: Snapshot captures current roots
- **WHEN** `Database::roots` contains `{^A: 10, ^B: 20}` at the moment a transaction starts
- **THEN** the transaction's `Snapshot.roots` contains `{^A: 10, ^B: 20}`

#### Scenario: Snapshot is immutable after creation
- **WHEN** another transaction commits and changes `^A`'s root from `10` to `15`
- **THEN** the first transaction's snapshot still maps `^A` to root `10`

### Requirement: Per-transaction root tracking
Each `Transaction` SHALL maintain a private root map (`txn_roots`) that tracks COW root updates during the transaction. When the commit path applies a buffered write via `btree.set_at()` or `btree.kill_at()` against the private root, the returned new root `NodeId` SHALL update `txn_roots` (not `Database::roots`).

Because the Bε-tree's `buffer_write` usually only clones the root node (inserting a message into the buffer), most writes within a transaction produce a new root `NodeId` cheaply (O(1) node clone).

#### Scenario: Write updates private root
- **WHEN** the commit path calls `btree.set_at(private_root, key, val)` on `^A` and receives new root `NodeId` `25`
- **THEN** the transaction's `txn_roots` maps `^A` to `25`; `Database::roots` still maps `^A` to `10`

#### Scenario: Multiple writes accumulate roots
- **WHEN** the commit path writes to `^A` (producing root `25`) and then to `^A` again (producing root `30`)
- **THEN** the transaction's `txn_roots` maps `^A` to `30`

#### Scenario: Flush cascade during write updates root
- **WHEN** a write to `^A` triggers a buffer overflow and flush cascade, producing a chain of new `NodeId`s culminating in new root `35`
- **THEN** the transaction's `txn_roots` maps `^A` to `35`; all intermediate COW nodes are in the cache but only the final root `35` is tracked

### Requirement: Reads use snapshot roots
`Transaction::get` (and other read operations: `data`, `order`, `query`, `collect`) SHALL resolve the root `NodeId` from the transaction's private root map (which starts as the snapshot roots and is updated by writes). Reads SHALL NOT consult `Database::roots`.

Reads traverse the Bε-tree from the transaction's private root, resolving buffered messages at each level as specified by the buffered-writes spec.

#### Scenario: Read sees own writes
- **WHEN** a transaction sets `^A{ 1 } = "x"` (COW produces new root) and then reads `^A{ 1 }`
- **THEN** the read returns `"x"`, traversing the transaction's private COW root (the value may be in the root's buffer or flushed to a leaf, depending on buffer capacity)

#### Scenario: Read does not see concurrent commits
- **WHEN** transaction A starts, then transaction B commits a write to `^A{ 2 } = "y"`, and then transaction A reads `^A{ 2 }`
- **THEN** transaction A does not see `"y"` (it reads from its snapshot root, which predates B's commit; B's COW nodes are reachable only from B's new root, not from A's snapshot root)

### Requirement: Snapshot root used for initial reads
When a transaction reads from a global it has not yet written to, the read SHALL use the root `NodeId` captured in the snapshot at transaction start.

#### Scenario: Unmodified global uses snapshot root
- **WHEN** a transaction has not written to `^B` and reads `^B{ 1 }`
- **THEN** the read traverses from the root captured in the snapshot (`NodeId` `20`), not the current live root

### Requirement: Commit path uses direct B-tree calls
During commit, `Transaction::commit()` SHALL apply buffered writes by calling `btree.set_at()` / `btree.kill_at()` directly against the transaction's private root chain. It SHALL NOT go through `Database::set_with_txn()` / `kill_with_txn()`. This ensures intermediate COW roots remain private to the transaction until the atomic root swap.

Under the Bε-tree, each call to `set_at` inserts a message into the private root's buffer (COW-cloning the root). If the buffer overflows, the flush cascade produces additional COW nodes; all of these are private to the transaction until the root swap.

#### Scenario: Commit applies writes to private root
- **WHEN** a transaction with buffered writes to `^A` commits
- **THEN** the commit path calls `btree.set_at(txn_roots[^A], ...)` sequentially for each write, threading the returned root into the next call; `Database::roots` is not touched until the atomic swap step

#### Scenario: Private COW nodes invisible to other transactions
- **WHEN** transaction A applies writes during commit, creating COW nodes `[25, 26, 27]` with final root `27`
- **THEN** transactions B and C (which hold older snapshot roots) cannot reach nodes `25`, `26`, or `27` from their snapshot roots; those nodes are only reachable via root `27`, which is not in `Database::roots` until A's root swap completes
