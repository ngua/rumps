## ADDED Requirements

Phase B.

### Requirement: `GcCandidate` distinguishes the kinds of garbage

`GcCandidate` SHALL be an enum, because the three kinds of garbage have different reclamation rules:

- `Root { name, root, epoch }`: a root superseded by a later commit. Reclamation diff-walks it against the global's current root, stopping at shared `NodeId`s, and frees the exclusive nodes. It SHALL NOT free the blobs those nodes reference.
- `Subtree { root, epoch }`: a subtree dropped at a pivot because a tombstone fully covered it. Reclamation frees every node unconditionally, with no diff-walk, because the pointer was dropped and no live root reaches it. It SHALL also free every blob those nodes reference.
- `Blob { id, epoch }`: a blob whose single logical reference was overwritten or dropped (see the `buffered-writes` capability).

A single struct with a discriminating flag SHALL NOT be used. The `Root` / `Subtree` distinction is a correctness boundary, not an optimization: a superseded root's nodes hold `BlobId`s whose references moved into the current tree, so freeing them destroys live data, while a killed subtree's nodes hold the last reference to theirs, so not freeing them leaks every large value stored under a killed subtree. GC SHALL have no code path that frees blobs for a `Root` candidate.

#### Scenario: Superseded root does not free blobs

- **WHEN** GC reclaims a `Root` candidate whose exclusive nodes reference blobs
- **THEN** the nodes' extents are freed and no blob extent is deallocated

#### Scenario: Killed subtree frees its blobs

- **WHEN** GC reclaims a `Subtree` candidate whose nodes reference `3` blobs
- **THEN** the nodes' extents and all `3` blob extents are freed

#### Scenario: Killed subtree needs no diff-walk

- **WHEN** GC reclaims a `Subtree` candidate
- **THEN** it frees every reachable node without comparing against the current root

### Requirement: Old root registration

When a transaction commits and installs a new root for a global, it SHALL push a `GcCandidate::Root { name, root: old_root, epoch }` onto the GC queue and return. Registration SHALL be the only GC work performed on the commit path.

#### Scenario: Commit registers old root for GC

- **WHEN** a transaction commits and installs `^A`'s root as `25`, replacing `10`
- **THEN** `GcCandidate::Root { name: ^A, root: 10, epoch: current }` is pushed onto the queue

#### Scenario: No registration when root unchanged

- **WHEN** a read-only transaction commits
- **THEN** nothing is added to the queue

#### Scenario: Multiple globals in one commit

- **WHEN** a transaction installs roots for `^A` (`10` to `25`) and `^B` (`20` to `30`)
- **THEN** two candidates are pushed

#### Scenario: Freed subtrees are registered

- **WHEN** a cascade drops a child pointer because a tombstone fully covered that child's range
- **THEN** the dropped subtree's root is pushed as `GcCandidate::Subtree` rather than deallocated inline

### Requirement: Garbage collection runs on a background task

GC SHALL run on a background task that drains the queue. It SHALL NOT run inline in `Transaction::commit`. It SHALL also be triggerable manually for testing.

#### Scenario: Commit does not walk trees

- **WHEN** a transaction commits
- **THEN** no diff-walk and no reclamation occurs on the commit path; only a queue push

#### Scenario: Background task reclaims

- **WHEN** the background GC task runs after commits have queued candidates
- **THEN** it reclaims every candidate whose epoch is below the watermark

#### Scenario: GC is idempotent

- **WHEN** GC runs twice with no intervening commits or snapshot changes
- **THEN** the second run reclaims nothing and produces no errors

### Requirement: Incrementally maintained snapshot watermark

The system SHALL maintain the oldest-active-snapshot epoch as a watermark updated incrementally as transactions register and complete. GC SHALL read the watermark; it SHALL NOT recompute it by scanning the active transaction map.

#### Scenario: Watermark updated on register and complete

- **WHEN** the oldest active transaction completes
- **THEN** the watermark advances to the next-oldest active transaction's epoch without a scan

#### Scenario: Watermark with no active transactions

- **WHEN** no transactions are active
- **THEN** the watermark permits reclamation of every queued candidate

### Requirement: Epoch tracking

The system SHALL maintain a monotonically increasing epoch counter. Each snapshot SHALL record the epoch at which it was created. The epoch SHALL advance at least once per transaction start.

#### Scenario: Snapshots record epoch

- **WHEN** a transaction starts at epoch `42`
- **THEN** `Snapshot.epoch` is `42`

#### Scenario: Epoch advances

- **WHEN** two transactions start sequentially
- **THEN** the second transaction's epoch is strictly greater than the first's

### Requirement: Safe node reclamation

A candidate SHALL only be reclaimed when its `epoch` is strictly below the watermark. For a `Root` candidate, reclamation SHALL deallocate all nodes reachable exclusively from `old_root` and not from the current live root for that global.

An exclusive node includes any node whose `NodeId` appears in the old root's tree but not in the current live root's tree, including nodes with non-empty buffers and tombstone lists; discarding those messages is safe because they were superseded by the new root's tree.

#### Scenario: Reclaim when no active snapshot references old root

- **WHEN** old root `10` was registered at epoch `40` and the watermark is `45`
- **THEN** nodes exclusively reachable from root `10` are deallocated

#### Scenario: Defer reclamation while snapshot active

- **WHEN** old root `10` was registered at epoch `40` and the watermark is `38`
- **THEN** root `10` and its exclusive nodes are not deallocated

### Requirement: Shared node preservation

The diff-walk SHALL stop descending at any `NodeId` that is the same in both the old and current trees, treating the entire subtree as shared. Shared nodes SHALL NOT be deallocated.

#### Scenario: Shared subtree preserved

- **WHEN** old root `10` and current root `25` share a subtree rooted at `NodeId` `5`
- **THEN** `NodeId` `5` and its descendants are not deallocated

#### Scenario: Diff-walk stops at shared `NodeId`

- **WHEN** the walk encounters child `NodeId` `5` in the old tree and the corresponding position in the current tree also holds `5`
- **THEN** the walk does not descend into `5`

### Requirement: Extent and blob reclamation

For disk-backed trees, GC SHALL deallocate the contiguous extent corresponding to each reclaimed `NodeId` via `NodeAllocator::deallocate`.

Blob extents SHALL be freed only from a `Blob` candidate or from the nodes of a `Subtree` candidate. GC SHALL NOT determine blob liveness by searching the live tree; the ownership invariant in the `buffered-writes` capability makes every blob reach the queue exactly once, so a membership test is neither needed nor permitted as a substitute for it.

#### Scenario: Extents freed on GC

- **WHEN** GC reclaims nodes `[11, 12, 13]`
- **THEN** each node's `NODE_PAGES`-page extent is marked free in the allocator

#### Scenario: Blob freed once its epoch retires

- **WHEN** a `Blob` candidate was registered at epoch `40` and the watermark reaches `45`
- **THEN** that blob extent is deallocated

#### Scenario: Blob deferred while a snapshot can read it

- **WHEN** a `Blob` candidate was registered at epoch `40` and the watermark is `38`
- **THEN** the blob extent is not deallocated, because a snapshot can still resolve the superseded version that references it

#### Scenario: No blob is freed twice

- **WHEN** a key's large value is overwritten, enqueuing the old blob, and GC later reclaims the superseded leaf version that physically still holds that `BlobId`
- **THEN** the blob is deallocated once, by the `Blob` candidate; the `Root` reclamation does not enumerate it

#### Scenario: Large values under a killed subtree are not leaked

- **WHEN** a subtree holding `100` out-of-line values is killed and the watermark retires its epoch
- **THEN** all `100` blob extents are marked free in the allocator

### Requirement: Orphaned COW nodes from failed commits

If a transaction fails to commit, the COW nodes it allocated are orphaned and SHALL be reclaimed: each `NodeId` in its dirty set is removed from the `NodeCache` and its extent deallocated, since no snapshot or live root can reference them.

#### Scenario: Failed commit cleans up COW nodes

- **WHEN** a transaction allocates COW nodes `[100, 101, 102]` and the commit fails validation
- **THEN** those nodes are removed from the cache and their extents deallocated

#### Scenario: Successful commit retains its reachable nodes

- **WHEN** a transaction allocates COW nodes `[100, 101, 102]` and commits, with all three reachable from the new root
- **THEN** all three remain in the cache
