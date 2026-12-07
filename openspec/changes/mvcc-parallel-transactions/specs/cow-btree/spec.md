## ADDED Requirements

### Requirement: Published nodes are immutable

No operation SHALL modify a node that a published version can reach. After an apply, the root it started from SHALL still resolve to the contents it had before.

#### Scenario: Old root unchanged

- **WHEN** an apply on root `R` sets `^A{1} = "new"` and returns root `R2`
- **THEN** reading `^A{1}` from `R` returns the old value, and reading it from `R2` returns `"new"`

### Requirement: Writes shadow nodes on descent

Write paths SHALL obtain mutable nodes only through an `ApplyCtx`. When a write descends into a node the apply does not own, that node SHALL be cloned to a fresh `NodeId`, its parent's child pointer SHALL be rewritten to the clone, and the original SHALL be retired. Mutating a node the apply does not own SHALL fail with an error. `NodeCache::modify` and `NodeCache::try_modify` SHALL be removed. Owned nodes SHALL be held by the `ApplyCtx`, not the node cache, while the apply runs, and SHALL enter the cache as dirty nodes when it finishes; the cache SHALL never hold a node that can still be mutated.

#### Scenario: Owned nodes stay out of the cache

- **WHEN** an apply is in progress
- **THEN** none of the nodes it owns is in the node cache, and when it finishes all of them are, as dirty nodes

#### Scenario: Mutating an unowned node fails

- **WHEN** a write path attempts to mutate a node that the current apply did not create
- **THEN** the operation returns an error and the node is unchanged

#### Scenario: Split under copy on write

- **WHEN** an insert splits a published leaf
- **THEN** both halves and the updated parent are owned by the apply, and the published leaf and parent are unchanged

### Requirement: One copy per node per commit

An apply SHALL copy each node it modifies at most once, however many operations touch that node. Nodes the apply does not modify SHALL keep their `NodeId`s.

#### Scenario: Many keys in one leaf

- **WHEN** a commit sets `1000` keys that all land in the same leaf
- **THEN** that leaf and each of its ancestors are copied exactly once

#### Scenario: Unmodified subtrees are shared

- **WHEN** a commit modifies a single leaf
- **THEN** every subtree that does not contain that leaf keeps its `NodeId` under the new root

### Requirement: One apply per name per commit

`BTree::apply(root, ops, ctx)` SHALL apply one commit's operations for one name, in key order, and SHALL return the new root, or `None` when the tree became empty. Operations SHALL be `Set` and `Kill`. Neither SHALL fail because of the key or value it carries, so every error `apply` returns is an engine failure. Within one apply, ancestors already ensured for an earlier key SHALL NOT be looked up again.

#### Scenario: Two globals

- **WHEN** a commit writes to `^A` and `^B`
- **THEN** exactly two applies run, one per global

#### Scenario: Tree becomes empty

- **WHEN** an apply kills every key of `^A`
- **THEN** it returns `None`, and the version that publishes it no longer contains `^A`

#### Scenario: Shared ancestors

- **WHEN** a commit sets `1000` keys under `^A{123}`
- **THEN** the ancestors `^A{}` and `^A{123}` are each ensured once

### Requirement: Removed nodes are retired, not freed

An apply SHALL record as garbage each published node it replaces (a shadowed original, a merged-away sibling, a collapsed root) and the root of each published subtree it unlinks. It SHALL NOT walk an unlinked published subtree. A node created and discarded within the same apply SHALL be freed immediately.

#### Scenario: Killing a large subtree

- **WHEN** a commit kills a key whose descendants span many nodes
- **THEN** the apply touches only the nodes on the boundary paths, and each unlinked subtree is retired by its root

#### Scenario: Discarded copy

- **WHEN** an apply copies a node and a later operation in the same apply merges the copy away
- **THEN** the copy is freed immediately and its published original is retired
