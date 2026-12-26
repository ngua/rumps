## ADDED Requirements

### Requirement: Garbage is released when no pin can reach it

When a version is superseded, it SHALL receive the garbage retired by the commits newly published and a strong reference to its successor, so that a version is dropped only after every older version has been dropped. A version's garbage SHALL be released when the version is dropped, and not before.

#### Scenario: A pin holds garbage

- **WHEN** a reader pins version `V`, and a later commit retires a node reachable from `V`
- **THEN** that node is not freed until the reader drops its pin

#### Scenario: An older pin holds newer garbage

- **WHEN** reader `R1` pins `V1`, reader `R2` pins the later `V2`, a commit retires nodes of `V2`, and `R2` drops its pin
- **THEN** those nodes are not freed until `R1` also drops its pin

#### Scenario: No pins

- **WHEN** commits run while no reader holds an older version
- **THEN** each commit's garbage is released once its version is superseded

### Requirement: Release is constant time and reclamation runs in the background

Dropping a version SHALL hand its garbage to a background reclaimer without walking any tree, and a run of versions released together SHALL be dropped iteratively rather than recursively. The reclaimer SHALL remove each `Garbage::Node` from the node cache and free its pages, including any overflow extent, and SHALL walk each `Garbage::Subtree`, freeing every node in it and loading evicted nodes from disk where the walk needs them. A node's pages SHALL be released only after its cache entry is removed and any spill of it has finished. The same release SHALL update the oldest pinned timestamp.

#### Scenario: Long chain

- **WHEN** a reader that pinned a version `10^5` commits ago drops its pin
- **THEN** all `10^5` versions are released without recursion, and their garbage reaches the reclaimer

#### Scenario: Killed subtree reclaimed

- **WHEN** the garbage of a commit that killed `10^5` keys is released
- **THEN** the reclaimer frees every node of the unlinked subtrees, and the commit itself did not walk them

### Requirement: Page reuse respects the durable image

A freed page that the durable image does not reference SHALL be reusable immediately. A freed page that the durable image references SHALL become reusable only after a later checkpoint that does not reference it is durable. In-memory databases SHALL only remove freed nodes from the node cache.

#### Scenario: Page allocated after the last checkpoint

- **WHEN** a node allocated after the last checkpoint is retired and freed
- **THEN** its page is reusable before the next checkpoint

#### Scenario: Page in the durable image

- **WHEN** a node written by the last checkpoint is retired and freed
- **THEN** its page is not reused until the next checkpoint is durable

### Requirement: Reclamation diagnostics

`DatabaseStats` SHALL report the number of live versions, the timestamp of the oldest pinned version and its lag behind the current version, and the number of retired nodes and of retired subtrees not yet reclaimed, counting retired garbage still held by a pinned version as well as garbage queued for the reclaimer. A retired subtree SHALL count as one, since it is not walked before it is reclaimed.

#### Scenario: A held stream is visible

- **WHEN** a `collect` stream is held open while `1000` commits are published
- **THEN** `DatabaseStats` reports an oldest pin `1000` commits behind and a non-zero number of unreclaimed nodes
