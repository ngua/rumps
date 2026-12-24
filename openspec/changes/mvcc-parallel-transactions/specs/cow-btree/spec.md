## ADDED Requirements

### Requirement: The tree stores only keys that have a value

The B-tree SHALL store an entry for a key if and only if the key has a value. An entry SHALL consist of a key and a `Value`. `NodeData`, its `has_descendants` flag and its encoding tag `NodeDataTag` SHALL be removed, `Node::values` SHALL hold `Arc<Value>`, and a node's page encoding SHALL store each value without a tag byte.

`Set(k, v)` SHALL insert the entry at `k` or replace its value, and SHALL NOT look up, create, modify or remove any other entry. `Kill(k)` SHALL remove the entry at `k` and every entry whose key starts with `k`, and SHALL NOT look up, modify or remove any other entry. It SHALL NOT bound that range by `k.prefix_upper_bound()`, which also covers siblings of `k` when the last subscript of `k` has no successor.

`data(k)` SHALL report a value when the entry at `k` exists, and descendants when the smallest stored key greater than `k` has `k` as a proper prefix; both SHALL be read from the same version. `get`, `data`, `order` and `query` SHALL return the same results as before this change for the same logical contents. `Database::collect`, `Database::collect_past` and `Transaction::collect` SHALL yield only keys that have a value, and their item type SHALL be `(Key, Value)` instead of `(Key, Option<Value>)`. A scan that reaches no key with a value SHALL yield an empty stream.

`BTree::ensure_ancestors`, `update_descendants_flag`, `update_flag_in_node`, `update_ancestors_after_kill`, `has_any_descendants`, `check_descendants_from_node`, `query_with_value`, `insert_non_full_with_data` and `set_internal` SHALL be removed, not converted to copy on write.

#### Scenario: A set creates no prefix entries

- **WHEN** `^A{1,2,3} = "x"` is set in an empty `^A`
- **THEN** the tree holds exactly one entry, `{1,2,3}`, and `get ^A{1}` and `get ^A{1,2}` return `None`

#### Scenario: Descendants are derived

- **WHEN** `^A` holds only `{1,2,3}`
- **THEN** `data ^A{1}` and `data ^A{1,2}` return `HasDescendants`, `data ^A{1,2,3}` returns `HasValue`, and `data ^A{2}` returns `NoData`

#### Scenario: Value and descendants

- **WHEN** `^A` holds `{1} = "a"` and `{1,2} = "b"`
- **THEN** `data ^A{1}` returns `Both`

#### Scenario: A successor that is not a descendant

- **WHEN** `^A` holds only `{1} = "a"` and `{2,5} = "b"`
- **THEN** `data ^A{1}` returns `HasValue`

#### Scenario: A kill touches nothing outside its range

- **WHEN** `^A` holds `{1,2,3}` and `{1,4}`, and `^A{1,2}` is killed
- **THEN** `{1,4}` is still stored, no entry other than `{1,2}` and the entries under it was looked up or written, and `data ^A{1}` returns `HasDescendants`

#### Scenario: A kill of a key whose last subscript has no successor

- **WHEN** `^A` holds `{1,true}`, `{1,true,"a"}`, `{1,5}`, `{1,"s"}` and `{1,{"k":1}}`, and `^A{1,true}` and then `^A{1,{"k":1}}` are killed
- **THEN** `^A` holds exactly `{1,5}` and `{1,"s"}`

#### Scenario: Killing the last descendant

- **WHEN** `^A` holds only `{1,4}`, and `^A{1,4}` is killed
- **THEN** `^A` is empty and `data ^A{1}` returns `NoData`

#### Scenario: `collect` yields only keys with a value

- **WHEN** `^A` holds only `{1,2,3} = "x"`
- **THEN** `collect` over `^A` yields exactly one item, `({1,2,3}, "x")`, both from `Database::collect` and from `Transaction::collect` in a transaction that set `{1,2,3}` itself without committing

#### Scenario: Nothing in range

- **WHEN** `collect` scans a range of `^A` that contains no stored key, or `^A` does not exist
- **THEN** the stream is empty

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

`BTree::apply(root, ops, ctx)` SHALL apply one commit's operations for one name, in key order, with a `Kill` before a `Set` at the same key, and SHALL return the new root, or `None` when the tree became empty. Operations SHALL be `Set`, `Kill` and `Delete`. None SHALL fail because of the key or value it carries, so every error `apply` returns is an engine failure. A `Set` SHALL write only the entry at its own key, a `Delete` SHALL remove only the entry at its own key, and a `Kill` SHALL remove only the entries under its own key, so `apply` SHALL keep no record of prefixes across operations.

#### Scenario: Two globals

- **WHEN** a commit writes to `^A` and `^B`
- **THEN** exactly two applies run, one per global

#### Scenario: Tree becomes empty

- **WHEN** an apply kills every key of `^A`
- **THEN** it returns `None`, and the version that publishes it no longer contains `^A`

#### Scenario: Keys under a shared prefix

- **WHEN** a commit sets `1000` keys under `^A{123}`, and `^A{123}` has no value
- **THEN** the apply writes exactly those `1000` entries, and no entry is created for `^A{123}`

### Requirement: Removed nodes are retired, not freed

An apply SHALL record as garbage each published node it replaces (a shadowed original, a merged-away sibling, a collapsed root) and the root of each published subtree it unlinks. It SHALL NOT walk an unlinked published subtree. A node created and discarded within the same apply SHALL NOT be retired; its page SHALL be freed when the apply finishes.

#### Scenario: Killing a large subtree

- **WHEN** a commit kills a key whose descendants span many nodes
- **THEN** the apply touches only the nodes on the boundary paths, and each unlinked subtree is retired by its root

#### Scenario: Discarded copy

- **WHEN** an apply copies a node and a later operation in the same apply merges the copy away
- **THEN** the copy is freed when the apply finishes rather than retired, no `create` of that apply is handed its page, and its published original is retired

### Requirement: A failed apply leaves no allocated pages behind

An apply that returns an error SHALL free every page it allocated and SHALL NOT free any node it retired. No published version can reach a node the apply created, since a node is shadowed only after its parent and the tree's root pointer changes only when the apply's result is published; the nodes it retired are still reachable from the published root, so the tree it started from is unchanged.

#### Scenario: An apply fails partway

- **WHEN** an apply fails after shadowing nodes, creating new ones and discarding copies of its own
- **THEN** every page it allocated is free, no node it retired is freed, and the root it started from still reads its old contents

#### Scenario: Allocation is unchanged by a failed apply

- **WHEN** an injected failure aborts an apply on a disk-backed database
- **THEN** `DatabaseStats.storage.allocated_pages` equals its value before the apply
