## MODIFIED Requirements

### Requirement: find_predecessor_entry for general reverse lookup

`BTree` SHALL provide `find_predecessor_entry(&self, NodeId, &Key) -> Result<Option<(Key, Arc<Value>)>>` that returns the entry with the largest key strictly less than the target. This is the symmetric counterpart to `find_successor_entry`, which likewise returns `Arc<Value>` in place of `Arc<NodeData>`. The method SHALL descend from root, tracking fallback candidates in ancestors, mirroring `find_successor_entry`'s approach in reverse.

#### Scenario: Predecessor exists in same leaf
- **WHEN** `find_predecessor_entry(root, key)` is called and the key before `key` is in the same leaf
- **THEN** the method returns that key-value pair

#### Scenario: Predecessor exists in ancestor
- **WHEN** `find_predecessor_entry(root, key)` is called and the predecessor is a separator key in an ancestor node
- **THEN** the method returns the ancestor's separator key-value pair

#### Scenario: No predecessor exists
- **WHEN** `find_predecessor_entry(root, key)` is called and `key` is less than or equal to the smallest key in the tree
- **THEN** the method returns `None`
