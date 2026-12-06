## ADDED Requirements

Phase A.

### Requirement: Bε-tree replaces standard B-tree write path

The storage engine SHALL replace the current direct top-down B-tree insertion and deletion code paths with a Bε-tree buffered write path. The existing methods `set_at_node`, `insert_non_full`, `insert_non_full_with_data`, `kill_internal`, `remove_prefix_range`, `ensure_ancestors`, and `update_ancestors_after_kill` SHALL be removed and replaced by batched buffer insertion plus flush cascade.

The B-tree's ordering and balance invariants are preserved. The external API (`BTree::set_at`, `kill_at`, `get_at`, `collect_at`) is unchanged in signature.

#### Scenario: Bε-tree is the sole write path

- **WHEN** any write operation is performed after Phase A
- **THEN** the write is handled via the Bε-tree's buffered write path; the previous direct top-down insertion code path no longer exists

#### Scenario: External API unchanged

- **WHEN** `set_at(root, key, value, ctx)` is called
- **THEN** the method signature, return type (`Result<NodeId>`), and semantic contract (returns new root) are unchanged

### Requirement: Order-preserving key encoding

Engine-internal keys SHALL be a named type, not a bare byte vector:

- `EncodedKey`: owned, `SmallVec<[u8; 48]>` backed, deriving `Ord` from byte order alone
- `EncodedKeyRef<'a>`: borrowed, for comparison and prefix tests

`Ord` on `EncodedKey`, `memcmp` on its bytes, and `Ord` on the `Key` it was produced from SHALL be the same relation. `Key` remains the public type; `Key::encode` and `Key::decode` convert at the engine boundary.

The encoding SHALL satisfy three properties:

1. **Order-preserving**: `enc(a).cmp(enc(b)) == a.cmp(b)` for all `Key` pairs, reproducing the extended collation order (`Boolean` < `Number` < `Char` < `String` < `Json`) by tag-prefixing each subscript with its `Subscript` discriminant
2. **Prefix-free per subscript**: no encoded subscript is a byte-prefix of a different encoded subscript. String and JSON payloads are self-terminating: `0x00` is escaped as `0x00 0xFF` and the payload terminates with `0x00 0x00`
3. **Prefix-closed over descendants**: `b` is a descendant of `a` if and only if `enc(a)` is a byte-prefix of `enc(b)`

Per-variant encodings SHALL be:

- `Boolean`: one byte, `0x00` or `0x01`
- `Number`: the order-preserving `8`-byte form of the `f64` (sign bit flipped when positive, all bits inverted when negative), so integers and floats interleave in one numeric order; `NaN` canonicalizes to a single bit pattern and sorts above all finite values, matching `OrderedFloat`
- `Char`: UTF-8 bytes plus terminator
- `String`: escaped and terminated per property `2`
- `Json`: the escaped, terminated encoding of `serde_json::Value::to_string()`, which is what `Ord for Subscript` compares; the `preserve_order` feature SHALL remain off so the rendering is canonical

`EncodedKey::prefix_successor` SHALL return the shortest byte string greater than every extension of the receiver, formed by incrementing the last byte below `0xFF` and truncating.

Node pivots and leaf keys SHALL be front-coded: each key stores the length of its shared prefix with its predecessor plus its own suffix. Nodes SHALL use a slotted page layout written by `memcpy`; per-page bincode serialization plus LZ4 compression is removed.

#### Scenario: Encoding preserves collation

- **WHEN** two keys are compared via `memcmp` on their encodings
- **THEN** the result equals the result of comparing the keys under the extended collation order, for every pair of subscript types

#### Scenario: Round trip

- **WHEN** a key is encoded and decoded
- **THEN** the result equals the original, including empty strings, negative and fractional numbers, strings containing `0x00`, and nested JSON

#### Scenario: Numbers order across the integer and float boundary

- **WHEN** the keys `[-10]`, `[0]`, `[1.5]`, `[10]`, and `[100]` are encoded
- **THEN** their byte orderings are ascending in that sequence

#### Scenario: No encoded subscript prefixes another

- **WHEN** `["AB"]` and `["ABC"]` are encoded
- **THEN** neither encoding is a byte-prefix of the other

#### Scenario: Descendants are exactly the byte-extensions

- **WHEN** `enc(["AB"])` is tested as a byte-prefix of `enc(["AB","X"])` and of `enc(["ABC"])`
- **THEN** it is a prefix of the first and not of the second, so a kill of `["AB"]` covers `["AB","X"]` and does not cover `["ABC"]`

#### Scenario: Prefix successor bounds the subtree

- **WHEN** `prefix_successor(enc(k))` is computed for any key `k`
- **THEN** every encoding prefixed by `enc(k)` is strictly below it, and no encoding not prefixed by `enc(k)` lies in `[enc(k), prefix_successor(enc(k)))`

#### Scenario: Comparison is a byte comparison

- **WHEN** a node's pivots are binary-searched for a target key
- **THEN** each comparison is a byte comparison; no `Vec` walk or `String` comparison is performed

### Requirement: Capacity is a byte budget

Node and buffer capacity SHALL be derived from the node size in bytes and the `e` parameter (default `e = 0.5`), stored on the `BTree`:

- `pivot_budget = e * usable_node_bytes`
- `buffer_budget = (1 - e) * usable_node_bytes`

A node splits when its pivot region exceeds `pivot_budget`. A buffer flushes when its entries exceed `buffer_budget`. Buffer occupancy SHALL be accounted in bytes, never as an entry count.

`min_degree` SHALL NOT be used as a capacity source. It is retained only as the structural underflow invariant: a node (other than the root) keeps at least `min_degree - 1` pivots.

#### Scenario: Capacity is independent of `min_degree`

- **WHEN** `min_degree` is `3` and the node size is `64KB`
- **THEN** the buffer holds on the order of `10^3` entries, not `2 * min_degree - 1`

#### Scenario: Byte accounting with mixed value sizes

- **WHEN** a buffer holds a mix of small and large messages whose total size reaches `buffer_budget`
- **THEN** a flush is triggered regardless of the entry count

### Requirement: Multi-page nodes

A node SHALL occupy a contiguous extent of `NODE_PAGES` pages (default `16`, giving `64KB` nodes). `NodeId` continues to name the extent's first `PageId`. The page allocator SHALL support contiguous extent allocation and deallocation.

#### Scenario: Node extent allocation

- **WHEN** a new node is allocated on a disk-backed tree
- **THEN** `NODE_PAGES` contiguous pages are allocated and the first page's id becomes the `NodeId`

### Requirement: Message types

The buffer SHALL hold point messages, represented as a `Message` enum with two variants:

- `Set(NodeDataRef)`: set or update a key's value and data
- `Delete`: delete a single key's value

Subtree deletion SHALL NOT be a `Message` variant; it is represented as a tombstone range.

#### Scenario: Delete semantics

- **WHEN** `Delete` is applied to a key with descendants
- **THEN** only the key's value is removed; descendants remain intact

### Requirement: Value indirection for large values

`Message::Set` SHALL carry a `NodeDataRef`, which is either an inline `Value` (below `INLINE_VALUE_MAX`, default `256` bytes) or a `BlobId` naming an overflow extent. Values at or above the threshold SHALL be written to a blob extent and referenced by id.

**Ownership invariant**: a `BlobId` SHALL be referenced by exactly one buffer entry or leaf value per tree version. Every operation either moves the reference or drops it; none duplicates it. Specifically: a flush moves a `Set` message; a split partitions entries so each lands in one half; a tombstone fan-out copies tombstones, which carry no `NodeDataRef`; a COW clone copies the reference into a version that supersedes the original rather than coexisting with it logically.

**Reclamation** SHALL be deferred to GC, never performed inline, because an older snapshot may still read the superseded version. A blob SHALL be enqueued as a `GcCandidate::Blob` at exactly these events:

1. a `Set` or `Delete` is applied over a leaf value holding a `BlobId`
2. a buffer merge or flush drops a lower-`seq` `Set` superseded by a higher-`seq` one for the same key
3. a tombstone removes a covered leaf key whose value held a `BlobId`
4. GC reclaims a node version reachable only from a killed-subtree root (see the `node-gc` capability)

A blob SHALL NOT be enqueued when GC reclaims a node as a superseded version, because that reference moved into the current tree and is still live.

#### Scenario: Large value is stored out of line

- **WHEN** a `10KB` value is set
- **THEN** it is written to a blob extent and the buffered message carries a `BlobId`

#### Scenario: Buffered messages stay bounded

- **WHEN** a transaction sets many large values
- **THEN** each buffered message is bounded by `INLINE_VALUE_MAX`, so no buffer can overflow its node's page extent

#### Scenario: Blob enqueued when a leaf value is overwritten

- **WHEN** a `Set` carrying a new `BlobId` is applied over a leaf value holding an older `BlobId`
- **THEN** the older blob is enqueued for GC and is not deallocated during the flush

#### Scenario: Blob enqueued when a superseded message is dropped

- **WHEN** a buffer holds `Set([1], blob=B1, seq=5)` and a merge adds `Set([1], blob=B2, seq=9)`, and the flush drops the `seq=5` entry
- **THEN** `B1` is enqueued for GC

#### Scenario: Reference is moved, not copied, by a flush

- **WHEN** a `Set` carrying a `BlobId` is flushed from a parent's buffer into a child's buffer
- **THEN** exactly one entry references that blob afterwards; the parent no longer does

#### Scenario: Live blob survives reclamation of the old version

- **WHEN** a key's large value is overwritten and GC later reclaims the superseded leaf version that still physically holds the new `BlobId`
- **THEN** the new blob is not deallocated and the key's value still reads back

### Requirement: Buffer entry structure

Each buffer entry SHALL be a `BufferEntry` containing:

- `key: EncodedKey`: the encoded target key
- `msg: Message`: the operation to perform
- `seq: Lsn`: the commit LSN, a newtype over `u64`, assigned by the WAL append

`seq` SHALL NOT be a per-transaction counter, and SHALL NOT be a bare `u64`. Because `Batch::build` resolves intra-transaction ordering by tick and the write buffer holds at most one write per key, there is at most one message per key per commit, so one `seq` per commit is sufficient; it is a field of `Batch`.

#### Scenario: Ordering is total across transactions

- **WHEN** transaction `A` and transaction `B` both write key `[1]` and commit in that order
- **THEN** `B`'s message carries the higher `seq`, and resolution returns `B`'s value

#### Scenario: Recovery reproduces resolution

- **WHEN** the WAL is replayed
- **THEN** each message is stamped with the `Lsn` read from its record, so the resolved state matches the pre-crash state

### Requirement: Range tombstones

Subtree deletions SHALL be stored in a per-node `tombstones` list as `Tombstone { start: EncodedKey, end: EncodedKey, seq: Lsn }`, a half-open range `[start, end)`. `tombstones` is separate from `buffer`.

A kill of key `k` SHALL produce `start = enc(k)` and `end = prefix_successor(enc(k))`, which by the encoding's prefix-closure property covers exactly `k` and its descendants.

A tombstone suppresses a key within its range only when the tombstone's `seq` is strictly higher than that of the key's resolving message. A tombstone SHALL NOT unconditionally annihilate descendants.

#### Scenario: Covering check is a range comparison

- **WHEN** a read checks whether a subtree delete covers its target key
- **THEN** the check is a range comparison against the tombstone list; the key's proper prefixes are not probed individually

#### Scenario: Common case is one branch

- **WHEN** a node's `tombstones` list is empty
- **THEN** the covering check returns immediately after one emptiness test

#### Scenario: Kill then set within one transaction

- **WHEN** a transaction performs `KILL ^A(1)` and then `SET ^A(1,"x")=1`
- **THEN** after commit, `^A(1,"x")` has its value; `Batch::build` resolved the ordering by tick, so the `Set` reaches the tree and shares the tombstone's `seq`, and the "strictly higher" rule leaves it standing

#### Scenario: Set then kill within one transaction

- **WHEN** a transaction performs `SET ^A(1,"x")=1` and then `KILL ^A(1)`
- **THEN** after commit, `^A(1,"x")` is absent; `Batch::build` dropped the `Set` from the batch, so the tree never has to adjudicate two messages of equal `seq`

#### Scenario: Later kill suppresses earlier set

- **WHEN** a tombstone covering `[1]` has a higher `seq` than a `Set` for `[1,"a"]`
- **THEN** `[1,"a"]` is suppressed

### Requirement: Internal-node buffers and leaf invariant

Each internal `Node` SHALL maintain `buffer` (sorted by `(key, seq)`) and `tombstones`. Leaf nodes SHALL always have both empty; messages are applied directly to leaf keys and values during flush cascade and are never buffered at a leaf.

#### Scenario: Leaf invariant

- **WHEN** any operation completes
- **THEN** every leaf node has an empty `buffer` and an empty `tombstones` list

#### Scenario: Buffer sorted invariant

- **WHEN** entries are merged into a node's buffer
- **THEN** the buffer remains sorted by `(key, seq)`

### Requirement: Batched buffer insertion

`apply_batch(root, batch)` SHALL take a `&Batch` (point entries, tombstone ranges, and the commit LSN together), modify the root node once, sorted-merge the batch's entries into its buffer in a single `O(B + k)` pass, and append its tombstone ranges. A per-entry sorted insert SHALL NOT be provided, because it is `O(B)` per message and `O(B^2)` to fill a buffer.

The merge SHALL NOT assume the incoming batch's `seq` exceeds every `seq` already in the buffer; commits can reach a global's apply lock out of LSN order.

#### Scenario: Batch merged in one pass

- **WHEN** a batch of `k` entries is applied to a node whose buffer holds `B` entries
- **THEN** the merge is a single pass costing `O(B + k)`

#### Scenario: Non-overflowing batch touches only the root

- **WHEN** a batch is merged and neither budget is exceeded
- **THEN** no flush cascade occurs; only the root node is modified

### Requirement: Flush cascade

When a node exceeds its buffer budget, the system SHALL handle tombstones first, then point messages.

Tombstones:

1. A tombstone whose range **fully covers a child's pivot range** SHALL remove that child pointer and free the entire subtree; the tombstone is not pushed into the child
2. A tombstone that **partially overlaps** children SHALL be copied into each overlapped child's tombstone list
3. A tombstone reaching a leaf SHALL remove the covered keys

Point messages:

4. Partition buffer entries by child via binary search on the pivots
5. Select the child with the largest partition **in bytes**; ties broken leftmost
6. Move that partition to the child: sorted-merge into an internal child's buffer, or apply directly to a leaf's keys and values
7. Recurse if the receiving child's buffer now exceeds its budget
8. Propagate any resulting split upward

#### Scenario: Whole-subtree kill frees at the pivot

- **WHEN** a tombstone's range fully covers child `2`'s pivot range
- **THEN** child `2`'s pointer is removed and its subtree is freed; no message is written into child `2`

#### Scenario: Tombstone fans out across children

- **WHEN** a tombstone's range overlaps children `1`, `2`, and `3` without fully covering any
- **THEN** the tombstone is copied into all three children's tombstone lists; it is not delivered to only one

#### Scenario: Largest partition measured in bytes

- **WHEN** child `0` has `50` small messages and child `1` has `5` large messages totalling more bytes
- **THEN** child `1` is selected

#### Scenario: Flush to leaf child

- **WHEN** a flush sends messages to a leaf child
- **THEN** `Set` inserts or updates keys and `Delete` removes keys

#### Scenario: Cascading flush

- **WHEN** messages flushed to an internal child cause its buffer to exceed its budget
- **THEN** a flush cascade is triggered recursively on that child

#### Scenario: Leaf split after message application

- **WHEN** applying messages to a leaf causes it to exceed its pivot budget
- **THEN** the leaf splits and the split propagates upward

### Requirement: Message resolution within a batch

When multiple messages for the same key arrive in one flush batch, they SHALL be resolved by `seq`, highest wins. A covering tombstone suppresses a message only when the tombstone's `seq` is strictly higher.

#### Scenario: Set then delete same key

- **WHEN** a batch contains `Set(key=[1], seq=1)` and `Delete(key=[1], seq=2)`
- **THEN** the key `[1]` is deleted

#### Scenario: Delete then set same key

- **WHEN** a batch contains `Delete(key=[1], seq=1)` and `Set(key=[1], val="x", seq=2)`
- **THEN** the key `[1]` has value `"x"`

#### Scenario: Set survives an earlier tombstone

- **WHEN** a tombstone covering `[1]` has `seq=3` and a `Set` for `[1,"a"]` has `seq=5`
- **THEN** `[1,"a"]` has its value; the tombstone does not annihilate it

### Requirement: Read-path resolution

`get_at(root, key)` SHALL, at each internal node on the path:

1. Check for a covering tombstone (returning immediately when `tombstones` is empty), recording the highest covering `seq`
2. Binary-search `buffer` for the target key, taking the highest-`seq` match
3. Resolve: a `Set` whose `seq` exceeds any covering tombstone returns its value; a `Delete`, or a covering tombstone with higher `seq`, returns `None`; both terminate the descent
4. Otherwise descend, carrying the highest covering tombstone `seq` down

The covering check SHALL be performed once per level, not re-derived per prefix of the target key.

#### Scenario: Buffered set overrides leaf value

- **WHEN** the leaf stores `[1] -> "old"` and an ancestor's buffer holds `Set([1], "new")`
- **THEN** `get_at(root, [1])` returns `"new"` without reaching the leaf

#### Scenario: Buffered delete masks leaf value

- **WHEN** the leaf stores `[1] -> "val"` and an ancestor's buffer holds `Delete([1])`
- **THEN** `get_at(root, [1])` returns `None`

#### Scenario: Tombstone masks descendant

- **WHEN** the leaf stores `[1,"a"] -> "val"` and an ancestor holds a tombstone covering `[1]` with higher `seq`
- **THEN** `get_at(root, [1,"a"])` returns `None`

#### Scenario: Per-level cost on the common path

- **WHEN** a point read descends a path whose nodes have empty tombstone lists
- **THEN** each level costs one binary search plus one emptiness test; no per-prefix probe loop runs

### Requirement: Ancestor messages derived from the write batch

`ensure_ancestors` and `update_ancestors_after_kill` SHALL be removed. When the commit path builds a batch, it SHALL emit a `Set(prefix, NodeData::with_descendants())` message for each proper prefix of each written key, then deduplicate. This SHALL involve no tree access. Ancestor messages travel and resolve like any other `Set`, merging `has_descendants` by `OR`.

Ancestor messages SHALL NOT be injected upward into a parent's buffer during a flush.

`has_descendants` SHALL be treated as "may have descendants": a `Delete` or tombstone does not eagerly clear ancestors' flags.

#### Scenario: Ancestors derived without tree access

- **WHEN** a batch contains a write to `[1,"a","b"]`
- **THEN** `Set([1], with_descendants())` and `Set([1,"a"], with_descendants())` are added to the batch, with no read of the tree

#### Scenario: Ancestor messages deduplicate

- **WHEN** a transaction writes `1000` keys all prefixed by `[123]`
- **THEN** the batch contains one ancestor message for `[123]`, not `1000`

#### Scenario: No upward injection during flush

- **WHEN** a `Set` message is applied to a leaf during a flush cascade
- **THEN** no message is written into any ancestor node as part of that flush

### Requirement: `$DATA` resolution

`data_internal` SHALL resolve the value component as `get_at` does. For the descendants component:

- a resolved `Set` with `has_descendants = false` reports no descendants
- a resolved `Set` with `has_descendants = true` SHALL be confirmed by a single bounded prefix probe (one cursor seek to the first key strictly after the target that is prefixed by it, resolving buffers and tombstones as any scan does), because the flag is conservative
- a highest-`seq` covering tombstone reports `0`

`data_internal` SHALL NOT prefix-scan the buffer at every level of the path.

#### Scenario: `$DATA` with buffered descendants

- **WHEN** the buffer holds `Set([1,"a"], "x")` and the ancestor message `Set([1], with_descendants())`
- **THEN** `$DATA(^VAR, [1])` reports `has_descendants = true`

#### Scenario: `$DATA` after a conservative flag

- **WHEN** `[1]` carries `has_descendants = true` but every descendant has since been deleted
- **THEN** the prefix probe finds no descendant and `$DATA` reports no descendants

#### Scenario: `$DATA` under a tombstone

- **WHEN** a tombstone covering `[1]` has the highest `seq` and the leaf still holds `[1]` and its descendants
- **THEN** `$DATA(^VAR, [1])` returns `0`

#### Scenario: `$DATA` does not scan every buffer

- **WHEN** `$DATA` resolves a key from a buffer at level `1` of a height-`5` tree
- **THEN** at most one prefix probe is performed, not one buffer prefix scan per level

### Requirement: Range scan, `$ORDER`, and `$QUERY` buffer merging

`collect_at`, `order_internal`, and `query_internal` SHALL merge buffered messages and tombstones at every internal node on the scan path.

`Cursor`'s `StackEntry` SHALL hold, per level, an `Arc<Node>` pinning that node, an index `Range` naming the in-range window of its buffer, a merge position within that window, and the highest covering tombstone `seq` inherited from above. `StackEntry` consequently loses `Copy`.

`StackEntry` SHALL NOT hold a borrowed slice of buffer entries: the entries live in an `Arc<Node>` owned by the `NodeCache`, which Phase B makes evictable, so a borrow cannot be held across the scan's await points. Holding the `Arc` pins the levels the cursor stands on.

During iteration, buffer entries are merged with child-subtree entries in sorted order; buffer entries win on key collisions by `seq`; `Delete` suppresses the matching key; a tombstone suppresses every key in its range with lower `seq`.

Because `order_internal` and `query_internal` are implemented on `Cursor`, they SHALL inherit this resolution rather than implementing their own.

#### Scenario: Buffered entries appear in range scan

- **WHEN** a scan covers `[1]` through `[5]` and an internal node's buffer holds `Set([3], "buffered")`
- **THEN** the scan yields `[3] -> "buffered"` in sorted position, overriding any leaf value for `[3]`

#### Scenario: Buffered delete suppresses entry in range scan

- **WHEN** a scan covers `[1]` through `[5]`, the leaf holds `[3] -> "val"`, and an ancestor's buffer holds `Delete([3])`
- **THEN** the scan does not yield `[3]`

#### Scenario: Tombstone suppresses a range

- **WHEN** a scan covers `[1]` through `[5]`, the leaf holds `[2]`, `[2,"a"]`, `[2,"b"]`, `[3]`, and an ancestor holds a tombstone covering `[2]`
- **THEN** the scan yields `[3]` and none of `[2]`, `[2,"a"]`, `[2,"b"]`

#### Scenario: `$ORDER` sees buffered siblings

- **WHEN** a sibling exists only as a buffered `Set` and has not reached a leaf
- **THEN** `$ORDER` returns it

#### Scenario: `$ORDER` skips tombstoned siblings

- **WHEN** a sibling's subtree is covered by a higher-`seq` tombstone
- **THEN** `$ORDER` skips it

### Requirement: Split and merge partitioning

When an internal node splits, buffer entries with keys below the split pivot SHALL go to the left half and the rest to the right half. Tombstone ranges SHALL be clipped at the pivot and copied to whichever halves they still overlap.

When two siblings merge, their buffers SHALL be combined via sorted merge and their tombstone lists concatenated; if the merged buffer exceeds its budget, a cascade runs immediately.

`shrink_root_chain` SHALL flush or hand down the root's buffer and tombstones before collapsing the root.

#### Scenario: Buffer partitioned on split

- **WHEN** a node with buffer entries for `[1], [3], [5], [7]` splits at median `[4]`
- **THEN** the left half holds `[1], [3]` and the right half holds `[5], [7]`; no entry appears in both

#### Scenario: Tombstone clipped on split

- **WHEN** a node holding a tombstone covering `[1]` through `[9]` splits at `[4]`
- **THEN** both halves receive a tombstone clipped to their own key range, with the same `seq`; the covered range is neither lost nor widened

#### Scenario: Buffers combined on merge

- **WHEN** two siblings merge with left buffer `[Set([1], seq=1)]` and right buffer `[Set([5], seq=2)]`
- **THEN** the merged buffer is `[Set([1], seq=1), Set([5], seq=2)]`

### Requirement: Serialization format

Node serialization SHALL include the `buffer` and `tombstones` fields. Empty collections serialize as a length of `0`. Keys within the node are front-coded; the layout is slotted.

#### Scenario: Empty collections roundtrip

- **WHEN** a leaf node is serialized and deserialized
- **THEN** its `buffer` and `tombstones` are empty and no other field is lost

#### Scenario: Non-empty roundtrip

- **WHEN** an internal node with `3` buffer entries and `2` tombstones is serialized and deserialized
- **THEN** both collections are restored with the same contents and order
