//! Node-related types for the B-tree storage system.
//!
//! This module defines the data structures used to represent nodes in the RUMPS
//! persistent B-tree storage. The primary types are:
//! - [`NodeId`]: Reference to a node (either on-disk page or in-memory index)
//! - [`Node`]: B-tree node structure with complete keys, children, and values
//!
//! A key has an entry in the tree if and only if it has a value; a key that
//! only has descendants has no entry of its own.
//!
//! # Storage Model
//!
//! RUMPS uses a B-tree for efficient disk-based storage of hierarchical MUMPS data.
//! While the MUMPS query semantics appear trie-like (hierarchical paths like
//! `^PATIENT(123,"NAME")`), the physical storage uses a flat B-tree where:
//!
//! - **Keys**: Complete paths stored as `Key` (e.g., `[123, "NAME"]`)
//! - **Nodes**: Group multiple key-value pairs for efficient disk I/O
//! - **Pages**: Each node fits in a fixed-size disk page (e.g., `4KB`)
//!
//! Example node contents:
//! ```text
//! Node {
//!   keys: [
//!     Key([123, "ADDR"]),
//!     Key([123, "DOB"]),
//!     Key([123, "NAME"]),
//!     Key([124, "NAME"]),
//!   ],
//!   values: [ ... the `Value` of each key ... ],
//! }
//! ```
//!
//! This allows reading many entries in a single disk operation rather than
//! requiring one I/O per hierarchy level as a trie would.

use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use rumps_types::{Key, Value};
use serde::de::{self, Deserializer, Visitor};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

use crate::error::{Result, StorageError};

/// Inline capacity for node vectors. For `min_degree=3`, max keys = `2*3-1 = 5`.
/// Use `8` for headroom with larger degrees. Re-exported as [`Node::INLINE_CAP`].
const INLINE_CAP: usize = 8;

/// Keys stored in a B-tree node; inlined up to [`Node::INLINE_CAP`].
pub(crate) type KeyVec = SmallVec<[Key; INLINE_CAP]>;

/// Values stored in a B-tree node; inlined up to [`Node::INLINE_CAP`].
pub(crate) type ValueVec = SmallVec<[Arc<Value>; INLINE_CAP]>;

/// Child pointers in a B-tree node; `children = keys + 1`.
pub(crate) type ChildVec = SmallVec<[NodeId; INLINE_CAP + 1]>;

/// Identifier for a node in the B-tree.
///
/// `NodeId` serves as an indirect reference to nodes rather than direct ownership
/// via `Box<Node>`. This design choice enables several critical features:
///
/// # Why `NodeId` Instead of `Box<Node>`?
///
/// 1. **Lazy Loading**: For persistent globals, child nodes can be loaded from disk
///    only when accessed, rather than loading entire subtrees into memory.
///
/// 2. **Scalability**: Large databases can exceed available memory. With `NodeId`,
///    only the working set of nodes needs to be resident in memory at any time.
///
/// 3. **Page Cache Integration**: Each `NodeId` maps to a disk page (for globals)
///    or in-memory slot (for locals), enabling LRU eviction and cache management.
///
/// 4. **Unified Model**: The same `Node` structure works for both:
///    - **Globals**: `NodeId` → `PageId` (disk page offset)
///    - **Locals**: `NodeId` → in-memory index in `HashMap`
///
/// 5. **MVCC Support**: Future snapshot isolation can reference different node
///    versions via `NodeId` without duplicating entire subtrees.
///
/// 6. **Compact Serialization**: Serializes as a single `u64` without wrapper overhead
///    thanks to `#[repr(transparent)]` and serde's transparent serialization.
///
/// # Implementation Notes
///
/// The storage layer (in `rumps-storage`) will provide a `NodeManager` or similar
/// abstraction to resolve `NodeId` → `Node` lookups, handling the distinction between
/// in-memory and on-disk storage transparently.
///
/// # Examples
///
/// ```ignore
/// use rumps_storage::node::NodeId;
///
/// // Create a node ID from a page offset
/// let node_id = NodeId::from(42u64);
/// assert_eq!(*node_id, 42);
/// ```
#[repr(transparent)]
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
pub(crate) struct NodeId(u64);

impl From<u64> for NodeId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl From<NodeId> for u64 {
    fn from(id: NodeId) -> Self {
        *id
    }
}

impl Deref for NodeId {
    type Target = u64;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Node({})", **self)
    }
}

/// Runtime representation of a B-tree node with `Arc`-wrapped values.
///
/// Values are wrapped in `Arc<Value>` so that cloning a node, or an entry
/// out of it, shares its values rather than copying them.
///
/// Serialization works directly on the `SmallVec` and `Arc` fields with no
/// intermediate allocation; each value is encoded as the `Value` itself, with
/// no tag byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    /// Complete key paths (sorted) stored in this node
    pub(crate) keys: KeyVec,
    /// References to child nodes (empty for leaf nodes)
    pub(crate) children: ChildVec,
    /// The value of each key, wrapped in `Arc` for cheap cloning.
    pub(crate) values: ValueVec,
    /// Whether this is a leaf node (no children)
    pub(crate) is_leaf: bool,
}

impl Serialize for Node {
    fn serialize<S: Serializer>(
        &self,
        ser: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::{SerializeSeq, SerializeStruct};
        let mut s = ser.serialize_struct("Node", 4)?;
        s.serialize_field("keys", &self.keys)?;
        s.serialize_field("children", &self.children)?;

        struct Values<'a>(&'a ValueVec);
        impl Serialize for Values<'_> {
            fn serialize<S: Serializer>(
                &self,
                ser: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut seq = ser.serialize_seq(Some(self.0.len()))?;
                self.0
                    .iter()
                    .try_for_each(|v| seq.serialize_element(v.as_ref()))?;
                seq.end()
            }
        }

        s.serialize_field("values", &Values(&self.values))?;
        s.serialize_field("is_leaf", &self.is_leaf)?;
        s.end()
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(
        de: D,
    ) -> std::result::Result<Self, D::Error> {
        struct NodeVisitor;

        impl<'de> Visitor<'de> for NodeVisitor {
            type Value = Node;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a Node struct")
            }

            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let keys = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::missing_field("keys"))?;
                let children = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::missing_field("children"))?;
                let raw: SmallVec<[Value; INLINE_CAP]> = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::missing_field("values"))?;
                let is_leaf = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::missing_field("is_leaf"))?;

                Ok(Node {
                    keys,
                    children,
                    values: raw.into_iter().map(Arc::new).collect(),
                    is_leaf,
                })
            }
        }

        de.deserialize_struct(
            "Node",
            &["keys", "children", "values", "is_leaf"],
            NodeVisitor,
        )
    }
}

impl Node {
    /// Inline capacity for `SmallVec` fields (`keys`, `values`, `children`).
    pub(crate) const INLINE_CAP: usize = INLINE_CAP;

    /// Creates a new empty leaf node.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::node::Node;
    ///
    /// let leaf = Node::new_leaf();
    /// assert!(leaf.is_leaf);
    /// assert!(leaf.keys.is_empty());
    /// assert!(leaf.children.is_empty());
    /// ```
    pub(crate) fn new_leaf() -> Self {
        Self {
            keys: SmallVec::new(),
            children: SmallVec::new(),
            values: SmallVec::new(),
            is_leaf: true,
        }
    }

    /// Creates a new empty internal node.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::node::Node;
    ///
    /// let internal = Node::new_internal();
    /// assert!(!internal.is_leaf);
    /// assert!(internal.keys.is_empty());
    /// ```
    pub(crate) fn new_internal() -> Self {
        Self {
            keys: SmallVec::new(),
            children: SmallVec::new(),
            values: SmallVec::new(),
            is_leaf: false,
        }
    }

    /// Returns the number of keys in this node.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::node::Node;
    /// use rumps_types::{Key, Value};
    /// use std::sync::Arc;
    ///
    /// let mut node = Node::new_leaf();
    /// node.keys.push(key!["A"]);
    /// node.values.push(Arc::new(Value::Integer(1)));
    ///
    /// assert_eq!(node.len(), 1);
    /// ```
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` if this node has no keys.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use rumps_storage::node::Node;
    ///
    /// let node = Node::new_leaf();
    /// assert!(node.is_empty());
    /// ```
    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Splits the node at its median entry. The node keeps the entries
    /// before the median, the returned node takes the entries after it, and
    /// for an internal node each half keeps the children on its side.
    /// Returns the median entry, which the caller promotes to the parent,
    /// and the right half.
    ///
    /// # Design Note: B-tree vs B+-tree Semantics
    ///
    /// This follows **B-tree semantics**, not B+-tree semantics: the median
    /// entry, value included, moves up into the parent, so data can live in
    /// both internal and leaf nodes. This is an **intentional divergence**
    /// from MUMPS, which keeps all data in the leaves of a B+-tree; it
    /// simplifies the implementation with the same asymptotic performance.
    ///
    /// # Example
    ///
    /// Splitting `[10, 20, 30, 40, 50]` (`min_degree = 3`) leaves `[10, 20]`
    /// in the node, promotes `30`, and returns `[40, 50]`:
    /// ```text
    /// Left:   [10, 20]
    /// Median: 30
    /// Right:  [40, 50]
    /// ```
    pub(crate) fn split(&mut self) -> Result<(Key, Arc<Value>, Self)> {
        let mid = self.keys.len() / 2;

        match (self.keys.get(mid), self.values.get(mid)) {
            (Some(_), Some(_)) => {
                // The median leaves the node before anything else moves, so
                // `keys = [..mid, mid + 1..]` and the right half then starts
                // at `mid`
                let k = self.keys.remove(mid);
                let v = self.values.remove(mid);
                let keys: KeyVec = self.keys.drain(mid..).collect();
                let values: ValueVec = self.values.drain(mid..).collect();

                // For `n` keys an internal node has `n + 1` children, so the
                // left half keeps `..=mid` and the right half takes the rest
                let children = if self.is_leaf {
                    ChildVec::new()
                } else {
                    self.children.drain(mid + 1..).collect()
                };

                Ok((
                    k,
                    v,
                    Self {
                        keys,
                        children,
                        values,
                        is_leaf: self.is_leaf,
                    },
                ))
            }
            _ => Err(StorageError::InvalidOperation(
                "Node has insufficient keys for splitting".to_string(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use rumps_types::{key, value};
    use smallvec::smallvec;

    use super::*;

    // Node Tests

    #[test]
    fn test_node_new_leaf() {
        let leaf = Node::new_leaf();
        assert!(leaf.is_leaf);
        assert!(leaf.keys.is_empty());
        assert!(leaf.children.is_empty());
        assert!(leaf.values.is_empty());
    }

    #[test]
    fn test_node_new_internal() {
        let internal = Node::new_internal();
        assert!(!internal.is_leaf);
        assert!(internal.keys.is_empty());
        assert!(internal.children.is_empty());
        assert!(internal.values.is_empty());
    }

    // Node serde roundtrip tests

    mod node_serde_tests {
        use super::*;

        #[test]
        fn roundtrip_empty_leaf() {
            let node = Node::new_leaf();
            let bytes = bincode::serialize(&node).unwrap();
            let restored: Node = bincode::deserialize(&bytes).unwrap();
            assert_eq!(node, restored);
        }

        #[test]
        fn roundtrip_empty_internal() {
            let node = Node::new_internal();
            let bytes = bincode::serialize(&node).unwrap();
            let restored: Node = bincode::deserialize(&bytes).unwrap();
            assert_eq!(node, restored);
        }

        #[test]
        fn roundtrip_leaf_with_data() {
            let node = Node {
                keys: smallvec![key![123, "NAME"], key![124, "DOB"]],
                children: smallvec![],
                values: smallvec![
                    Arc::new(value!("John")),
                    Arc::new(value!("1980")),
                ],
                is_leaf: true,
            };
            let bytes = bincode::serialize(&node).unwrap();
            let restored: Node = bincode::deserialize(&bytes).unwrap();
            assert_eq!(node, restored);
        }

        #[test]
        fn roundtrip_internal_with_children() {
            let node = Node {
                keys: smallvec![key![100], key![200], key![300]],
                children: smallvec![
                    NodeId::from(10u64),
                    NodeId::from(20u64),
                    NodeId::from(30u64),
                    NodeId::from(40u64),
                ],
                values: smallvec![
                    Arc::new(value!("sep")),
                    Arc::new(value!("sep")),
                    Arc::new(value!("sep")),
                ],
                is_leaf: false,
            };
            let bytes = bincode::serialize(&node).unwrap();
            let restored: Node = bincode::deserialize(&bytes).unwrap();
            assert_eq!(node, restored);
        }

        #[test]
        fn roundtrip_all_value_types() {
            let node = Node {
                keys: smallvec![
                    key!["bool"],
                    key!["int"],
                    key!["float"],
                    key!["char"],
                    key!["string"],
                    key!["json"],
                ],
                children: smallvec![],
                values: smallvec![
                    Arc::new(value!(true)),
                    Arc::new(value!(-42)),
                    Arc::new(value!(3.14159)),
                    Arc::new(value!('🦀')),
                    Arc::new(value!("hello")),
                    Arc::new(value!(serde_json::json!({"nested": [1, 2, 3]}))),
                ],
                is_leaf: true,
            };
            let bytes = bincode::serialize(&node).unwrap();
            let restored: Node = bincode::deserialize(&bytes).unwrap();
            assert_eq!(node, restored);
        }

        #[test]
        fn roundtrip_deep_keys() {
            let node = Node {
                keys: smallvec![
                    key!["l1", "l2", "l3", "l4", "l5"],
                    key![1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
                ],
                children: smallvec![],
                values: smallvec![
                    Arc::new(value!("deep")),
                    Arc::new(value!(12345)),
                ],
                is_leaf: true,
            };
            let bytes = bincode::serialize(&node).unwrap();
            let restored: Node = bincode::deserialize(&bytes).unwrap();
            assert_eq!(node, restored);
        }

        #[test]
        fn values_have_no_tag_byte() {
            let (k, v) = (key![1, "a"], value!("x"));
            let node = Node {
                keys: smallvec![k.clone()],
                children: smallvec![],
                values: smallvec![Arc::new(v.clone())],
                is_leaf: true,
            };
            let plain = (vec![k], Vec::<NodeId>::new(), vec![v], true);
            assert_eq!(
                bincode::serialize(&node).unwrap(),
                bincode::serialize(&plain).unwrap()
            );
        }

        #[test]
        fn empty_bytes_error() {
            let result = bincode::deserialize::<Node>(&[]);
            assert!(result.is_err());
        }

        #[test]
        fn malformed_bytes_error() {
            let garbage = vec![0xFF, 0xFE, 0xFD, 0xFC];
            let result = bincode::deserialize::<Node>(&garbage);
            assert!(result.is_err());
        }

        #[test]
        fn truncated_bytes_error() {
            let node = Node {
                keys: smallvec![key!["test"]],
                children: smallvec![],
                values: smallvec![Arc::new(value!(42))],
                is_leaf: true,
            };
            let bytes = bincode::serialize(&node).unwrap();
            let truncated = &bytes[..bytes.len() / 2];
            let result = bincode::deserialize::<Node>(truncated);
            assert!(result.is_err());
        }
    }
}
