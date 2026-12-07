## MODIFIED Requirements

### Requirement: Cursor handles concurrent modifications safely

The cursor SHALL hold `NodeId`s (not `Arc<Node>` references), loading nodes on demand via `BTree::load_node`. A cursor SHALL be created on a root taken from a pinned version, and its owner SHALL hold that pin for the cursor's lifetime. Published nodes are never modified, and nodes reachable from a pinned version are never freed, so every node the cursor loads belongs to the version it was created on. Concurrent commits, including commits to the same global, SHALL NOT change the entries the cursor yields.

#### Scenario: Node evicted from cache between advances
- **WHEN** a node referenced by the cursor's stack is evicted from the in-memory cache between two `advance` calls
- **THEN** the cursor loads the node from disk storage and continues iteration correctly

#### Scenario: Concurrent commit to the same global
- **WHEN** a commit that splits and merges nodes on the cursor's path is published between two `advance` calls
- **THEN** the cursor continues over the version it was created on, yielding no key twice and skipping none
