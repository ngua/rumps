## MODIFIED Requirements

### Requirement: Cursor handles concurrent modifications safely

The cursor SHALL hold `NodeId`s (not `Arc<Node>` references), loading nodes on demand via `BTree::load_node`. A cursor SHALL be created on a root taken from a pinned version, and its owner SHALL hold that pin for the cursor's lifetime. Published nodes are never modified, and nodes reachable from a pinned version are never freed, so every node the cursor loads belongs to the version it was created on. Concurrent commits, including commits to the same global, SHALL NOT change the entries the cursor yields.

#### Scenario: Node evicted from cache between advances
- **WHEN** a node referenced by the cursor's stack is evicted from the in-memory cache between two `advance` calls
- **THEN** the cursor loads the node from disk storage and continues iteration correctly

#### Scenario: Concurrent commit to the same global
- **WHEN** a commit that splits and merges nodes on the cursor's path is published between two `advance` calls
- **THEN** the cursor continues over the version it was created on, yielding no key twice and skipping none

### Requirement: Cursor replaces get_next_internal in collect

`BTree::entries_at` SHALL use a `Cursor` instead of calling `get_next_internal` per entry. The cursor direction is determined by the `Dir` in the `Scan` parameter: `Dir::Forward` uses `seek` + `advance`, `Dir::Reverse` uses `seek_back` + `advance_back`. When its `past` argument is `Some(k)`, `entries_at` SHALL position the cursor with `Seek::Past(k)`, in one descent, instead of at the near bound of the `Scan`.

#### Scenario: collect produces identical results
- **WHEN** `collect` is called with a forward `Scan`
- **THEN** the yielded entries are identical in order and content to the previous `get_next_internal`-based implementation

#### Scenario: collect in reverse yields descending order
- **WHEN** `collect` is called with `Scan { dir: Dir::Reverse, .. }`
- **THEN** entries are yielded from largest to smallest key

#### Scenario: A scan past a subtree starts after it
- **WHEN** `Database::entries` is called with a forward `Scan` ending at `end` and `past` set to key `k`
- **THEN** the cursor is positioned with `Seek::Past(k)`, the stream yields no key that is `<= k` or starts with `k`, and it stops at `end`

#### Scenario: A scan past a subtree reads none of it
- **WHEN** `Database::entries` is called with `past` set to a key `k` that has `10^5` descendants
- **THEN** the cursor yields none of the descendants of `k`; it reaches the first key after them in one descent
