## ADDED Requirements (Phase A)

### Requirement: Bε-tree replaces standard B-tree write path
The storage engine SHALL replace the current direct top-down B-tree insertion and deletion code paths with a Bε-tree buffered write path. The existing methods `set_at_node`, `insert_non_full`, `insert_non_full_with_data`, `kill_internal`, `remove_prefix_range`, `ensure_ancestors`, and `update_ancestors_after_kill` SHALL be removed and replaced by buffer insertion + flush cascade.

The B-tree's ordering and balance invariants are preserved. The external API (`BTree::set_at`, `kill_at`, `get_at`, `collect_at`) is unchanged in signature.

#### Scenario: Bε-tree is the sole write path
- **WHEN** any write operation (`set_at`, `kill_at`) is performed after Phase A
- **THEN** the write is handled via the Bε-tree's buffered write path; the previous direct top-down insertion code path no longer exists

#### Scenario: External API unchanged
- **WHEN** `set_at(root, key, value, ctx)` is called
- **THEN** the method signature, return type (`Result<NodeId>`), and semantic contract (returns new root) are unchanged from the current implementation

### Requirement: Message types
The buffer SHALL support three message types, represented as a `Message` enum:
- `Set(NodeData)`: set or update a key's value and data
- `Delete`: delete a single key's value
- `DeleteSubtree`: delete a key and all its descendants (corresponds to MUMPS `KILL`)

#### Scenario: Message enum variants
- **WHEN** a `Set` message is created
- **THEN** it carries a `NodeData` value (which includes both the optional `Value` and the `has_descendants` flag)

#### Scenario: Delete vs DeleteSubtree semantics
- **WHEN** `Delete` is applied to a key with descendants
- **THEN** only the key's value is removed; descendants remain intact
- **WHEN** `DeleteSubtree` is applied to a key with descendants
- **THEN** both the key's value and all descendant keys are removed

### Requirement: Buffer entry structure
Each buffer entry SHALL be a `BufferEntry` struct containing:
- `key: Key`: the target key for this message
- `msg: Message`: the operation to perform
- `seq: u64`: a monotonically increasing sequence number within the transaction; used to resolve ordering when multiple messages target the same key (the entry with the highest `seq` wins)

#### Scenario: Sequence number resolution
- **WHEN** two `BufferEntry` values have the same `key` and one has `seq = 5` (a `Set`) and the other has `seq = 8` (a `Delete`)
- **THEN** the `Delete` with `seq = 8` takes precedence; the key is considered deleted

#### Scenario: Sequence number ordering
- **WHEN** a transaction writes `^A{ 1 } = "x"` (seq 1) then `^A{ 1 } = "y"` (seq 2)
- **THEN** the buffer contains two entries for key `[1]`; `seq = 2` wins, so a read returns `"y"`

### Requirement: Internal-node message buffers
Each internal `Node` in the B-tree SHALL maintain a sorted buffer of `BufferEntry` values. The buffer SHALL be sorted by `(key, seq)`. Leaf nodes SHALL NOT carry buffers; their `buffer` field SHALL always be empty. Messages are applied directly to leaf `keys`/`values` arrays during flush cascade, never buffered at the leaf level.

#### Scenario: Write inserts message at root
- **WHEN** `set_at(root, key, value, ctx)` is called
- **THEN** a `BufferEntry { key, msg: Message::Set(data), seq }` is inserted into the root node's buffer in sorted position; no leaf is modified

#### Scenario: Leaf buffer invariant
- **WHEN** any operation completes
- **THEN** every leaf node in the tree has an empty `buffer` field

#### Scenario: Buffer sorted invariant
- **WHEN** a `BufferEntry` is inserted into a node's buffer
- **THEN** the buffer remains sorted by `(key, seq)` after insertion

### Requirement: Buffer capacity and overflow
Each internal node's buffer has a capacity derived from `min_degree` and the ε parameter (default ε = 0.5). The capacity is stored on the `BTree` struct, not per-node. When an insertion causes the buffer to exceed capacity, a flush cascade SHALL be triggered.

#### Scenario: Buffer overflow triggers flush
- **WHEN** inserting a message into a node's buffer causes the buffer length to exceed `buf_capacity`
- **THEN** a flush cascade is triggered: the child with the most pending messages receives its partition of the buffer

#### Scenario: Buffer below capacity
- **WHEN** inserting a message into a node's buffer does NOT cause overflow
- **THEN** no flush cascade occurs; only the root node is modified

### Requirement: Flush cascade
When a node's buffer overflows, the system SHALL:
1. Partition the buffer entries by child: for each entry, determine which child it belongs to by binary-searching the node's pivot keys
2. Select the child with the largest partition (most pending messages; ties broken by leftmost child)
3. Move that child's partition from the parent's buffer to the child:
   - If the child is a leaf: apply messages directly to the leaf's `keys`/`values` arrays
   - If the child is internal: merge the messages into the child's buffer via sorted merge
4. If the child's buffer now overflows, recurse
5. If applying messages to a leaf or child causes a split, propagate the split upward

#### Scenario: Flush to internal child
- **WHEN** a flush cascade sends messages to an internal child
- **THEN** the messages are merged into the child's buffer (sorted merge), not applied to keys/values

#### Scenario: Flush to leaf child
- **WHEN** a flush cascade sends messages to a leaf child
- **THEN** the messages are applied directly: `Set` inserts/updates keys; `Delete` removes keys; `DeleteSubtree` removes the key and all prefixed keys

#### Scenario: Cascading flush
- **WHEN** messages flushed to an internal child cause that child's buffer to also overflow
- **THEN** a flush cascade is triggered recursively on that child

#### Scenario: Leaf split after message application
- **WHEN** applying messages to a leaf causes it to exceed its key capacity
- **THEN** the leaf splits and the split propagates upward to the parent's pivot/children arrays

### Requirement: Message resolution within a batch
When multiple messages for the same key arrive in one flush batch, they SHALL be resolved by `seq` (highest `seq` wins):
- A `Delete` or `DeleteSubtree` with higher `seq` annihilates a preceding `Set`
- A `Set` with higher `seq` overrides a preceding `Delete`
- A `DeleteSubtree` annihilates ALL buffered `Set` and `Delete` messages whose keys are prefixed by the `DeleteSubtree`'s key, regardless of `seq` (the subtree kill is absolute for its descendants)

#### Scenario: Set then Delete same key
- **WHEN** a batch contains `Set(key=[1], val="x", seq=1)` and `Delete(key=[1], seq=2)`
- **THEN** after resolution, the key `[1]` is deleted (seq 2 > seq 1)

#### Scenario: Delete then Set same key
- **WHEN** a batch contains `Delete(key=[1], seq=1)` and `Set(key=[1], val="x", seq=2)`
- **THEN** after resolution, the key `[1]` has value `"x"` (seq 2 > seq 1)

#### Scenario: DeleteSubtree annihilates descendant Sets
- **WHEN** a batch contains `Set(key=[1,"a"], val="x", seq=5)` and `DeleteSubtree(key=[1], seq=3)`
- **THEN** the `Set` for `[1,"a"]` is annihilated because `[1,"a"]` is prefixed by `[1]` and `DeleteSubtree` is absolute for descendants regardless of `seq`

#### Scenario: Set at the DeleteSubtree key itself respects seq
- **WHEN** a batch contains `DeleteSubtree(key=[1], seq=3)` and `Set(key=[1], val="y", seq=5)`
- **THEN** the key `[1]` itself has value `"y"` (the `Set` has higher `seq` for the key itself); descendants of `[1]` are still deleted by the `DeleteSubtree`

### Requirement: Read-path buffer resolution
`get_at(root, key)` SHALL check the buffer at each internal node on the path from root to leaf. At each node, the system binary-searches the buffer for entries matching the target key. If a matching entry is found (the entry with the highest `seq` among matches), it is resolved immediately:
- `Set(data)`: the read returns `data.value`; no further descent is needed
- `Delete`: the read returns `None`; no further descent is needed
- `DeleteSubtree`: the read returns `None`; no further descent is needed

If no matching entry is found, the read descends to the appropriate child.

Additionally, before descending, the read SHALL check whether any `DeleteSubtree` message in the buffer covers the target key (i.e., the target key is prefixed by or equal to the `DeleteSubtree`'s key). If such a covering `DeleteSubtree` exists and no later `Set` for the exact target key overrides it, the read returns `None` without descending.

#### Scenario: Buffered Set overrides leaf value
- **WHEN** the leaf stores `key=[1] -> "old"` and an ancestor's buffer contains `Set(key=[1], "new", seq=1)`
- **THEN** `get_at(root, [1])` returns `"new"` without reaching the leaf

#### Scenario: Buffered Delete masks leaf value
- **WHEN** the leaf stores `key=[1] -> "val"` and an ancestor's buffer contains `Delete(key=[1], seq=1)`
- **THEN** `get_at(root, [1])` returns `None`

#### Scenario: Buffered DeleteSubtree masks descendant
- **WHEN** the leaf stores `key=[1,"a"] -> "val"` and an ancestor's buffer contains `DeleteSubtree(key=[1], seq=1)`
- **THEN** `get_at(root, [1,"a"])` returns `None` because `[1,"a"]` is prefixed by `[1]`

#### Scenario: Set after DeleteSubtree for same key
- **WHEN** a node's buffer contains `DeleteSubtree(key=[1], seq=1)` and `Set(key=[1], val="new", seq=2)`
- **THEN** `get_at(root, [1])` returns `"new"` (the `Set` has higher `seq` for the key itself)
- **BUT** `get_at(root, [1,"a"])` returns `None` (the `DeleteSubtree` still applies to descendants)

### Requirement: `$DATA` buffer resolution
`data_internal` SHALL check the buffer at each internal node with the same logic as read-path resolution, plus additional logic to determine `has_descendants`:
- If a `Set(data)` message is found for the target key, the data result includes `data.has_descendants`; additionally, the buffer SHALL be prefix-scanned for any `Set` messages whose keys are prefixed by the target key (indicating descendants exist in the buffer)
- If a `Delete` message is found for the target key, `$DATA` returns `0` for the value component, but must still check for descendants (buffered `Set` messages at descendant keys, or entries in the child subtree)
- If a `DeleteSubtree` message covers the target key and no later `Set` overrides it, `$DATA` returns `0`

#### Scenario: $DATA with buffered descendants
- **WHEN** the buffer contains `Set(key=[1,"a"], val="x", seq=1)` and nothing at key `[1]`
- **THEN** `$DATA(^VAR, [1])` reports `has_descendants = true` even though no leaf entry for `[1]` exists yet

#### Scenario: $DATA after DeleteSubtree
- **WHEN** the buffer contains `DeleteSubtree(key=[1], seq=1)` and the leaf has `key=[1] -> "val"` with descendants
- **THEN** `$DATA(^VAR, [1])` returns `0`

### Requirement: Range scan buffer merging
`collect_at` and cursor-based iteration SHALL merge buffered messages at every internal node on the scan path with the child's iteration results.

At each level, the cursor collects the buffer entries within the scan's key range. During iteration, these are merged with entries from the child subtree in sorted order:
- Buffer entries win on key collisions (the buffer entry has the most recent state)
- `Delete` messages suppress the corresponding key from the child subtree
- `DeleteSubtree` messages suppress the key and all child-subtree entries whose keys are prefixed by the delete key

#### Scenario: Buffered entries appear in range scan
- **WHEN** a range scan covers keys `[1]` through `[5]`, and an internal node's buffer contains `Set(key=[3], val="buffered", seq=1)`
- **THEN** the range scan includes `[3] -> "buffered"` in the correct sorted position, overriding any leaf value for `[3]`

#### Scenario: Buffered Delete suppresses entry in range scan
- **WHEN** a range scan covers keys `[1]` through `[5]`, and the leaf has `[3] -> "val"`, and an ancestor's buffer contains `Delete(key=[3], seq=1)`
- **THEN** the range scan does not include `[3]`

#### Scenario: Buffered DeleteSubtree suppresses range
- **WHEN** a range scan covers keys `[1]` through `[5]`, and the leaf has entries at `[2]`, `[2,"a"]`, `[2,"b"]`, `[3]`, and an ancestor's buffer contains `DeleteSubtree(key=[2], seq=1)`
- **THEN** the range scan does not include `[2]`, `[2,"a"]`, or `[2,"b"]`; it does include `[3]`

### Requirement: Split/merge buffer partitioning
When an internal node splits, its buffer SHALL be partitioned between the two halves based on the split pivot key: entries with keys < pivot go to the left half; entries with keys >= pivot go to the right half.

When two sibling nodes merge, their buffers SHALL be combined via sorted merge.

#### Scenario: Buffer partitioned on split
- **WHEN** a node with buffer entries for keys `[1], [3], [5], [7]` splits at median `[4]`
- **THEN** the left half's buffer contains entries for `[1], [3]`; the right half's buffer contains entries for `[5], [7]`

#### Scenario: Buffers combined on merge
- **WHEN** two sibling nodes merge, with left buffer `[Set([1], seq=1)]` and right buffer `[Set([5], seq=2)]`
- **THEN** the merged node's buffer is `[Set([1], seq=1), Set([5], seq=2)]` (sorted)

### Requirement: Ancestor maintenance via buffered messages
The `ensure_ancestors` and `update_ancestors_after_kill` methods SHALL be removed. Ancestor (`has_descendants` flag) maintenance SHALL be handled during message application at flush time:
- When a `Set` message is applied to a leaf and the key has parent prefixes that do not yet have entries, `Set(NodeData::with_descendants())` messages for those prefixes SHALL be injected into the appropriate parent node's buffer (or applied directly if the parent is the node currently being flushed)
- When a `Delete` or `DeleteSubtree` removes the last descendant of a key, the ancestor's `has_descendants` flag SHALL be cleared during the same flush pass

#### Scenario: Ancestor created on flush
- **WHEN** a `Set(key=[1,"a","b"], val="x")` message is applied to a leaf and no entries exist for `[1]` or `[1,"a"]`
- **THEN** `Set(key=[1], data=NodeData::with_descendants())` and `Set(key=[1,"a"], data=NodeData::with_descendants())` messages are injected to maintain ancestor entries

#### Scenario: Ancestor cleared on last descendant deletion
- **WHEN** a `DeleteSubtree(key=[1])` removes all entries prefixed by `[1]`, and `[1]` was the only descendant of an ancestor key
- **THEN** the ancestor's `has_descendants` flag is cleared

### Requirement: Serialization format
Node serialization SHALL include the `buffer` field. The serialized format appends the buffer after the existing fields (`keys`, `children`, `values`, `is_leaf`). An empty buffer serializes as a length of `0` followed by no entries. Each `BufferEntry` is serialized as `(Key, Message, u64)`.

#### Scenario: Empty buffer serialization
- **WHEN** a leaf node (empty buffer) is serialized and deserialized
- **THEN** the deserialized node's buffer is empty; no data is lost from other fields

#### Scenario: Non-empty buffer roundtrip
- **WHEN** an internal node with 3 buffer entries is serialized and deserialized
- **THEN** the deserialized node's buffer contains the same 3 entries in the same sorted order
