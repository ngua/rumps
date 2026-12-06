## ADDED Requirements

Phase B.

### Requirement: COW node creation on write

All Bε-tree mutation operations (batched buffer insertion, flush cascade, leaf message application, split, merge, rebalance) SHALL produce new `NodeId`s for every modified node instead of mutating existing nodes in-place. The original nodes SHALL remain in the `NodeCache` unchanged, reachable by their original `NodeId`s.

#### Scenario: Batch application creates one new root

- **WHEN** `apply_batch(root, batch)` merges a batch into the root's buffer without triggering a cascade
- **THEN** the returned `NodeId` differs from `root`, one new node is inserted into the cache, and the original `root` node is unchanged

#### Scenario: Batch size does not multiply allocations

- **WHEN** a commit applies a batch of `1000` entries to one global with no cascade
- **THEN** exactly one node is allocated, not `1000`

#### Scenario: Flush cascade creates new nodes

- **WHEN** a flush cascade modifies a parent (buffer drained) and a child (messages received)
- **THEN** both get new `NodeId`s; the originals are unchanged

#### Scenario: Concurrent readers see old nodes

- **WHEN** transaction `A` holds a snapshot with `root_a` and transaction `B` commits a write producing `root_b` from the same tree
- **THEN** `A` can still read all nodes reachable from `root_a`; those nodes have not been mutated

#### Scenario: Unmodified subtrees are shared

- **WHEN** a batch application only modifies the root's buffer
- **THEN** all children of the root retain their original `NodeId`s and are not cloned

#### Scenario: Flush cascade shares unmodified siblings

- **WHEN** a flush cascade sends messages to child `2` of a node with `5` children
- **THEN** children `0`, `1`, `3`, `4` retain their original `NodeId`s; only child `2` and the parent are cloned

### Requirement: COW node allocation

Each new node created by a COW operation SHALL be assigned a fresh `NodeId` via the `NodeAllocator`. For disk-backed trees this SHALL allocate a contiguous extent of `NODE_PAGES` pages. For in-memory trees it SHALL increment the in-memory id counter.

#### Scenario: Disk-backed COW allocates extents

- **WHEN** a batch application plus one cascade step creates `2` new nodes on a disk-backed tree
- **THEN** `2` contiguous extents are allocated

#### Scenario: In-memory COW increments counter

- **WHEN** a batch application creates `1` new node on an in-memory tree
- **THEN** `NodeAllocator::InMemory::next_id` advances by `1`

### Requirement: Dirty set holds only reachable nodes

Each transaction SHALL track the `NodeId`s it allocated during COW operations. Before the set is used for any purpose, it SHALL be filtered to nodes reachable from the **final** root of each modified global. Nodes superseded within the same commit SHALL be deallocated, never retained or written.

#### Scenario: Superseded intermediates are discarded

- **WHEN** a commit's cascade produces an intermediate root that a later cascade step supersedes
- **THEN** the intermediate is deallocated and does not appear in the dirty set

#### Scenario: Dirty set tracks reachable allocations only

- **WHEN** a commit allocates `5` nodes of which `3` are reachable from the final root
- **THEN** the dirty set contains those `3`; the other `2` are deallocated

### Requirement: `NodeCache` modify removal

`NodeCache::modify` and `NodeCache::try_modify` SHALL be removed. All mutation operations SHALL use the COW pattern: `get` the existing node, clone it, mutate the clone, `insert` at a fresh `NodeId`. No existing entry in the `DashMap` SHALL be modified.

#### Scenario: No in-place mutation

- **WHEN** any write operation completes
- **THEN** no existing cache entry has been modified; only new entries have been inserted

### Requirement: `NodeCache` eviction and dirty pinning

`NodeCache` SHALL track clean and dirty nodes separately and SHALL enforce `max_memory_bytes`. Clean nodes (re-readable from disk) SHALL be evictable under a CLOCK or segmented-LRU policy. Dirty nodes SHALL be pinned until the checkpointer has written them.

#### Scenario: Cache respects the memory limit

- **WHEN** a working set larger than `max_memory_bytes` is traversed
- **THEN** the cache evicts clean nodes and stays within the limit; it does not grow to hold the whole database

#### Scenario: Dirty nodes are never evicted early

- **WHEN** eviction runs while unwritten COW nodes are resident
- **THEN** those nodes are not evicted; only clean nodes are

#### Scenario: Evicted node is re-readable

- **WHEN** a clean node is evicted and then accessed
- **THEN** it is re-read from its extent and returns the same contents

### Requirement: Split under COW

A node split SHALL produce new `NodeId`s for both halves and a new parent node with a fresh `NodeId`. The original pre-split node SHALL remain unchanged.

#### Scenario: Leaf split after message application creates new nodes

- **WHEN** applying flushed messages to a leaf causes it to split
- **THEN** two new leaf `NodeId`s and one updated parent `NodeId` are created; the original leaf is unmodified

#### Scenario: Buffer and tombstones partitioned during split

- **WHEN** an internal node with a non-empty buffer and tombstone list splits
- **THEN** each new half receives its portion of the buffer and its clipped tombstone ranges; the original node is unchanged

### Requirement: Merge and rebalance under COW

When a flush cascade or message application triggers an underflow rebalance or merge, the affected nodes (merged node, sibling, parent) SHALL be replaced with new `NodeId` copies. The originals SHALL remain unchanged.

#### Scenario: Merge after delete creates new nodes

- **WHEN** applying a `Delete` message causes underflow and a merge with a sibling
- **THEN** a new merged node and a new parent node are created; the original siblings and parent are unmodified

#### Scenario: Merged buffers under COW

- **WHEN** two internal siblings with non-empty buffers merge
- **THEN** the new merged node's buffer is the sorted merge of both; the originals are unchanged

### Requirement: Subtree freeing under COW

When a flush drops a child pointer because a tombstone fully covers that child's range, the freed subtree's nodes SHALL be released only through the GC path, never deallocated inline, because a concurrent snapshot may still reach them.

#### Scenario: Covered subtree is queued, not freed inline

- **WHEN** a tombstone fully covers child `2` and that pointer is dropped during a cascade
- **THEN** child `2`'s subtree is registered for GC; its extents are not deallocated during the cascade
