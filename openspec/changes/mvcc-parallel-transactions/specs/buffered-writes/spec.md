## ADDED Requirements (Phase B)

### Requirement: Bε-tree replaces standard B-tree
The storage engine SHALL replace the current standard B-tree with a Bε-tree (fractional-cascading / fractal tree). The Bε-tree retains B-tree ordering and balance invariants but adds per-node message buffers at internal nodes, converting eager root-to-leaf writes into lazy buffered operations that cascade downward in batches. The COW and MVCC semantics from Phase A are preserved; COW cloning applies to any node whose buffer or structure is modified.

#### Scenario: Bε-tree is the sole write path
- **WHEN** any write operation (`set_at`, `kill_at`) is performed after Phase B
- **THEN** the write is handled via the Bε-tree's buffered write path; the previous direct top-down insertion code path no longer exists

#### Scenario: COW semantics preserved
- **WHEN** a message is inserted into an internal node's buffer
- **THEN** the node is COW-cloned (new `NodeId` allocated, original unchanged); snapshot isolation is unaffected

### Requirement: Internal-node message buffers
Each internal `Node` in the B-tree SHALL maintain a sorted buffer of pending write operations. Leaf nodes SHALL NOT have buffers; messages are applied directly at the leaf level.

#### Scenario: Write inserts message at root
- **WHEN** `set_at(root, key, value)` is called
- **THEN** a `Set(key, value)` message is inserted into the root node's buffer (COW: the root is cloned, message inserted, new root returned); no leaf is modified

#### Scenario: Buffer overflow triggers flush
- **WHEN** a node's buffer exceeds its capacity (`B^(1-ε)` entries)
- **THEN** messages destined for the child with the most pending entries are flushed to that child's buffer via COW; if the child also overflows, the flush cascades recursively

### Requirement: Message types
The buffer SHALL support three message types:
- `Set(NodeData)`: set or update a key's value
- `Delete`: delete a single key
- `KillSubtree`: delete a key and all its descendants

#### Scenario: KillSubtree annihilates pending Sets
- **WHEN** a node's buffer contains `Set(key=[1,"a"], ...)` and a `KillSubtree(key=[1])` is subsequently inserted
- **THEN** the `KillSubtree` message takes precedence; during flush, all `Set` messages with keys that are prefixed by `[1]` are removed from the buffer

### Requirement: Read-path message draining
`get_at(root, key)` SHALL check the buffer at each internal node on the path from root to leaf. The most recent message for the target key SHALL take precedence over values stored in descendant nodes.

#### Scenario: Buffered Set overrides leaf value
- **WHEN** the leaf stores `key=[1] -> "old"` and an ancestor's buffer contains `Set(key=[1], "new")`
- **THEN** `get_at(root, [1])` returns `"new"`

#### Scenario: Buffered Delete masks leaf value
- **WHEN** the leaf stores `key=[1] -> "val"` and an ancestor's buffer contains `Delete(key=[1])`
- **THEN** `get_at(root, [1])` returns `None`

### Requirement: Range scan buffer merging
`collect_at` and cursor-based iteration SHALL merge buffered messages at every internal node on the scan path with the child's iteration results.

#### Scenario: Buffered entries appear in range scan
- **WHEN** a range scan covers keys `[1]` through `[5]`, and an internal node's buffer contains `Set(key=[3], "buffered")`
- **THEN** the range scan includes `[3] -> "buffered"` in the correct sorted position, overriding any leaf value for `[3]`

### Requirement: Split/merge buffer partitioning
When a node splits, buffered messages SHALL be partitioned between the two halves based on the median pivot key. When nodes merge, their buffers SHALL be combined and re-sorted.

#### Scenario: Buffer partitioned on split
- **WHEN** a node with buffer entries for keys `[1], [3], [5], [7]` splits at median `[4]`
- **THEN** the left half's buffer contains entries for `[1], [3]`; the right half's buffer contains entries for `[5], [7]`
