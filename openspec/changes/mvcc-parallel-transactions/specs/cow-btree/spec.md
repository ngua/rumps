## ADDED Requirements

### Requirement: COW node creation on write
`BTree::set_at` and `BTree::kill_at` SHALL produce new `NodeId`s for every node on the modified path (root to leaf) instead of mutating existing nodes. The original nodes SHALL remain in the `NodeCache` unchanged, reachable by their original `NodeId`s.

#### Scenario: Single key insertion creates new path
- **WHEN** `set_at(root, key, value, ctx)` is called on a tree of height 3
- **THEN** the returned `NodeId` differs from `root`, and at most 3 new nodes are inserted into the cache (one per level on the modified path); the original `root` and its children are still present and unchanged in the cache

#### Scenario: Concurrent readers see old nodes
- **WHEN** transaction A holds a snapshot with `root_a` and transaction B commits a write that produces `root_b` from the same tree
- **THEN** transaction A can still read all nodes reachable from `root_a` without error; those nodes have not been mutated

#### Scenario: Unmodified subtrees are shared
- **WHEN** `set_at(root, key, value, ctx)` modifies a leaf in the leftmost subtree
- **THEN** sibling subtrees (right children of internal nodes not on the modified path) retain their original `NodeId`s and are not cloned

### Requirement: COW node allocation
Each new node created by a COW operation SHALL be assigned a fresh `NodeId` via the `NodeAllocator`. For disk-backed trees, this SHALL allocate a new page.

#### Scenario: Disk-backed COW allocates pages
- **WHEN** `set_at` creates 3 new nodes on a disk-backed `BTree`
- **THEN** 3 new `PageId`s are allocated via `FileStorageEngine::allocate()`

#### Scenario: In-memory COW increments counter
- **WHEN** `set_at` creates 3 new nodes on an in-memory `BTree`
- **THEN** `NodeAllocator::InMemory::next_id` advances by 3

### Requirement: NodeCache modify removal
`NodeCache::modify` and `NodeCache::try_modify` SHALL be removed. All B-tree mutation operations SHALL use the COW pattern (get, clone, mutate, insert-at-new-id) instead of in-place `Arc::make_mut`.

#### Scenario: No in-place mutation
- **WHEN** any B-tree write operation completes
- **THEN** no existing entry in the `DashMap` has been modified; only new entries have been inserted

### Requirement: B-tree split under COW
When a node split occurs during `set_at`, the split SHALL produce two new `NodeId`s (for the two halves) and a new parent node (or new root) with a fresh `NodeId`. The original pre-split node SHALL remain unchanged.

#### Scenario: Leaf split creates three new nodes
- **WHEN** inserting a key causes a leaf to split
- **THEN** two new leaf `NodeId`s and one new parent `NodeId` (or updated path node) are created; the original leaf is unmodified in the cache

### Requirement: B-tree merge/rebalance under COW
When a `kill_at` operation triggers an underflow rebalance or merge, the affected nodes (merged node, sibling, parent) SHALL be replaced with new `NodeId` copies. The originals SHALL remain unchanged.

#### Scenario: Merge after delete creates new nodes
- **WHEN** deleting a key causes two siblings to merge
- **THEN** a new merged node and a new parent node are created with fresh `NodeId`s; the original siblings and parent are unmodified
