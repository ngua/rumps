## ADDED Requirements (Phase B)

### Requirement: COW node creation on write
All Bε-tree mutation operations (buffer insertion, flush cascade, leaf message application, split, merge, rebalance) SHALL produce new `NodeId`s for every modified node instead of mutating existing nodes in-place. The original nodes SHALL remain in the `NodeCache` unchanged, reachable by their original `NodeId`s.

#### Scenario: Buffer insertion creates new root
- **WHEN** `buffer_write(root, key, msg, seq)` inserts a message into the root's buffer
- **THEN** the returned `NodeId` differs from `root`; a new node is inserted into the cache with the updated buffer; the original `root` node is unchanged in the cache

#### Scenario: Flush cascade creates new nodes
- **WHEN** a flush cascade modifies a parent (buffer drained) and a child (messages received)
- **THEN** both the parent and child get new `NodeId`s; the original parent and child are unchanged in the cache

#### Scenario: Concurrent readers see old nodes
- **WHEN** transaction A holds a snapshot with `root_a` and transaction B commits a write that produces `root_b` from the same tree
- **THEN** transaction A can still read all nodes reachable from `root_a` without error; those nodes have not been mutated

#### Scenario: Unmodified subtrees are shared
- **WHEN** `buffer_write(root, key, msg, seq)` only modifies the root's buffer (no flush cascade)
- **THEN** all children of the root retain their original `NodeId`s and are not cloned; only the root itself is cloned

#### Scenario: Flush cascade shares unmodified siblings
- **WHEN** a flush cascade sends messages to child at index 2 of a node with 5 children
- **THEN** children at indices 0, 1, 3, 4 retain their original `NodeId`s; only child 2 (and the parent) are cloned

### Requirement: COW node allocation
Each new node created by a COW operation SHALL be assigned a fresh `NodeId` via the `NodeAllocator`. For disk-backed trees, this SHALL allocate a new page. For in-memory trees, this SHALL increment the in-memory ID counter.

#### Scenario: Disk-backed COW allocates pages
- **WHEN** a buffer insertion + flush cascade creates 2 new nodes (root clone + flushed child) on a disk-backed `BTree`
- **THEN** 2 new `PageId`s are allocated via `FileStorageEngine::allocate()`

#### Scenario: In-memory COW increments counter
- **WHEN** a buffer insertion creates 1 new node (root clone) on an in-memory `BTree`
- **THEN** `NodeAllocator::InMemory::next_id` advances by 1

### Requirement: NodeCache modify removal
`NodeCache::modify` and `NodeCache::try_modify` SHALL be removed. All Bε-tree mutation operations SHALL use the COW pattern: load the existing node via `get`, clone it, apply the mutation to the clone, insert the clone at a new `NodeId` via `insert`. No existing entry in the `DashMap` SHALL be modified.

#### Scenario: No in-place mutation
- **WHEN** any write operation completes
- **THEN** no existing entry in the `DashMap` has been modified; only new entries have been inserted

### Requirement: Split under COW
When a node split occurs (either during flush cascade when a leaf overflows, or when a parent gains too many pivots), the split SHALL produce new `NodeId`s for both halves and a new parent node with a fresh `NodeId`. The original pre-split node SHALL remain unchanged.

#### Scenario: Leaf split after message application creates new nodes
- **WHEN** applying flushed messages to a leaf causes it to exceed capacity and split
- **THEN** two new leaf `NodeId`s and one updated parent `NodeId` are created; the original leaf is unmodified in the cache

#### Scenario: Buffer partitioned during split
- **WHEN** an internal node with a non-empty buffer splits
- **THEN** each new half receives its portion of the original buffer (entries with keys < pivot go to the left half, >= pivot to the right half); the original node's buffer is unchanged

### Requirement: Merge/rebalance under COW
When a flush cascade or message application triggers an underflow rebalance or merge, the affected nodes (merged node, sibling, parent) SHALL be replaced with new `NodeId` copies. The originals SHALL remain unchanged.

#### Scenario: Merge after delete creates new nodes
- **WHEN** applying a `Delete` message to a leaf causes underflow and triggers a merge with a sibling
- **THEN** a new merged node and a new parent node are created with fresh `NodeId`s; the original siblings and parent are unmodified

#### Scenario: Merged buffers under COW
- **WHEN** two internal sibling nodes merge, each with non-empty buffers
- **THEN** the new merged node's buffer is the sorted merge of both siblings' buffers; the original siblings' buffers are unchanged
