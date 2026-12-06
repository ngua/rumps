## ADDED Requirements

### Requirement: Old root registration
When a transaction commits and swaps a global's root from `old_root` to `new_root` in `Database::roots`, the system SHALL push a `GcCandidate { name, root: old_root, epoch: current }` onto the GC queue.

#### Scenario: Commit registers old root for GC
- **WHEN** a transaction commits and CAS-swaps `^A`'s root from `10` to `25`
- **THEN** a `GcCandidate { name: ^A, root: 10, epoch: current }` is pushed onto the GC queue

#### Scenario: No registration when root unchanged
- **WHEN** a read-only transaction commits (no root swaps)
- **THEN** nothing is added to the GC queue

### Requirement: Epoch tracking
The system SHALL maintain a monotonically increasing epoch counter. Each snapshot SHALL record the epoch at which it was created. The epoch SHALL advance at least once per transaction start.

#### Scenario: Snapshots record epoch
- **WHEN** a transaction starts at epoch `42`
- **THEN** `Snapshot.epoch` is `42`

#### Scenario: Epoch advances
- **WHEN** two transactions start sequentially
- **THEN** the second transaction's epoch is strictly greater than the first's

### Requirement: Safe node reclamation
A GC candidate `(old_root, epoch)` SHALL only be reclaimed when `epoch` is strictly less than the minimum epoch of all currently active snapshots. Reclamation SHALL deallocate all nodes reachable exclusively from `old_root` (not reachable from the current live root for that global).

#### Scenario: Reclaim when no active snapshot references old root
- **WHEN** old root `10` was registered at epoch `40`, and the oldest active snapshot has epoch `45`
- **THEN** nodes exclusively reachable from root `10` (but not from the current live root) are deallocated

#### Scenario: Defer reclamation while snapshot active
- **WHEN** old root `10` was registered at epoch `40`, and an active snapshot has epoch `38`
- **THEN** root `10` and its exclusive nodes are NOT deallocated

### Requirement: Shared node preservation
During GC, nodes that are reachable from both the old root and the current live root (shared via structural sharing) SHALL NOT be deallocated.

#### Scenario: Shared subtree preserved
- **WHEN** old root `10` and current root `25` share a subtree rooted at `NodeId` `5`
- **THEN** `NodeId` `5` and its descendants are not deallocated during GC of root `10`

### Requirement: Disk page reclamation
For disk-backed B-trees, GC SHALL deallocate the `PageId`s corresponding to reclaimed `NodeId`s via `NodeAllocator::deallocate`, making those pages available for reuse.

#### Scenario: Pages freed on GC
- **WHEN** GC reclaims nodes `[11, 12, 13]` from an old root
- **THEN** `NodeAllocator::deallocate` is called for each, and the corresponding pages are marked free in the page allocator

### Requirement: GC trigger
GC SHALL run at transaction commit time (after the root swap and flush). It SHALL also be triggerable manually for testing.

#### Scenario: GC runs at commit
- **WHEN** a transaction commits successfully
- **THEN** the GC pass executes, reclaiming any candidates whose epoch is older than all active snapshots

#### Scenario: GC is idempotent
- **WHEN** GC runs twice with no intervening commits or snapshot changes
- **THEN** the second run reclaims nothing and produces no errors
