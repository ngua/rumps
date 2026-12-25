#[cfg(test)]
#[allow(clippy::module_inception, reason = "`btree::tests` is a test file")]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::collections::{BTreeMap, HashSet};
    use std::iter;
    use std::sync::Arc;

    use futures::{StreamExt, TryStreamExt, future};
    use rumps_types::{Scan, Value, key, value};
    use smallvec::smallvec;
    use tokio::task;

    use crate::btree::*;
    use crate::error::StorageError;

    /// Asserts the B-tree invariants of the tree at `root`; every node but
    /// the root holds `min_degree - 1` to `2 * min_degree - 1` keys, the
    /// root holds at most that many and holds a key unless it is a leaf,
    /// every internal node has one more child than keys, and every leaf is
    /// at the same depth. `at` names the case for a failure message.
    pub(crate) async fn assert_valid(bt: &BTree, root: NodeId, at: &str) {
        let (min, max) = (bt.min_degree() - 1, 2 * bt.min_degree() - 1);
        let mut stack = vec![(root, 0usize)];
        let mut depths = Vec::new();

        while let Some((id, d)) = stack.pop() {
            let n = bt.load_node(id).await.unwrap();
            let len = n.keys.len();
            assert!(
                if id == root {
                    (n.is_leaf || len > 0) && len <= max
                } else {
                    (min..=max).contains(&len)
                },
                "{id:?} at depth `{d}` holds `{len}` keys; {at}",
            );
            if n.is_leaf {
                depths.push(d);
            } else {
                assert_eq!(n.children.len(), len + 1, "{id:?}; {at}");
                stack.extend(n.children.iter().map(|&c| (c, d + 1)));
            }
        }

        assert!(
            depths.iter().all(|d| Some(d) == depths.first()),
            "leaves at depths `{depths:?}`; {at}"
        );
    }

    /// The `NodeId`s of every node of the tree at `root`.
    pub(crate) async fn reachable(bt: &BTree, root: NodeId) -> HashSet<NodeId> {
        let mut stack = vec![root];
        let mut seen = HashSet::new();

        while let Some(id) = stack.pop() {
            seen.insert(id);
            stack.extend(bt.load_node(id).await.unwrap().children.iter());
        }

        seen
    }

    /// Every entry of the tree at `root`, in key order.
    async fn entries(bt: &BTree, root: NodeId) -> Vec<(Key, Value)> {
        bt.entries_at((), root, Scan::from(None), None)
            .try_collect()
            .await
            .unwrap()
    }

    /// A tree of `n` keys `[0]..[n]`, each set to its own number, deep
    /// enough to have internal nodes.
    async fn tree(bt: &BTree, n: i64) -> NodeId {
        let r = bt.create_tree().await.unwrap();
        futures::stream::iter(0..n)
            .fold(r, |r, i| async move {
                bt.set_at(r, &key![i], value!(i)).await.unwrap()
            })
            .await
    }

    #[test]
    fn test_btree_new() {
        let btree = BTreeBuilder::default().min_degree(3).build();
        assert!(btree.is_ok());
        assert_eq!(btree.unwrap().min_degree(), 3);
    }

    #[test]
    fn test_btree_new_min_degree_2() {
        let btree = BTreeBuilder::default().min_degree(2).build();
        assert!(btree.is_ok());
        assert_eq!(btree.unwrap().min_degree(), 2);
    }

    #[test]
    fn test_btree_new_invalid_min_degree_zero() {
        let btree = BTreeBuilder::default().min_degree(0).build();
        assert!(btree.is_err());
        match btree {
            Err(StorageError::InvalidConfiguration(msg)) => {
                assert!(msg.contains("min_degree must be >= 2"));
            }
            _ => panic!("Expected InvalidConfiguration error"),
        }
    }

    #[test]
    fn test_btree_new_invalid_min_degree_one() {
        let btree = BTreeBuilder::default().min_degree(1).build();
        assert!(btree.is_err());
        match btree {
            Err(StorageError::InvalidConfiguration(msg)) => {
                assert!(msg.contains("min_degree must be >= 2"));
            }
            _ => panic!("Expected InvalidConfiguration error"),
        }
    }

    #[test]
    fn test_btree_default() {
        let btree = BTreeBuilder::default().build().unwrap();
        assert_eq!(btree.min_degree(), 3);
    }

    #[tokio::test]
    async fn test_btree_initial_state() {
        let btree = BTreeBuilder::default().min_degree(4).build().unwrap();
        assert_eq!(btree.node_count(), 0);
        assert_eq!(btree.allocator.peek_next().await, NodeId::from(0));
    }

    #[tokio::test]
    async fn test_btree_node_count() {
        let btree = BTreeBuilder::default().build().unwrap();
        assert_eq!(btree.node_count(), 0);
    }

    #[tokio::test]
    async fn test_btree_with_memory_limit() {
        let btree = BTreeBuilder::default()
            .min_degree(3)
            .max_memory_bytes(1_000_000)
            .build()
            .unwrap();
        assert!(btree.has_memory_limit());
        assert_eq!(btree.min_degree(), 3);
    }

    #[tokio::test]
    #[cfg(feature = "debug")]
    async fn test_btree_stats() {
        let btree = BTreeBuilder::default().build().unwrap();
        let stats = btree.stats().await;
        assert_eq!(stats.node_count, 0);
        assert_eq!(stats.height, 0);
        assert_eq!(stats.splits, 0);
        assert_eq!(stats.merges, 0);
    }

    #[tokio::test]
    async fn test_concurrent_readers() {
        let btree = Arc::new(BTreeBuilder::default().build().unwrap());

        let handles = (0..10)
            .map(|_| {
                let btree_clone = Arc::clone(&btree);
                task::spawn(async move {
                    future::join_all((0..100).map(|_| async {
                        let _count = btree_clone.node_count();
                        let _stats = btree_clone.stats().await;
                    }))
                    .await;
                })
            })
            .collect::<Vec<_>>();

        future::try_join_all(handles).await.unwrap();
    }

    #[tokio::test]
    async fn test_concurrent_node_access() {
        let btree = Arc::new(BTreeBuilder::default().build().unwrap());

        // Insert a node
        let node_id = NodeId::from(1);
        btree.nodes.insert(node_id, Arc::new(Node::new_leaf()));

        // Concurrent reads should work
        let btree_clone = Arc::clone(&btree);
        let read_task =
            tokio::spawn(async move { btree_clone.nodes.get(node_id) });

        let local_read = btree.nodes.get(node_id);
        let spawned_read: Option<Arc<Node>> = read_task.await.unwrap();

        assert!(local_read.is_some());
        assert!(spawned_read.is_some());
    }

    #[tokio::test]
    async fn test_create_tree() {
        let btree = BTreeBuilder::default().build().unwrap();
        let root = btree.create_tree().await.unwrap();

        assert_eq!(btree.node_count(), 1);
        #[cfg(feature = "debug")]
        {
            let stats = btree.stats().await;
            assert_eq!(stats.height, 1);
        }

        // Root should be an empty leaf
        let node = btree.find_node(root).await.unwrap();
        assert!(node.is_leaf);
        assert!(node.keys.is_empty());
    }

    #[tokio::test]
    async fn test_create_multiple_trees() {
        let btree = BTreeBuilder::default().build().unwrap();

        let root1 = btree.create_tree().await.unwrap();
        let root2 = btree.create_tree().await.unwrap();
        let root3 = btree.create_tree().await.unwrap();

        // Each tree gets its own root
        assert_ne!(root1, root2);
        assert_ne!(root2, root3);
        assert_eq!(btree.node_count(), 3);
    }

    #[tokio::test]
    async fn test_delete_tree() {
        let btree = BTreeBuilder::default().build().unwrap();
        let root = btree.create_tree().await.unwrap();

        // Insert some data to create more nodes
        let mut r = root;
        r = btree.set_at(r, &key![1], value!(1)).await.unwrap();
        r = btree.set_at(r, &key![2], value!(2)).await.unwrap();

        let node_count_before = btree.node_count();
        assert!(node_count_before >= 1);

        // Each set retired the root it shadowed, and retired nodes stay in
        // the cache, so only the nodes of the tree at `r` are freed
        let freed = btree.delete_tree(r).await.unwrap();
        assert!(freed >= 1);
        assert_eq!(btree.node_count(), node_count_before - freed);
    }

    #[tokio::test]
    async fn test_find_node_not_found() {
        let btree = BTreeBuilder::default().build().unwrap();
        let node_id = NodeId::from(42);

        let result = btree.find_node(node_id).await;
        assert!(result.is_err());
        match result {
            Err(StorageError::NodeNotFound(id)) => {
                assert_eq!(id, u64::from(node_id));
            }
            _ => panic!("Expected NodeNotFound error"),
        }
    }

    #[tokio::test]
    async fn test_find_node_exists() {
        let btree = BTreeBuilder::default().build().unwrap();

        let node_id = NodeId::from(1);
        let test_node = Node::new_leaf();

        btree.nodes.insert(node_id, Arc::new(test_node.clone()));

        let result = btree.find_node(node_id).await;
        assert!(result.is_ok());
        let found_node = result.unwrap();
        assert_eq!(found_node.is_leaf, test_node.is_leaf);
        assert_eq!(found_node.keys.len(), test_node.keys.len());
    }

    #[tokio::test]
    async fn test_split_node_leaf() {
        let btree = BTreeBuilder::default().build().unwrap();

        let node_id = NodeId::from(100);
        let node = Node {
            keys: smallvec![key![10], key![20], key![30], key![40], key![50]],
            children: smallvec![],
            values: smallvec![
                Arc::new(value!(10)),
                Arc::new(value!(20)),
                Arc::new(value!(30)),
                Arc::new(value!(40)),
                Arc::new(value!(50)),
            ],
            is_leaf: true,
        };

        let mut ctx = ApplyCtx::default();
        ctx.owned.insert(node_id, node);

        let result = btree.split_node(&mut ctx, node_id).await;
        assert!(result.is_ok());
        let (median_key, median_value, right_id) = result.unwrap();

        assert_eq!(median_key, key![30]);
        assert_eq!(*median_value, value!(30));

        let left = ctx.owned.get(&node_id).unwrap();
        assert_eq!(left.keys.len(), 2);
        assert_eq!(left.keys[0], key![10]);
        assert_eq!(left.keys[1], key![20]);

        // Both halves stay in the apply until it finishes
        assert!(btree.nodes.get(right_id).is_none());
        let right = ctx.owned.get(&right_id).unwrap();
        assert_eq!(right.keys.len(), 2);
        assert_eq!(right.keys[0], key![40]);
        assert_eq!(right.keys[1], key![50]);

        #[cfg(feature = "debug")]
        {
            let stats = btree.stats().await;
            assert_eq!(stats.splits, 1);
        }
    }

    #[tokio::test]
    async fn test_merge_nodes_leaf() {
        let btree = BTreeBuilder::default().build().unwrap();

        let left_id = NodeId::from(100);
        let right_id = NodeId::from(101);
        let sep_key = key![30];
        let sep_val = Arc::new(value!(30));

        let left_node = Node {
            keys: smallvec![key![10], key![20]],
            children: smallvec![],
            values: smallvec![Arc::new(value!(10)), Arc::new(value!(20)),],
            is_leaf: true,
        };

        let right_node = Node {
            keys: smallvec![key![40], key![50]],
            children: smallvec![],
            values: smallvec![Arc::new(value!(40)), Arc::new(value!(50)),],
            is_leaf: true,
        };

        // The left node is owned by the apply, and the right one published
        let mut ctx = ApplyCtx::default();
        ctx.owned.insert(left_id, left_node);
        btree.nodes.insert(right_id, Arc::new(right_node));

        btree
            .merge_nodes(&mut ctx, left_id, sep_key, sep_val, right_id)
            .await
            .unwrap();

        let merged = ctx.owned.get(&left_id).unwrap();
        assert_eq!(merged.keys.len(), 5);
        assert_eq!(merged.keys[0], key![10]);
        assert_eq!(merged.keys[2], key![30]);
        assert_eq!(merged.keys[4], key![50]);

        // The published right node is retired, not freed, so a reader of
        // the version that holds it can still read it
        assert_eq!(ctx.retired, vec![Garbage::Node(right_id)]);
        assert!(ctx.freed.is_empty());
        assert_eq!(btree.find_node(right_id).await.unwrap().keys.len(), 2);

        #[cfg(feature = "debug")]
        {
            let stats = btree.stats().await;
            assert_eq!(stats.merges, 1);
        }
    }

    #[tokio::test]
    async fn merge_frees_owned_right_node() {
        let btree = BTreeBuilder::default().build().unwrap();
        let mut ctx = ApplyCtx::default();

        let leaf = |ks: [i64; 2]| Node {
            keys: ks.iter().map(|&k| key![k]).collect(),
            children: smallvec![],
            values: ks.iter().map(|&k| Arc::new(value!(k))).collect(),
            is_leaf: true,
        };
        let left = ctx.create(&btree, leaf([10, 20])).await.unwrap();
        let right = ctx.create(&btree, leaf([40, 50])).await.unwrap();

        btree
            .merge_nodes(&mut ctx, left, key![30], Arc::new(value!(30)), right)
            .await
            .unwrap();

        // No reader has seen the owned right node, so it leaves the apply
        // to be freed and nothing is retired
        assert_eq!(ctx.freed, vec![right]);
        assert!(ctx.retired.is_empty());
        assert!(!ctx.owned.contains_key(&right));
        assert_eq!(ctx.owned.get(&left).unwrap().keys.len(), 5);

        ctx.finish(&btree).await.unwrap();
        assert!(btree.nodes.get(right).is_none());
    }

    #[tokio::test]
    async fn retire_subtrees_frees_only_the_owned_part() {
        let btree = BTreeBuilder::default().build().unwrap();
        let mut ctx = ApplyCtx::default();

        let leaf = |k: i64| Node {
            keys: smallvec![key![k]],
            children: smallvec![],
            values: smallvec![Arc::new(value!(k))],
            is_leaf: true,
        };

        // A published leaf, and an owned internal node over it and an owned
        // leaf
        let shared = btree.allocator.allocate().await.unwrap();
        btree.nodes.insert(shared, Arc::new(leaf(3)));
        let owned = ctx.create(&btree, leaf(1)).await.unwrap();
        let top = ctx
            .create(
                &btree,
                Node {
                    keys: smallvec![key![2]],
                    children: smallvec![owned, shared],
                    values: smallvec![Arc::new(value!(2))],
                    is_leaf: false,
                },
            )
            .await
            .unwrap();

        ctx.retire_subtrees(smallvec![top]);

        // The owned part is freed, and the published leaf below it retired
        // by its root without being read
        let mut freed = ctx.freed.clone();
        freed.sort();
        let mut want = vec![top, owned];
        want.sort();
        assert_eq!(freed, want);
        assert_eq!(ctx.retired, vec![Garbage::Subtree(shared)]);
        assert!(ctx.owned.is_empty());
        assert_eq!(btree.find_node(shared).await.unwrap().keys.len(), 1);
    }

    /// A page a discarded node held is not handed back while the apply
    /// runs, so nothing a node still points to can be reallocated under it;
    /// `finish` frees it, and only then is it allocatable again.
    #[tokio::test]
    async fn discarded_pages_are_freed_by_finish() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Arc::new(
            engine::Disk::create(
                dir.path(),
                engine::StorageConfig::default(),
                3,
                None,
            )
            .await
            .unwrap(),
        );
        let btree = BTreeBuilder::default()
            .storage(Arc::clone(&disk))
            .build()
            .unwrap();
        let mut ctx = ApplyCtx::default();

        let id = ctx.create(&btree, Node::new_leaf()).await.unwrap();
        ctx.retire_subtrees(smallvec![id]);
        assert_eq!(ctx.freed, vec![id]);

        // Still allocated, so the apply cannot be handed it back
        let next = ctx.create(&btree, Node::new_leaf()).await.unwrap();
        assert_ne!(next, id);

        ctx.finish(&btree).await.unwrap();

        // Freed with the apply, the page is the next one handed out
        let mut after = ApplyCtx::default();
        assert_eq!(after.create(&btree, Node::new_leaf()).await.unwrap(), id);
    }

    /// A write path cannot change a node the apply did not create: each
    /// attempt fails, shadows and retires nothing, and leaves the published
    /// node as it was.
    #[tokio::test]
    async fn mutating_an_unowned_node_fails() {
        let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
        let r = tree(&bt, 10).await;
        let before = (*bt.load_node(r).await.unwrap()).clone();
        let child = before.children.first().copied().unwrap();
        let mut ctx = ApplyCtx::default();

        assert!(matches!(
            ctx.modify(r),
            Err(StorageError::InvalidOperation(_))
        ));
        assert!(matches!(
            ctx.own_child(&bt, r, 0).await,
            Err(StorageError::InvalidOperation(_))
        ));
        assert!(matches!(
            bt.split_child(&mut ctx, r, 0, child).await,
            Err(StorageError::InvalidOperation(_))
        ));

        assert!(ctx.owned.is_empty());
        assert!(ctx.retired.is_empty());
        assert!(ctx.freed.is_empty());
        assert_eq!(*bt.load_node(r).await.unwrap(), before);

        // An owned parent is no help: the child the split reads must be
        // owned too, and the parent keeps the children it had. The copy is
        // the only node the apply owns, so the split made none of its own
        let copy = ctx.own_root(&bt, r).await.unwrap();
        let split = bt.split_child(&mut ctx, copy, 0, child).await;

        assert!(
            matches!(
                &split,
                Err(StorageError::InvalidOperation(m))
                    if m.contains("is not owned by the apply")
            ),
            "{split:?}"
        );
        assert_eq!(ctx.owned.keys().copied().collect::<Vec<_>>(), vec![copy]);
        assert_eq!(*ctx.read_owned(copy).unwrap(), before);
        assert_eq!(*bt.load_node(r).await.unwrap(), before);
    }

    #[cfg(test)]
    mod search_from_node_tests {
        use super::*;

        #[tokio::test]
        async fn empty_tree_returns_none() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let result =
                btree.search_from_node(root, &key![123]).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn exact_match() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();
            let value = value!("test");

            let root =
                btree.set_at(root, &key![123], value.clone()).await.unwrap();

            let result =
                btree.search_from_node(root, &key![123]).await.unwrap();
            assert!(result.is_some());
            assert_eq!(*result.unwrap(), value);
        }

        #[tokio::test]
        async fn nonexistent_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![100], value!(1)).await.unwrap();
            let root = btree.set_at(root, &key![200], value!(2)).await.unwrap();

            // Key between existing keys
            assert!(
                btree
                    .search_from_node(root, &key![150])
                    .await
                    .unwrap()
                    .is_none()
            );
            // Key before all
            assert!(
                btree
                    .search_from_node(root, &key![50])
                    .await
                    .unwrap()
                    .is_none()
            );
            // Key after all
            assert!(
                btree
                    .search_from_node(root, &key![300])
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn multiple_keys() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![1], value!(1)).await.unwrap();
            let root = btree.set_at(root, &key![2], value!(2)).await.unwrap();
            let root = btree.set_at(root, &key![3], value!(3)).await.unwrap();

            assert_eq!(
                btree
                    .search_from_node(root, &key![1])
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                &value!(1)
            );
            assert_eq!(
                btree
                    .search_from_node(root, &key![2])
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                &value!(2)
            );
            assert_eq!(
                btree
                    .search_from_node(root, &key![3])
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                &value!(3)
            );
        }

        #[tokio::test]
        async fn nested_keys() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_at(root, &key![1, 2, 3], value!("nested"))
                .await
                .unwrap();

            let result =
                btree.search_from_node(root, &key![1, 2, 3]).await.unwrap();
            assert!(result.is_some());
            assert_eq!(*result.unwrap(), value!("nested"));

            // The ancestor has no entry, but has descendants
            let ancestor =
                btree.search_from_node(root, &key![1]).await.unwrap();
            assert!(ancestor.is_none());
            assert_eq!(
                btree.data_at(root, &key![1]).await.unwrap(),
                DataStatus::HasDescendants
            );
        }

        #[tokio::test]
        async fn after_tree_splits() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap()); // min_degree=3, max_keys=5
            let root = btree.create_tree().await.unwrap();

            let keys_to_insert = [10i64, 20, 30, 40, 50, 60, 70, 80];
            let r =
                futures::stream::iter(keys_to_insert.iter())
                    .fold(root, |acc, &i| {
                        let bt = Arc::clone(&btree);
                        async move {
                            bt.set_at(acc, &key![i], value!(i)).await.unwrap()
                        }
                    })
                    .await;

            // Verify keys are retrievable after splits
            assert_eq!(
                btree
                    .search_from_node(r, &key![30])
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                &value!(30)
            );
            assert_eq!(
                btree
                    .search_from_node(r, &key![60])
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                &value!(60)
            );
        }
    }

    #[cfg(test)]
    mod set_at_node_tests {
        use super::*;

        #[tokio::test]
        async fn creates_no_ancestors() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_at(root, &key![1, 2, 3], value!("leaf"))
                .await
                .unwrap();

            // Leaf should have value
            let leaf = btree
                .search_from_node(root, &key![1, 2, 3])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(*leaf, value!("leaf"));

            // The tree holds only the one entry; the ancestors have none
            let node = btree.find_node(root).await.unwrap();
            assert_eq!(node.keys.as_slice(), &[key![1, 2, 3]]);
            assert!(btree.get_at(root, &key![1]).await.unwrap().is_none());
            assert!(btree.get_at(root, &key![1, 2]).await.unwrap().is_none());
            assert_eq!(
                btree.data_at(root, &key![1]).await.unwrap(),
                DataStatus::HasDescendants
            );
            assert_eq!(
                btree.data_at(root, &key![1, 2]).await.unwrap(),
                DataStatus::HasDescendants
            );
        }

        /// A key promoted into an internal node by a split is updated in
        /// place, not copied into a leaf below it
        #[tokio::test]
        async fn update_internal_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // `min_degree` `3`, so these six entries split the root and
            // promote `[1, "b"]`
            let bt = &btree;
            let keys = [
                key![1],
                key![1, "a"],
                key![1, "b"],
                key![2],
                key![2, "a"],
                key![3],
            ];
            let root = futures::stream::iter(keys.iter())
                .map(Ok::<_, StorageError>)
                .try_fold(root, |r, k| async move {
                    bt.set_at(r, k, value!("old")).await
                })
                .await
                .unwrap();

            let root = btree
                .set_at(root, &key![1, "b"], value!("new"))
                .await
                .unwrap();

            assert_eq!(
                btree
                    .search_from_node(root, &key![1, "b"])
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                &value!("new")
            );

            let top = btree.find_node(root).await.unwrap();
            assert!(!top.is_leaf);
            assert!(top.keys.contains(&key![1, "b"]), "promoted to the root");

            let found: Vec<(Key, Value)> = btree
                .entries_at((), root, Scan::forward(..), None)
                .try_filter(|(k, _)| future::ready(*k == key![1, "b"]))
                .try_collect()
                .await
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(
                found.first().unwrap().1,
                value!("new"),
                "the one entry holds the new value"
            );
        }

        /// A key that a split promotes out of the child being descended
        /// into is updated in the parent the median lands in
        #[tokio::test]
        async fn update_split_median() {
            let btree = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = btree.create_tree().await.unwrap();
            let bt = &btree;

            // Leaves `[1]`, `[3]` and `[5, 6, 7]` under a root of `[2, 4]`,
            // so the descent to `6` splits a full leaf whose median is `6`
            let root = futures::stream::iter(1..=7i64)
                .map(Ok::<_, StorageError>)
                .try_fold(root, |r, i| async move {
                    bt.set_at(r, &key![i], value!(i)).await
                })
                .await
                .unwrap();

            let root = btree.set_at(root, &key![6], value!(60)).await.unwrap();

            let found: Vec<(Key, Value)> = btree
                .entries_at((), root, Scan::forward(..), None)
                .try_collect()
                .await
                .unwrap();
            let expected: Vec<(Key, Value)> = (1..=7i64)
                .map(|i| (key![i], if i == 6 { value!(60) } else { value!(i) }))
                .collect();
            assert_eq!(found, expected);
        }

        /// Re-setting every key of a tree deep enough to hold keys in its
        /// internal nodes updates each one in place
        #[tokio::test]
        async fn update_all_keys() {
            let btree = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = btree.create_tree().await.unwrap();
            let bt = &btree;

            let root = futures::stream::iter(0..200i64)
                .map(Ok::<_, StorageError>)
                .try_fold(root, |r, i| async move {
                    bt.set_at(r, &key![i], value!(i)).await
                })
                .await
                .unwrap();

            let root = futures::stream::iter(0..200i64)
                .map(Ok::<_, StorageError>)
                .try_fold(root, |r, i| async move {
                    bt.set_at(r, &key![i], value!(i + 1000)).await
                })
                .await
                .unwrap();

            let found: Vec<(Key, Value)> = btree
                .entries_at((), root, Scan::forward(..), None)
                .try_collect()
                .await
                .unwrap();
            let expected: Vec<(Key, Value)> =
                (0..200i64).map(|i| (key![i], value!(i + 1000))).collect();
            assert_eq!(found, expected);
        }

        #[tokio::test]
        async fn update_existing_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![1], value!(100)).await.unwrap();

            let root = btree.set_at(root, &key![1], value!(200)).await.unwrap();

            let result = btree
                .search_from_node(root, &key![1])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(*result, value!(200));
        }

        #[tokio::test]
        async fn preserves_descendants_on_update() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Create a node with descendants
            let root =
                btree.set_at(root, &key![1, 2], value!(12)).await.unwrap();

            assert_eq!(
                btree.data_at(root, &key![1]).await.unwrap(),
                DataStatus::HasDescendants
            );

            // Set a value on parent
            let root = btree.set_at(root, &key![1], value!(1)).await.unwrap();

            // The parent has the new value and still has its descendant
            assert_eq!(
                btree.get_at(root, &key![1]).await.unwrap(),
                Some(value!(1))
            );
            assert_eq!(
                btree.data_at(root, &key![1]).await.unwrap(),
                DataStatus::Both
            );
            assert_eq!(
                btree.get_at(root, &key![1, 2]).await.unwrap(),
                Some(value!(12))
            );
        }

        #[tokio::test]
        async fn causes_tree_growth() {
            let btree = Arc::new(
                BTreeBuilder::default().min_degree(2).build().unwrap(),
            ); // Small degree to trigger splits
            let root = btree.create_tree().await.unwrap();

            #[cfg(feature = "debug")]
            let initial_height = btree.stats().await.height;

            // Insert many keys to cause splits
            let r =
                futures::stream::iter(0..20i64)
                    .fold(root, |acc, i| {
                        let bt = Arc::clone(&btree);
                        async move {
                            bt.set_at(acc, &key![i], value!(i)).await.unwrap()
                        }
                    })
                    .await;

            #[cfg(feature = "debug")]
            {
                let final_stats = btree.stats().await;
                assert!(final_stats.splits > 0);
                assert!(final_stats.height > initial_height);
            }

            // All keys should still be retrievable
            futures::stream::iter(0..20i64)
                .for_each(|i| {
                    let bt = Arc::clone(&btree);
                    async move {
                        let result =
                            bt.search_from_node(r, &key![i]).await.unwrap();
                        assert!(result.is_some(), "Key {} should exist", i);
                    }
                })
                .await;
        }
    }

    #[cfg(test)]
    mod apply_tests {
        use super::*;

        #[tokio::test]
        async fn sets_into_an_empty_tree() {
            let bt = BTreeBuilder::default().build().unwrap();
            let ops: Vec<_> =
                (0..20).map(|i| (key![i], Op::Set(value!(i)))).collect();

            let mut ctx = ApplyCtx::default();
            let r = bt.apply(None, ops, &mut ctx).await.unwrap().unwrap();
            ctx.finish(&bt).await.unwrap();

            futures::stream::iter(0..20)
                .for_each(|i| {
                    let bt = &bt;
                    async move {
                        let v = bt.get_at(r, &key![i]).await.unwrap();
                        assert_eq!(v, Some(value!(i)));
                    }
                })
                .await;
            assert_valid(&bt, r, "20 sets into an empty tree").await;
        }

        #[tokio::test]
        async fn kill_on_an_empty_tree_is_empty() {
            let bt = BTreeBuilder::default().build().unwrap();
            let mut ctx = ApplyCtx::default();

            let r = bt.apply(None, [(key![1], Op::Kill)], &mut ctx).await;
            assert_eq!(r.unwrap(), None);
            assert!(ctx.owned.is_empty());
        }

        /// A `KillSet` reaches the apply as a `Kill` followed by a `Set` at
        /// its key, and a later write under the key follows both.
        #[tokio::test]
        async fn kill_then_set_at_one_key() {
            let bt = BTreeBuilder::default().build().unwrap();
            let empty = bt.create_tree().await.unwrap();
            let r = futures::stream::iter([
                (key![1], value!("a")),
                (key![1, 2], value!("b")),
                (key![1, 3], value!("c")),
                (key![2], value!("d")),
            ])
            .fold(empty, |r, (k, v)| {
                let bt = &bt;
                async move { bt.set_at(r, &k, v).await.unwrap() }
            })
            .await;

            let ops = [
                (key![1], Op::Kill),
                (key![1], Op::Set(value!("new"))),
                (key![1, 4], Op::Set(value!("x"))),
            ];
            let mut ctx = ApplyCtx::default();
            let n = bt.apply(Some(r), ops, &mut ctx).await.unwrap().unwrap();
            ctx.finish(&bt).await.unwrap();

            let got = |k: Key| {
                let bt = &bt;
                async move { bt.get_at(n, &k).await.unwrap() }
            };
            assert_eq!(got(key![1]).await, Some(value!("new")));
            assert_eq!(got(key![1, 2]).await, None);
            assert_eq!(got(key![1, 3]).await, None);
            assert_eq!(got(key![1, 4]).await, Some(value!("x")));
            assert_eq!(got(key![2]).await, Some(value!("d")));
            assert_valid(&bt, n, "kill then set at one key").await;
        }

        /// A `KillSet` whose kill empties the tree, which a transaction
        /// writes whenever everything a global holds sits under the key it
        /// kills: the set starts a leaf of its own, and the page of the root
        /// the kill collapsed is not handed to it, since only `finish` frees
        /// that one.
        #[tokio::test]
        async fn kill_empties_the_tree_then_sets() {
            let bt = BTreeBuilder::default().build().unwrap();
            let empty = bt.create_tree().await.unwrap();
            let r = futures::stream::iter([key![1], key![1, 2], key![1, 3]])
                .fold(empty, |r, k| {
                    let bt = &bt;
                    async move {
                        bt.set_at(r, &k, value!("old")).await.unwrap()
                    }
                })
                .await;

            let ops = [(key![1], Op::Kill), (key![1], Op::Set(value!("new")))];
            let mut ctx = ApplyCtx::default();
            let n = bt.apply(Some(r), ops, &mut ctx).await.unwrap().unwrap();
            // The one discarded node is the copy of the root the kill
            // collapsed, so the tree did empty, and the leaf the set started
            // is not that copy's page
            assert_eq!(ctx.freed.len(), 1);
            assert!(!ctx.freed.contains(&n));
            assert_eq!(ctx.retired, vec![Garbage::Node(r)]);
            ctx.finish(&bt).await.unwrap();

            assert_eq!(
                bt.get_at(n, &key![1]).await.unwrap(),
                Some(value!("new"))
            );
            assert_eq!(bt.get_at(n, &key![1, 2]).await.unwrap(), None);
            assert_eq!(bt.get_at(n, &key![1, 3]).await.unwrap(), None);
            assert_valid(&bt, n, "kill that empties the tree, then a set")
                .await;

            // The root the apply started from keeps its contents
            let old = bt.get_at(r, &key![1, 2]).await.unwrap();
            assert_eq!(old, Some(value!("old")));
        }

        #[tokio::test]
        async fn killing_every_key_empties_the_tree() {
            let bt = BTreeBuilder::default().build().unwrap();
            let r = tree(&bt, 30).await;

            let ops: Vec<_> = (0..30).map(|i| (key![i], Op::Kill)).collect();
            let mut ctx = ApplyCtx::default();
            let n = bt.apply(Some(r), ops, &mut ctx).await.unwrap();
            ctx.finish(&bt).await.unwrap();

            assert_eq!(n, None);
        }

        /// `abort` frees the pages of the nodes the apply owns and of the
        /// ones it discarded, frees nothing it retired, and puts nothing in
        /// the node cache.
        #[tokio::test]
        async fn abort_frees_every_page_the_apply_allocated() {
            let dir = tempfile::tempdir().unwrap();
            let disk = Arc::new(
                engine::Disk::create(
                    dir.path(),
                    engine::StorageConfig::default(),
                    3,
                    None,
                )
                .await
                .unwrap(),
            );
            let bt = BTreeBuilder::default()
                .storage(Arc::clone(&disk))
                .build()
                .unwrap();
            let r = tree(&bt, 30).await;
            let before = disk.metadata().await.allocated_pages;

            // Shadow the root, create a node, and discard another one
            let mut ctx = ApplyCtx::default();
            let copy = ctx.own_root(&bt, r).await.unwrap();
            let made = ctx.create(&bt, Node::new_leaf()).await.unwrap();
            let gone = ctx.create(&bt, Node::new_leaf()).await.unwrap();
            ctx.retire_subtrees(smallvec![gone]);
            assert_eq!(ctx.retired, vec![Garbage::Node(r)]);
            assert_eq!(ctx.freed, vec![gone]);

            ctx.abort(&bt).await;

            assert_eq!(disk.metadata().await.allocated_pages, before);
            [copy, made, gone]
                .iter()
                .for_each(|&id| assert!(bt.nodes.get(id).is_none()));

            // The retired root is still allocated and reads as before
            assert_eq!(bt.get_at(r, &key![7]).await.unwrap(), Some(value!(7)));
        }

        /// An apply that replaces, kills and inserts, splitting and merging
        /// on the way, leaves the root it started from reading exactly what
        /// it read before, while the new root reads the result.
        #[tokio::test]
        async fn old_root_keeps_its_contents() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let r = tree(&bt, 40).await;
            let old = entries(&bt, r).await;

            let ops: Vec<_> = [
                (key![1], Op::Set(value!("new"))),
                (key![5], Op::Kill),
                (key![7, 1], Op::Set(value!("x"))),
            ]
            .into_iter()
            .chain((10..30).map(|i| (key![i], Op::Kill)))
            .chain((100..120).map(|i| (key![i], Op::Set(value!(i)))))
            .collect();
            let mut want: BTreeMap<Key, Value> = old.iter().cloned().collect();
            ops.iter().for_each(|(k, op)| match op {
                Op::Set(v) => {
                    want.insert(k.clone(), v.clone());
                }
                Op::Kill => want.retain(|w, _| !w.starts_with(k)),
            });

            let mut ctx = ApplyCtx::default();
            let n = bt.apply(Some(r), ops, &mut ctx).await.unwrap().unwrap();

            // However many of the operations changed a node, it was copied
            // once: a second copy would shadow the original again and retire
            // it a second time
            let gone: HashSet<&Garbage> = ctx.retired.iter().collect();
            assert_eq!(gone.len(), ctx.retired.len());
            ctx.finish(&bt).await.unwrap();

            assert_eq!(entries(&bt, r).await, old);
            assert_eq!(bt.get_at(r, &key![1]).await.unwrap(), Some(value!(1)));
            assert_eq!(
                bt.get_at(n, &key![1]).await.unwrap(),
                Some(value!("new"))
            );
            assert_eq!(
                entries(&bt, n).await,
                want.into_iter().collect::<Vec<_>>()
            );
            assert_valid(&bt, r, "the root the apply started from").await;
            assert_valid(&bt, n, "the root the apply returned").await;
        }

        /// `1000` sets into one leaf copy that leaf and its parent once
        /// each, not once per set, and the leaf's sibling is shared.
        #[tokio::test]
        async fn thousand_keys_into_one_leaf_copy_its_path_once() {
            // A leaf of a tree of minimum degree `1000` holds up to `1999`
            // keys, so the left leaf of the two that `2000` keys split into
            // takes `1000` more without splitting
            let bt = BTreeBuilder::default().min_degree(1000).build().unwrap();
            let mut ctx = ApplyCtx::default();
            let init = (0..2000).map(|i| (key![i], Op::Set(value!(i))));
            let r = bt.apply(None, init, &mut ctx).await.unwrap().unwrap();
            ctx.finish(&bt).await.unwrap();

            let top = bt.load_node(r).await.unwrap();
            assert_eq!(top.children.len(), 2);
            let leaf = top.children.first().copied().unwrap();
            assert!(bt.load_node(leaf).await.unwrap().is_leaf);

            // Every `[0, j]` sorts between `[0]` and `[1]`, in the left leaf
            let ops = (0..1000).map(|j| (key![0, j], Op::Set(value!(j))));
            let at = u64::from(bt.allocator.peek_next().await);
            let mut ctx = ApplyCtx::default();
            let n = bt.apply(Some(r), ops, &mut ctx).await.unwrap().unwrap();

            let allocs = u64::from(bt.allocator.peek_next().await) - at;
            assert_eq!(allocs, 2);
            assert_eq!(ctx.owned.len(), 2);
            assert_eq!(
                ctx.retired,
                vec![Garbage::Node(r), Garbage::Node(leaf)]
            );
            assert!(ctx.freed.is_empty());
            ctx.finish(&bt).await.unwrap();

            let new = bt.load_node(n).await.unwrap();
            let copy = new.children.first().copied().unwrap();
            assert_ne!(copy, leaf);
            assert_eq!(bt.load_node(copy).await.unwrap().keys.len(), 1999);
            assert_eq!(new.children.get(1), top.children.get(1));
        }

        /// A set replaces only the nodes on its path, each with its copy;
        /// every other node of the old tree is shared under the new root
        /// with the `NodeId` it had.
        #[tokio::test]
        async fn untouched_subtrees_keep_their_node_ids() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let r = tree(&bt, 200).await;

            let mut depth = 1;
            let mut id = r;
            while let Some(c) =
                bt.load_node(id).await.unwrap().children.first().copied()
            {
                id = c;
                depth += 1;
            }
            assert!(depth > 2);

            let ops = [(key![150, 1], Op::Set(value!("x")))];
            let mut ctx = ApplyCtx::default();
            let n = bt.apply(Some(r), ops, &mut ctx).await.unwrap().unwrap();
            let owned: HashSet<NodeId> = ctx.owned.keys().copied().collect();
            let retired: HashSet<NodeId> = ctx
                .retired
                .iter()
                .map(|g| match g {
                    Garbage::Node(id) => *id,
                    Garbage::Subtree(id) => panic!("a set retired {id:?}"),
                })
                .collect();
            ctx.finish(&bt).await.unwrap();

            let (old, new) = (reachable(&bt, r).await, reachable(&bt, n).await);
            assert_eq!(retired.len(), depth);
            assert_eq!(
                old.difference(&new).copied().collect::<HashSet<_>>(),
                retired
            );
            assert_eq!(
                new.difference(&old).copied().collect::<HashSet<_>>(),
                owned
            );
        }

        /// The nodes an apply owns stay out of the node cache while it
        /// runs, and all of them enter it as dirty nodes when it finishes.
        #[tokio::test]
        async fn owned_nodes_enter_the_cache_when_the_apply_finishes() {
            let dir = tempfile::tempdir().unwrap();
            let disk = Arc::new(
                engine::Disk::create(
                    dir.path(),
                    engine::StorageConfig::default(),
                    2,
                    None,
                )
                .await
                .unwrap(),
            );
            let bt = BTreeBuilder::default()
                .min_degree(2)
                .storage(Arc::clone(&disk))
                .build()
                .unwrap();
            let r = tree(&bt, 30).await;

            let ops = iter::once((key![3], Op::Set(value!("new"))))
                .chain((100..120).map(|i| (key![i], Op::Set(value!(i)))));
            let mut ctx = ApplyCtx::default();
            bt.apply(Some(r), ops, &mut ctx).await.unwrap();

            let owned: Vec<NodeId> = ctx.owned.keys().copied().collect();
            assert!(owned.len() > 1);
            owned
                .iter()
                .for_each(|&id| assert!(bt.nodes.get(id).is_none()));
            let dirty = disk.metadata().await.dirty_pages;

            ctx.finish(&bt).await.unwrap();

            owned
                .iter()
                .for_each(|&id| assert!(bt.nodes.get(id).is_some()));
            assert_eq!(disk.metadata().await.dirty_pages, dirty + owned.len());
        }

        /// The database runs out of pages partway through an apply that has
        /// shadowed nodes, created new ones and discarded copies of its own:
        /// the apply fails with that error, every page it allocated is free
        /// again, nothing it retired is, and the root it began from reads as
        /// before.
        #[tokio::test]
        async fn injected_failure_frees_what_the_apply_allocated() {
            let dir = tempfile::tempdir().unwrap();
            let max = 1000;
            let cfg = engine::StorageConfig {
                max_pages: Some(max),
                ..engine::StorageConfig::default()
            };
            let disk = Arc::new(
                engine::Disk::create(dir.path(), cfg, 2, None)
                    .await
                    .unwrap(),
            );
            let bt = BTreeBuilder::default()
                .min_degree(2)
                .storage(Arc::clone(&disk))
                .build()
                .unwrap();

            // A kill of `[1]` in this tree merges copies of its own away, as
            // `kill_frees_discarded_copies_and_retires_originals` shows
            let init = [key![0], key![2]]
                .into_iter()
                .chain((0..30).map(|i| key![1, i]))
                .map(|k| (k, Op::Set(value!(1))));
            let mut ctx = ApplyCtx::default();
            let r = bt.apply(None, init, &mut ctx).await.unwrap().unwrap();
            ctx.finish(&bt).await.unwrap();
            let old = entries(&bt, r).await;

            // The kill alone, to learn how many pages it takes; it shadows
            // and discards, and its `abort` gives every page back
            let base = disk.metadata().await.allocated_pages;
            let mut probe = ApplyCtx::default();
            bt.apply(Some(r), [(key![1], Op::Kill)], &mut probe)
                .await
                .unwrap();
            assert!(!probe.owned.is_empty());
            assert!(!probe.freed.is_empty());
            let killed = disk.metadata().await.allocated_pages - base;
            probe.abort(&bt).await;
            assert_eq!(disk.metadata().await.allocated_pages, base);

            // Leave the kill enough pages, and the sets after it too few
            let spare = killed + 20;
            futures::stream::iter(0..max - spare - base)
                .for_each(|_| async {
                    disk.allocate().await.unwrap();
                })
                .await;
            let before = disk.metadata().await.allocated_pages;
            assert_eq!(before, max - spare);

            let pulled = Cell::new(0);
            let ops = iter::once((key![1], Op::Kill))
                .chain((0..500).map(|i| (key![3, i], Op::Set(value!(i)))))
                .inspect(|_| pulled.set(pulled.get() + 1));
            let mut ctx = ApplyCtx::default();
            let res = bt.apply(Some(r), ops, &mut ctx).await;

            assert!(
                matches!(res, Err(StorageError::MemoryLimitExceeded { .. })),
                "{res:?}"
            );
            // It failed on a set, after the kill and at least one set
            assert!(
                (3..=501).contains(&pulled.get()),
                "the apply pulled `{}` operations",
                pulled.get()
            );
            assert!(ctx.owned.is_empty());
            assert!(ctx.retired.is_empty());
            assert!(ctx.freed.is_empty());
            assert_eq!(disk.metadata().await.allocated_pages, before);
            assert_eq!(entries(&bt, r).await, old);

            // The free pages are the `spare` ones the apply allocated: none
            // holds a node of the old tree, so nothing it retired was freed,
            // and none of them reached the node cache
            let nodes = reachable(&bt, r).await;
            let got: Vec<NodeId> = futures::stream::iter(0..spare)
                .then(|_| async { disk.allocate().await.unwrap() })
                .collect()
                .await;
            got.iter().for_each(|id| {
                assert!(!nodes.contains(id), "{id:?}");
                assert!(bt.nodes.get(*id).is_none(), "{id:?}");
            });
            assert!(disk.allocate().await.is_err());
        }
    }

    #[cfg(test)]
    mod reclaim_tests {
        use super::*;

        /// A tree built by one apply, so that the node cache holds exactly
        /// its nodes, and a second apply that kills `[1]`, unlinking whole
        /// subtrees, and sets `[3]`, shadowing a path. Returns both roots
        /// and the second apply's garbage, which holds both kinds.
        async fn retired(bt: &BTree) -> (NodeId, NodeId, Vec<Garbage>) {
            let init = [key![0], key![2]]
                .into_iter()
                .chain((0..200).map(|i| key![1, i]))
                .map(|k| (k, Op::Set(value!(1))));
            let mut ctx = ApplyCtx::default();
            let r0 = bt.apply(None, init, &mut ctx).await.unwrap().unwrap();
            ctx.finish(bt).await.unwrap();

            let ops = [(key![1], Op::Kill), (key![3], Op::Set(value!(3)))];
            let mut ctx = ApplyCtx::default();
            let r1 = bt.apply(Some(r0), ops, &mut ctx).await.unwrap().unwrap();
            let g = ctx.finish(bt).await.unwrap();

            assert!(g.iter().any(|g| matches!(g, Garbage::Node(_))), "{g:?}");
            assert!(
                g.iter().any(|g| matches!(g, Garbage::Subtree(_))),
                "{g:?}"
            );
            (r0, r1, g)
        }

        /// Reclaiming the garbage of an apply removes from the node cache
        /// every node only the old root reaches, and nothing the new root
        /// reaches.
        #[tokio::test]
        async fn reclaim_removes_exactly_the_garbage_from_the_cache() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let (r0, r1, g) = retired(&bt).await;
            let new = reachable(&bt, r1).await;
            let old = reachable(&bt, r0).await;
            let want = entries(&bt, r1).await;

            futures::stream::iter(g)
                .for_each(|g| bt.reclaim(g).map(Result::unwrap))
                .await;

            old.difference(&new).for_each(|id| {
                assert!(bt.nodes.get(*id).is_none(), "{id:?}");
            });
            assert_eq!(bt.node_count(), new.len());
            assert_eq!(entries(&bt, r1).await, want);
            assert_valid(&bt, r1, "after reclaiming").await;
        }

        /// On disk, reclaiming frees the page of every node only the old
        /// root reaches, including nodes of an unlinked subtree that the
        /// cache no longer holds, which the walk loads from disk.
        #[tokio::test]
        async fn reclaim_frees_pages_and_loads_evicted_nodes() {
            let dir = tempfile::tempdir().unwrap();
            let disk = Arc::new(
                engine::Disk::create(
                    dir.path(),
                    engine::StorageConfig::default(),
                    2,
                    None,
                )
                .await
                .unwrap(),
            );
            let bt = BTreeBuilder::default()
                .min_degree(2)
                .storage(Arc::clone(&disk))
                .build()
                .unwrap();
            let (r0, r1, g) = retired(&bt).await;
            let new = reachable(&bt, r1).await;
            let gone: HashSet<NodeId> =
                reachable(&bt, r0).await.difference(&new).copied().collect();

            // Write every node, then drop from the cache every node beneath
            // the unlinked subtrees' roots
            disk.flush_with_resolver(|id| bt.resolve_node(id))
                .await
                .unwrap();
            let subtrees: Vec<NodeId> = g
                .iter()
                .filter_map(|g| match g {
                    Garbage::Subtree(id) => Some(*id),
                    Garbage::Node(_) => None,
                })
                .collect();
            let below: HashSet<NodeId> = futures::stream::iter(&subtrees)
                .then(|&id| reachable(&bt, id))
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .flatten()
                .filter(|id| !subtrees.contains(id))
                .collect();
            assert!(!below.is_empty());
            below.iter().for_each(|&id| {
                bt.nodes.remove(id);
            });

            let before = disk.metadata().await.allocated_pages;
            futures::stream::iter(g)
                .for_each(|g| bt.reclaim(g).map(Result::unwrap))
                .await;

            assert_eq!(
                disk.metadata().await.allocated_pages,
                before - u64::try_from(gone.len()).unwrap()
            );
            gone.iter().for_each(|id| {
                assert!(bt.nodes.get(*id).is_none(), "{id:?}");
            });
            assert_eq!(bt.node_count(), new.len());
            assert_valid(&bt, r1, "after reclaiming").await;
        }
    }

    #[cfg(test)]
    mod kill_at_tests {
        use super::*;

        async fn dump_tree(bt: &BTree, nid: NodeId, depth: usize) {
            let pad = "  ".repeat(depth);
            let node = bt.load_node(nid).await.unwrap();
            eprintln!(
                "{}{:?} leaf={} keys={:?}",
                pad, nid, node.is_leaf, node.keys
            );
            if !node.is_leaf {
                let ch: Vec<_> = node.children.iter().copied().collect();
                drop(node);
                futures::stream::iter(ch)
                    .fold((), |(), c| async move {
                        Box::pin(dump_tree(bt, c, depth + 1)).await;
                    })
                    .await;
            }
        }

        #[tokio::test]
        async fn kill_frees_discarded_copies_and_retires_originals() {
            let btree = BTreeBuilder::default().min_degree(2).build().unwrap();
            let keys: Vec<Key> = [key![0], key![2]]
                .into_iter()
                .chain((0..30).map(|i| key![1, i]))
                .collect();
            let root = futures::stream::iter(&keys)
                .fold(btree.create_tree().await.unwrap(), |r, k| {
                    let bt = &btree;
                    async move { bt.set_at(r, k, value!(1)).await.unwrap() }
                })
                .await;

            // The kill owns both boundary children wherever its range spans
            // a separator, and merges the right copy away
            let mut ctx = ApplyCtx::default();
            let r = ctx.own_root(&btree, root).await.unwrap();
            assert!(
                btree
                    .remove_prefix_range(&mut ctx, r, &key![1])
                    .await
                    .unwrap()
            );
            let new_root =
                btree.shrink_root_chain(&mut ctx, r).await.unwrap().unwrap();

            // Copies merged away are freed, not retired, and leave the
            // apply; what is retired are their published originals, which
            // the old root still reads
            assert!(!ctx.freed.is_empty());
            ctx.freed.iter().for_each(|id| {
                assert!(!ctx.owned.contains_key(id));
                assert!(!ctx.retired.contains(&Garbage::Node(*id)));
                assert!(!ctx.retired.contains(&Garbage::Subtree(*id)));
            });
            assert!(ctx.retired.contains(&Garbage::Node(root)));

            let freed = ctx.freed.clone();
            ctx.finish(&btree).await.unwrap();

            freed
                .iter()
                .for_each(|&id| assert!(btree.nodes.get(id).is_none()));
            assert_valid(&btree, new_root, "after kill").await;
            futures::stream::iter(&keys)
                .for_each(|k| {
                    let bt = &btree;
                    async move {
                        let old = bt.get_at(root, k).await.unwrap();
                        let new = bt.get_at(new_root, k).await.unwrap();
                        assert_eq!(old, Some(value!(1)), "{k:?}");
                        assert_eq!(
                            new.is_some(),
                            !k.starts_with(&key![1]),
                            "{k:?}"
                        );
                    }
                })
                .await;
        }

        #[tokio::test]
        async fn kill_single_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![1], value!(1)).await.unwrap();

            let result = btree.kill_at(root, &key![1]).await.unwrap();

            // Tree might be empty now
            match result {
                Some(r) => {
                    assert!(
                        btree
                            .search_from_node(r, &key![1])
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                None => {
                    // Tree is empty, which is valid
                }
            }
        }

        #[tokio::test]
        async fn kill_with_descendants() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Create: [1], [1,2], [1,2,3]
            let root = btree.set_at(root, &key![1], value!(1)).await.unwrap();
            let root =
                btree.set_at(root, &key![1, 2], value!(12)).await.unwrap();
            let root = btree
                .set_at(root, &key![1, 2, 3], value!(123))
                .await
                .unwrap();

            // Kill [1] should remove [1], [1,2], and [1,2,3]
            let result = btree.kill_at(root, &key![1]).await.unwrap();

            match result {
                Some(r) => {
                    assert!(
                        btree
                            .search_from_node(r, &key![1])
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        btree
                            .search_from_node(r, &key![1, 2])
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        btree
                            .search_from_node(r, &key![1, 2, 3])
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                None => {
                    // Tree is empty
                }
            }
        }

        #[tokio::test]
        async fn kill_nonexistent_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![1], value!(1)).await.unwrap();

            // Kill nonexistent key should not affect existing data
            let result = btree.kill_at(root, &key![999]).await.unwrap();

            assert!(result.is_some());
            let r = result.unwrap();
            assert!(
                btree.search_from_node(r, &key![1]).await.unwrap().is_some()
            );
        }

        /// Helper: sequential bulk insert via `try_fold`.
        async fn bulk_insert(
            bt: &BTree,
            root: NodeId,
            keys: impl IntoIterator<Item = (rumps_types::Key, Value)>,
        ) -> NodeId {
            futures::stream::iter(keys.into_iter().map(Ok::<_, StorageError>))
                .try_fold(
                    root,
                    |r, (k, v)| async move { bt.set_at(r, &k, v).await },
                )
                .await
                .unwrap()
        }

        /// Helper: assert a list of keys are absent.
        async fn assert_all_gone(
            bt: &BTree,
            root: NodeId,
            keys: impl IntoIterator<Item = rumps_types::Key>,
        ) {
            futures::stream::iter(keys)
                .fold((), |(), k| async move {
                    assert!(
                        bt.search_from_node(root, &k).await.unwrap().is_none(),
                        "{:?} should be gone",
                        k,
                    );
                })
                .await;
        }

        /// Helper: assert a list of keys are present.
        async fn assert_all_present(
            bt: &BTree,
            root: NodeId,
            keys: impl IntoIterator<Item = rumps_types::Key>,
        ) {
            futures::stream::iter(keys)
                .fold((), |(), k| async move {
                    assert!(
                        bt.search_from_node(root, &k).await.unwrap().is_some(),
                        "{:?} should be present",
                        k,
                    );
                })
                .await;
        }

        #[tokio::test]
        async fn kill_small_with_neighbors() {
            let btree = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let r = bulk_insert(
                &btree,
                root,
                (0..10i64).map(|i| (key![1, i], value!(i))),
            )
            .await;
            let r = btree.set_at(r, &key![0], value!("before")).await.unwrap();
            let r = btree.set_at(r, &key![2], value!("after")).await.unwrap();

            eprintln!("=== BEFORE KILL ===");
            dump_tree(&btree, r, 0).await;

            let result = btree.kill_at(r, &key![1]).await.unwrap();

            match result {
                Some(r2) => {
                    eprintln!("=== AFTER KILL ===");
                    dump_tree(&btree, r2, 0).await;
                    let has0 = btree
                        .search_from_node(r2, &key![0])
                        .await
                        .unwrap()
                        .is_some();
                    let has2 = btree
                        .search_from_node(r2, &key![2])
                        .await
                        .unwrap()
                        .is_some();
                    assert!(has0, "key![0] should survive");
                    assert!(has2, "key![2] should survive");
                }
                None => panic!("tree should not be empty"),
            }
        }

        /// Exercises interior-subtree wholesale deletion: enough keys to
        /// force splits (tree height > 1), then kill a prefix that spans
        /// entire interior B-tree subtrees.
        #[tokio::test]
        async fn kill_large_subtree() {
            let btree = BTreeBuilder::default().min_degree(3).build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let r = bulk_insert(
                &btree,
                root,
                (0..50).map(|i| (key![1, i], value!(i))),
            )
            .await;
            let r = btree.set_at(r, &key![0], value!("before")).await.unwrap();
            let r = btree.set_at(r, &key![2], value!("after")).await.unwrap();

            let result = btree.kill_at(r, &key![1]).await.unwrap();
            let r = result.unwrap();

            assert_all_gone(&btree, r, (0..50).map(|i| key![1, i])).await;
            assert_all_present(&btree, r, [key![0], key![2]]).await;
        }

        /// Kill the only prefix, leaving the tree empty.
        #[tokio::test]
        async fn kill_entire_tree() {
            let btree = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let r = bulk_insert(
                &btree,
                root,
                (0..20).map(|i| (key![1, i], value!(i))),
            )
            .await;
            let r = btree.set_at(r, &key![1], value!("root")).await.unwrap();

            let result = btree.kill_at(r, &key![1]).await.unwrap();
            assert!(result.is_none(), "tree should be empty");
        }

        /// Kill a middle prefix, keeping keys on both sides.
        /// Exercises the boundary-merge overflow path (both boundary
        /// children may remain full when the prefix sits in separators).
        #[tokio::test]
        async fn kill_middle_prefix_keeps_neighbors() {
            let btree = BTreeBuilder::default().min_degree(3).build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let r = bulk_insert(
                &btree,
                root,
                (0..3i64).flat_map(|g| {
                    (0..20i64).map(move |i| (key![g, i], value!(g * 100 + i)))
                }),
            )
            .await;

            let result = btree.kill_at(r, &key![1]).await.unwrap();
            let r = result.unwrap();

            assert_all_gone(&btree, r, (0..20i64).map(|i| key![1, i])).await;
            assert_all_present(
                &btree,
                r,
                [0i64, 2]
                    .iter()
                    .flat_map(|&g| (0..20i64).map(move |i| key![g, i])),
            )
            .await;
        }

        /// Deeply nested descendants (`[1], [1,1], [1,1,1], ...`)
        /// to exercise multiple tree levels of boundary-only removal.
        #[tokio::test]
        async fn kill_deep_chain() {
            let btree = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let depth = 15usize;
            let mk = |d: usize| {
                rumps_types::Key::from(
                    (0..d)
                        .map(|_| rumps_types::Subscript::from(1))
                        .collect::<Vec<_>>(),
                )
            };

            let r = bulk_insert(
                &btree,
                root,
                (1..=depth).map(|d| (mk(d), value!(d as i64))),
            )
            .await;
            let r = btree.set_at(r, &key![2], value!("other")).await.unwrap();

            let result = btree.kill_at(r, &key![1]).await.unwrap();
            let r = result.unwrap();

            assert_all_gone(&btree, r, (1..=depth).map(mk)).await;
            assert_all_present(&btree, r, [key![2]]).await;
        }

        /// Killing every key of an internal node's subtree used to merge its
        /// two emptied boundary leaves into one empty leaf under a keyless
        /// node; rebalancing that node at its parent left the empty leaf in
        /// place, so `query` from the start found nothing
        #[tokio::test]
        async fn kill_leaves_no_empty_leaf() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = bt.create_tree().await.unwrap();

            let r = bulk_insert(
                &bt,
                root,
                (0..3i64)
                    .map(|i| key![0, i])
                    .chain((0..6i64).map(|i| key![1, i]))
                    .map(|k| (k, value!(1))),
            )
            .await;
            let r = bt.kill_at(r, &key![0]).await.unwrap().unwrap();

            assert_valid(&bt, r, "killing `{0}` of `{0,0}..{1,5}`").await;
            assert_eq!(bt.query_at(r, None).await.unwrap(), Some(key![1, 0]));
            let want: Vec<Key> = (0..6i64).map(|i| key![1, i]).collect();
            let fwd: Vec<Key> = bt
                .entries_at((), r, Scan::forward(..), None)
                .map_ok(|(k, _)| k)
                .try_collect()
                .await
                .unwrap();
            let rev: Vec<Key> = bt
                .entries_at((), r, Scan::reverse(..), None)
                .map_ok(|(k, _)| k)
                .try_collect()
                .await
                .unwrap();
            assert_eq!(fwd, want);
            assert_eq!(rev, want.into_iter().rev().collect::<Vec<_>>());
        }

        /// Every kill of a whole first, middle or last group of keys from
        /// small trees of every shape that three groups of `1` to `29` and
        /// `1` to `11` keys build, at `min_degree` `2` and `3`, leaves a
        /// valid tree holding exactly the other groups
        #[tokio::test]
        async fn kill_keeps_invariants() {
            let cases = [2usize, 3].into_iter().flat_map(|t| {
                (1..30i64).flat_map(move |n| {
                    (1..12i64)
                        .flat_map(move |m| (0..3i64).map(move |g| (t, n, m, g)))
                })
            });

            futures::stream::iter(cases)
                .for_each(|(t, n, m, g)| async move {
                    let bt =
                        BTreeBuilder::default().min_degree(t).build().unwrap();
                    let root = bt.create_tree().await.unwrap();
                    let all: Vec<Key> = [n, m, m]
                        .into_iter()
                        .zip(0i64..)
                        .flat_map(|(len, h)| (0..len).map(move |i| key![h, i]))
                        .collect();

                    let r = bulk_insert(
                        &bt,
                        root,
                        all.iter().map(|k| (k.clone(), value!(1))),
                    )
                    .await;
                    let r = bt.kill_at(r, &key![g]).await.unwrap();
                    let r = r.unwrap();

                    let at = format!("`{t}`, `{n}`, `{m}`, killing `{g}`");
                    assert_valid(&bt, r, &at).await;
                    let want: Vec<Key> = all
                        .into_iter()
                        .filter(|k| !k.starts_with(&key![g]))
                        .collect();
                    let got: Vec<Key> = bt
                        .entries_at((), r, Scan::reverse(..), None)
                        .map_ok(|(k, _)| k)
                        .try_collect()
                        .await
                        .unwrap();
                    assert_eq!(
                        got,
                        want.iter().rev().cloned().collect::<Vec<_>>(),
                        "{at}"
                    );
                    assert_eq!(
                        bt.query_at(r, None).await.unwrap().as_ref(),
                        want.first(),
                        "{at}"
                    );
                })
                .await;
        }
    }

    #[cfg(test)]
    mod data_at_tests {
        use rumps_types::DataStatus;

        use super::*;

        #[tokio::test]
        async fn no_data() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let status = btree.data_at(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::NoData);
        }

        #[tokio::test]
        async fn has_value_only() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![1], value!(1)).await.unwrap();

            let status = btree.data_at(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::HasValue);
        }

        #[tokio::test]
        async fn has_descendants_only() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Create child; the parent has descendants but no value
            let root =
                btree.set_at(root, &key![1, 2], value!(12)).await.unwrap();

            let status = btree.data_at(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::HasDescendants);
        }

        #[tokio::test]
        async fn has_both() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Create child first
            let root =
                btree.set_at(root, &key![1, 2], value!(12)).await.unwrap();

            // Set value on parent
            let root = btree.set_at(root, &key![1], value!(1)).await.unwrap();

            let status = btree.data_at(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::Both);
        }

        /// A key whose successor exists but does not start with it has no
        /// descendants, so the successor read cannot just test for one.
        #[tokio::test]
        async fn successor_that_is_not_a_descendant() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![1], value!("a")).await.unwrap();
            let root =
                btree.set_at(root, &key![2, 5], value!("b")).await.unwrap();

            assert_eq!(
                btree.data_at(root, &key![1]).await.unwrap(),
                DataStatus::HasValue
            );
            // The same read reports the descendant of `[2]`
            assert_eq!(
                btree.data_at(root, &key![2]).await.unwrap(),
                DataStatus::HasDescendants
            );
            assert_eq!(
                btree.data_at(root, &key![3]).await.unwrap(),
                DataStatus::NoData
            );
        }
    }

    #[cfg(test)]
    mod query_at_tests {
        use super::*;

        #[tokio::test]
        async fn empty_tree() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let result = btree.query_at(root, None).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn first_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![10], value!(10)).await.unwrap();
            let root = btree.set_at(root, &key![20], value!(20)).await.unwrap();

            let result = btree.query_at(root, None).await.unwrap();
            assert_eq!(result, Some(key![10]));
        }

        #[tokio::test]
        async fn successor() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![10], value!(10)).await.unwrap();
            let root = btree.set_at(root, &key![20], value!(20)).await.unwrap();
            let root = btree.set_at(root, &key![30], value!(30)).await.unwrap();

            let result = btree.query_at(root, Some(&key![10])).await.unwrap();
            assert_eq!(result, Some(key![20]));

            let result = btree.query_at(root, Some(&key![20])).await.unwrap();
            assert_eq!(result, Some(key![30]));
        }

        #[tokio::test]
        async fn end_of_iteration() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree.set_at(root, &key![10], value!(10)).await.unwrap();

            let result = btree.query_at(root, Some(&key![10])).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn iterate_all() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap());
            let root = btree.create_tree().await.unwrap();

            let keys = [5i64, 15, 25, 35, 45];
            let r =
                futures::stream::iter(keys.iter())
                    .fold(root, |acc, &i| {
                        let bt = Arc::clone(&btree);
                        async move {
                            bt.set_at(acc, &key![i], value!(i)).await.unwrap()
                        }
                    })
                    .await;

            // Iterate and collect all keys
            let mut collected = Vec::new();
            let mut cursor = None;

            // Manual iteration since we can't use while loop
            let result = btree.query_at(r, cursor.as_ref()).await.unwrap();
            if let Some(k) = result {
                collected.push(k.clone());
                cursor = Some(k);
            }

            // Continue iteration
            let keys_found = futures::stream::iter(0..10)
                .fold((cursor, collected), |(cur, mut acc), _| {
                    let bt = Arc::clone(&btree);
                    async move {
                        match cur {
                            None => (None, acc),
                            Some(ref c) => {
                                match bt.query_at(r, Some(c)).await.unwrap() {
                                    None => (None, acc),
                                    Some(k) => {
                                        acc.push(k.clone());
                                        (Some(k), acc)
                                    }
                                }
                            }
                        }
                    }
                })
                .await
                .1;

            assert_eq!(keys_found.len(), 5);
            assert_eq!(keys_found[0], key![5]);
            assert_eq!(keys_found[4], key![45]);
        }

        #[tokio::test]
        async fn skips_keys_without_value() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Insert nested keys; `[1]` and `[2]` only have descendants
            let root = btree
                .set_at(root, &key![1, "age"], value!(30))
                .await
                .unwrap();
            let root = btree
                .set_at(root, &key![1, "name"], value!("Alice"))
                .await
                .unwrap();
            let root = btree
                .set_at(root, &key![2, "name"], value!("Bob"))
                .await
                .unwrap();

            // `[2]` only has descendants, so it has no entry
            assert!(
                btree
                    .search_from_node(root, &key![2])
                    .await
                    .unwrap()
                    .is_none()
            );

            // query_at returns [2, "name"]
            let result =
                btree.query_at(root, Some(&key![1, "name"])).await.unwrap();
            assert_eq!(result, Some(key![2, "name"]));
        }

        #[tokio::test]
        async fn first_key_skips_keys_without_value() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Insert only nested keys, so `[1]` has no value
            let root = btree
                .set_at(root, &key![1, "data"], value!("value"))
                .await
                .unwrap();

            // `[1]` only has descendants, so it has no entry
            assert!(
                btree
                    .search_from_node(root, &key![1])
                    .await
                    .unwrap()
                    .is_none()
            );

            // query_at(None) returns [1, "data"]
            let result = btree.query_at(root, None).await.unwrap();
            assert_eq!(result, Some(key![1, "data"]));
        }

        #[tokio::test]
        async fn skips_multiple_keys_without_value() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Deep nesting: `[1]`, `[1, 2]` and `[1, 2, 3]` have no value
            let root = btree
                .set_at(root, &key![1, 2, 3, "leaf"], value!("deep"))
                .await
                .unwrap();

            // query_at(None) returns the only key with a value
            let result = btree.query_at(root, None).await.unwrap();
            assert_eq!(result, Some(key![1, 2, 3, "leaf"]));
        }
    }

    #[cfg(test)]
    mod order_at_tests {
        use rumps_types::Subscript;

        use super::*;

        #[tokio::test]
        async fn empty_tree() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let result = btree.order_at(root, &key![], None).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn first_subscript_at_root() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root =
                btree.set_at(root, &key![1, "A"], value!(1)).await.unwrap();
            let root =
                btree.set_at(root, &key![2, "B"], value!(2)).await.unwrap();

            let result = btree.order_at(root, &key![], None).await.unwrap();
            assert_eq!(result, Some(Subscript::from(1)));
        }

        #[tokio::test]
        async fn next_subscript_at_root() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root =
                btree.set_at(root, &key![1, "A"], value!(1)).await.unwrap();
            let root =
                btree.set_at(root, &key![2, "B"], value!(2)).await.unwrap();

            let result = btree
                .order_at(root, &key![], Some(&Subscript::from(1)))
                .await
                .unwrap();
            assert_eq!(result, Some(Subscript::from(2)));
        }

        #[tokio::test]
        async fn subscript_at_nested_level() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root =
                btree.set_at(root, &key![1, "A"], value!(1)).await.unwrap();
            let root =
                btree.set_at(root, &key![1, "B"], value!(2)).await.unwrap();
            let root =
                btree.set_at(root, &key![2, "C"], value!(3)).await.unwrap();

            // First subscript under [1]
            let result = btree.order_at(root, &key![1], None).await.unwrap();
            assert_eq!(result, Some(Subscript::from("A")));

            // Next subscript under [1] after "A"
            let result = btree
                .order_at(root, &key![1], Some(&Subscript::from("A")))
                .await
                .unwrap();
            assert_eq!(result, Some(Subscript::from("B")));

            // No more subscripts under [1] after "B"
            let result = btree
                .order_at(root, &key![1], Some(&Subscript::from("B")))
                .await
                .unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn no_subscripts_at_nonexistent_prefix() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root =
                btree.set_at(root, &key![1, "A"], value!(1)).await.unwrap();

            // No keys under [2]
            let result = btree.order_at(root, &key![2], None).await.unwrap();
            assert!(result.is_none());
        }
    }

    #[cfg(test)]
    mod entries_at_tests {
        use super::*;

        #[tokio::test]
        async fn empty_tree() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let results: Vec<Value> = btree
                .entries_at((), root, Scan::from(None), None)
                .map_ok(|(_, v)| v)
                .try_collect()
                .await
                .unwrap();

            assert!(results.is_empty());
        }

        #[tokio::test]
        async fn collect_all() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap());
            let root = btree.create_tree().await.unwrap();

            let r =
                futures::stream::iter(1..=5i64)
                    .fold(root, |acc, i| {
                        let bt = Arc::clone(&btree);
                        async move {
                            bt.set_at(acc, &key![i], value!(i)).await.unwrap()
                        }
                    })
                    .await;

            let results: Vec<Value> = btree
                .entries_at((), r, Scan::from(None), None)
                .map_ok(|(_, v)| v)
                .try_collect()
                .await
                .unwrap();

            assert_eq!(results.len(), 5);
        }

        #[tokio::test]
        async fn filter_predicate() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap());
            let root = btree.create_tree().await.unwrap();

            let r =
                futures::stream::iter(1..=10i64)
                    .fold(root, |acc, i| {
                        let bt = Arc::clone(&btree);
                        async move {
                            bt.set_at(acc, &key![i], value!(i)).await.unwrap()
                        }
                    })
                    .await;

            // Only collect even numbers
            let results: Vec<i64> = btree
                .entries_at((), r, Scan::from(None), None)
                .try_filter_map(|(_, data)| {
                    let out = match data {
                        Value::Integer(i) if i % 2 == 0 => Some(i),
                        _ => None,
                    };
                    future::ready(Ok(out))
                })
                .try_collect()
                .await
                .unwrap();

            assert_eq!(results, vec![2, 4, 6, 8, 10]);
        }
    }

    #[tokio::test]
    async fn stress_many_keys() {
        let btree = Arc::new(BTreeBuilder::default().build().unwrap());
        let root = btree.create_tree().await.unwrap();

        let num_keys = 100i64;

        // Insert many keys
        let r = futures::stream::iter(0..num_keys)
            .fold(root, |acc, i| {
                let bt = Arc::clone(&btree);
                async move { bt.set_at(acc, &key![i], value!(i)).await.unwrap() }
            })
            .await;

        // Verify all keys
        futures::stream::iter(0..num_keys)
            .for_each(|i| {
                let bt = Arc::clone(&btree);
                async move {
                    let result =
                        bt.search_from_node(r, &key![i]).await.unwrap();
                    assert!(result.is_some(), "Key {} should exist", i);
                    assert_eq!(*result.unwrap(), value!(i));
                }
            })
            .await;

        #[cfg(feature = "debug")]
        {
            let stats = btree.stats().await;
            assert!(stats.splits > 0);
        }
    }

    #[tokio::test]
    async fn stress_nested_keys() {
        let btree = Arc::new(BTreeBuilder::default().build().unwrap());
        let root = btree.create_tree().await.unwrap();

        // Create deeply nested structure
        let r = futures::stream::iter(0..20i64)
            .fold(root, |acc, i| {
                let bt = Arc::clone(&btree);
                async move {
                    bt.set_at(acc, &key![i, i * 10, i * 100], value!(i))
                        .await
                        .unwrap()
                }
            })
            .await;

        // Verify nested keys
        futures::stream::iter(0..20i64)
            .for_each(|i| {
                let bt = Arc::clone(&btree);
                async move {
                    let result = bt
                        .search_from_node(r, &key![i, i * 10, i * 100])
                        .await
                        .unwrap();
                    assert!(result.is_some());
                }
            })
            .await;
    }

    #[tokio::test]
    async fn two_separate_trees() {
        let btree = BTreeBuilder::default().build().unwrap();

        let root1 = btree.create_tree().await.unwrap();
        let root2 = btree.create_tree().await.unwrap();

        // Insert into tree1
        let root1 = btree
            .set_at(root1, &key![1], value!("tree1"))
            .await
            .unwrap();

        // Insert into tree2
        let root2 = btree
            .set_at(root2, &key![1], value!("tree2"))
            .await
            .unwrap();

        // Each tree has its own data
        let val1 = btree
            .search_from_node(root1, &key![1])
            .await
            .unwrap()
            .unwrap();
        let val2 = btree
            .search_from_node(root2, &key![1])
            .await
            .unwrap()
            .unwrap();

        assert_eq!(*val1, value!("tree1"));
        assert_eq!(*val2, value!("tree2"));
    }

    #[cfg(test)]
    mod cursor_tests {
        use rumps_types::{Key, Subscript};

        use super::*;

        async fn build(bt: &BTree, vals: &[i64]) -> NodeId {
            let mut r = bt.create_tree().await.unwrap();
            let mut it = vals.iter();
            while let Some(&v) = it.next() {
                r = bt.set_at(r, &key![v], value!(v)).await.unwrap();
            }
            r
        }

        async fn collect_fwd(c: &mut Cursor<'_>) -> Vec<Key> {
            let mut out = Vec::new();
            while let Some((k, _)) = c.advance().await.unwrap() {
                out.push(k);
            }
            out
        }

        async fn collect_bwd(c: &mut Cursor<'_>) -> Vec<Key> {
            let mut out = Vec::new();
            while let Some((k, _)) = c.advance_back().await.unwrap() {
                out.push(k);
            }
            out
        }

        // empty tree

        #[tokio::test]
        async fn empty_tree_seek() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = bt.create_tree().await.unwrap();

            let mut c = Cursor::seek(&bt, root, Seek::Edge).await.unwrap();
            assert!(c.advance().await.unwrap().is_none());
        }

        #[tokio::test]
        async fn empty_tree_seek_back() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = bt.create_tree().await.unwrap();

            let mut c = Cursor::seek_back(&bt, root, Seek::Edge).await.unwrap();
            assert!(c.advance_back().await.unwrap().is_none());
        }

        // single-node tree

        #[tokio::test]
        async fn single_node_forward() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = build(&bt, &[3, 1, 2]).await;

            let mut c = Cursor::seek(&bt, root, Seek::Edge).await.unwrap();
            let keys = collect_fwd(&mut c).await;
            assert_eq!(keys, vec![key![1], key![2], key![3]]);
        }

        #[tokio::test]
        async fn single_node_backward() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = build(&bt, &[3, 1, 2]).await;

            let mut c = Cursor::seek_back(&bt, root, Seek::Edge).await.unwrap();
            let keys = collect_bwd(&mut c).await;
            assert_eq!(keys, vec![key![3], key![2], key![1]]);
        }

        // multi-level tree (min_degree=2 gives 3+ levels at 20 keys)

        #[tokio::test]
        async fn multi_level_forward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            let mut c = Cursor::seek(&bt, root, Seek::Edge).await.unwrap();
            let keys = collect_fwd(&mut c).await;
            let expected: Vec<Key> = (1..=20).map(|i: i64| key![i]).collect();
            assert_eq!(keys, expected);
        }

        #[tokio::test]
        async fn multi_level_backward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            let mut c = Cursor::seek_back(&bt, root, Seek::Edge).await.unwrap();
            let keys = collect_bwd(&mut c).await;
            let expected: Vec<Key> =
                (1..=20).rev().map(|i: i64| key![i]).collect();
            assert_eq!(keys, expected);
        }

        // seek to exact key

        #[tokio::test]
        async fn seek_exact() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            let tgt = key![10];
            let mut c = Cursor::seek(&bt, root, Seek::At(&tgt)).await.unwrap();
            let (k, _) = c.advance().await.unwrap().unwrap();
            assert_eq!(k, key![10]);
        }

        #[tokio::test]
        async fn seek_back_exact() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            let tgt = key![10];
            let mut c =
                Cursor::seek_back(&bt, root, Seek::At(&tgt)).await.unwrap();
            let (k, _) = c.advance_back().await.unwrap().unwrap();
            assert_eq!(k, key![10]);
        }

        // seek to missing key

        #[tokio::test]
        async fn seek_missing_lands_on_successor() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=10).map(|i| i * 2).collect();
            let root = build(&bt, &vals).await;

            let tgt = key![7];
            let mut c = Cursor::seek(&bt, root, Seek::At(&tgt)).await.unwrap();
            let (k, _) = c.advance().await.unwrap().unwrap();
            assert_eq!(k, key![8]);
        }

        #[tokio::test]
        async fn seek_back_missing_lands_on_predecessor() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=10).map(|i| i * 2).collect();
            let root = build(&bt, &vals).await;

            let tgt = key![7];
            let mut c =
                Cursor::seek_back(&bt, root, Seek::At(&tgt)).await.unwrap();
            let (k, _) = c.advance_back().await.unwrap().unwrap();
            assert_eq!(k, key![6]);
        }

        #[tokio::test]
        async fn seek_past_all_keys() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = build(&bt, &[1, 2, 3]).await;

            let tgt = key![99];
            let mut c = Cursor::seek(&bt, root, Seek::At(&tgt)).await.unwrap();
            assert!(c.advance().await.unwrap().is_none());
        }

        #[tokio::test]
        async fn seek_back_before_all_keys() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &[10, 20, 30]).await;

            let tgt = key![5];
            let mut c =
                Cursor::seek_back(&bt, root, Seek::At(&tgt)).await.unwrap();
            assert!(c.advance_back().await.unwrap().is_none());
        }

        // partial traversals from a mid-point

        #[tokio::test]
        async fn seek_mid_then_forward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            let tgt = key![10];
            let mut c = Cursor::seek(&bt, root, Seek::At(&tgt)).await.unwrap();
            let keys = collect_fwd(&mut c).await;
            let expected: Vec<Key> = (10..=20).map(|i: i64| key![i]).collect();
            assert_eq!(keys, expected);
        }

        #[tokio::test]
        async fn seek_back_mid_then_backward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            let tgt = key![10];
            let mut c =
                Cursor::seek_back(&bt, root, Seek::At(&tgt)).await.unwrap();
            let keys = collect_bwd(&mut c).await;
            let expected: Vec<Key> =
                (1..=10).rev().map(|i: i64| key![i]).collect();
            assert_eq!(keys, expected);
        }

        // forward == backward reversed

        #[tokio::test]
        async fn forward_equals_backward_reversed() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=30).collect();
            let root = build(&bt, &vals).await;

            let mut fwd = Cursor::seek(&bt, root, Seek::Edge).await.unwrap();
            let fwd_keys = collect_fwd(&mut fwd).await;

            let mut bwd =
                Cursor::seek_back(&bt, root, Seek::Edge).await.unwrap();
            let mut bwd_keys = collect_bwd(&mut bwd).await;
            bwd_keys.reverse();

            assert_eq!(fwd_keys, bwd_keys);
        }

        // data association

        #[tokio::test]
        async fn advance_returns_correct_data() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &[5, 10, 15]).await;

            let mut c =
                Cursor::seek(&bt, root, Seek::At(&key![10])).await.unwrap();
            let (k, data) = c.advance().await.unwrap().unwrap();
            assert_eq!(k, key![10]);
            assert_eq!(*data, value!(10));
        }

        /// `Seek::Past` lands on the first key after a subtree, across
        /// node boundaries, including when the last subscript has no
        /// successor and `prefix_upper_bound` would skip siblings.
        #[tokio::test]
        async fn seek_past_skips_exactly_one_subtree() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let j = |i: i64| serde_json::json!({ "k": i });
            let keys: Vec<Key> = (0..30_i64)
                .flat_map(|i| {
                    [
                        key![i],
                        key![i, true],
                        key![i, true, "a"],
                        key![i, 5],
                        key![i, "s"],
                        key![i, j(i)],
                        key![i, j(i), 1],
                    ]
                })
                .collect();
            let mut r = bt.create_tree().await.unwrap();
            let mut it = keys.iter();
            while let Some(k) = it.next() {
                r = bt.set_at(r, k, value!(1)).await.unwrap();
            }

            let first_past = async |k: Key| {
                let mut c = Cursor::seek(&bt, r, Seek::Past(&k)).await.unwrap();
                c.advance().await.unwrap().map(|(k, _)| k)
            };

            assert_eq!(first_past(key![7, true]).await, Some(key![7, 5]));
            assert_eq!(first_past(key![7, 5]).await, Some(key![7, "s"]));
            assert_eq!(first_past(key![7, j(7)]).await, Some(key![8]));
            assert_eq!(first_past(key![7]).await, Some(key![8]));
            assert_eq!(first_past(key![7, 4]).await, Some(key![7, 5]));
            assert_eq!(first_past(key![29]).await, None);
            assert_eq!(first_past(key![]).await, None);

            let last_through = async |k: Key| {
                let mut c =
                    Cursor::seek_back(&bt, r, Seek::Past(&k)).await.unwrap();
                c.advance_back().await.unwrap().map(|(k, _)| k)
            };

            assert_eq!(
                last_through(key![7, true]).await,
                Some(key![7, true, "a"])
            );
            assert_eq!(last_through(key![7, 5]).await, Some(key![7, 5]));
            assert_eq!(last_through(key![7]).await, Some(key![7, j(7), 1]));
            assert_eq!(
                last_through(key![7, 4]).await,
                Some(key![7, true, "a"])
            );
            assert_eq!(last_through(key![]).await, Some(key![29, j(29), 1]));

            // `order` steps over a whole subtree with one seek, and the
            // reverse prefix scan starts at the last key under the prefix
            let order = async |p: Key, after: Option<Subscript>| {
                bt.order_at(r, &p, after.as_ref()).await.unwrap()
            };
            assert_eq!(
                order(key![7], Some(Subscript::from(true))).await,
                Some(Subscript::from(5))
            );
            assert_eq!(
                order(key![7], Some(Subscript::from("s"))).await,
                Some(Subscript::Json(j(7)))
            );
            assert_eq!(order(key![7], Some(Subscript::Json(j(7)))).await, None);
            assert_eq!(
                order(key![], Some(Subscript::from(7))).await,
                Some(Subscript::from(8))
            );
            assert_eq!(order(key![], None).await, Some(Subscript::from(0)));

            let prefix = key![7, true];
            let mut c = Cursor::seek_back(&bt, r, Seek::Past(&prefix))
                .await
                .unwrap();
            let rev: Vec<Key> = collect_bwd(&mut c)
                .await
                .into_iter()
                .take_while(|k| k.starts_with(&prefix))
                .collect();
            assert_eq!(rev, vec![key![7, true, "a"], key![7, true]]);
        }

        // post-exhaustion idempotency

        #[tokio::test]
        async fn exhausted_cursor_stays_none() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = bt.create_tree().await.unwrap();

            let mut fwd = Cursor::seek(&bt, root, Seek::Edge).await.unwrap();
            assert!(fwd.advance().await.unwrap().is_none());
            assert!(fwd.advance().await.unwrap().is_none());

            let mut bwd =
                Cursor::seek_back(&bt, root, Seek::Edge).await.unwrap();
            assert!(bwd.advance_back().await.unwrap().is_none());
            assert!(bwd.advance_back().await.unwrap().is_none());
        }
    }

    #[cfg(test)]
    mod find_predecessor_entry_tests {
        use super::*;

        async fn build(bt: &BTree, vals: &[i64]) -> NodeId {
            let mut r = bt.create_tree().await.unwrap();
            let mut it = vals.iter();
            while let Some(&v) = it.next() {
                r = bt.set_at(r, &key![v], value!(v)).await.unwrap();
            }
            r
        }

        #[tokio::test]
        async fn predecessor_in_same_leaf() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = build(&bt, &[10, 20, 30]).await;

            let res = bt.find_predecessor_entry(root, &key![30]).await.unwrap();
            let (k, d) = res.unwrap();
            assert_eq!(k, key![20]);
            assert_eq!(*d, value!(20));
        }

        #[tokio::test]
        async fn predecessor_in_ancestor() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            // The key after the root's first separator is the first key of
            // a leaf, so its predecessor is that separator in the root
            let top = bt.find_node(root).await.unwrap();
            assert!(!top.is_leaf);
            let sep = top.keys.first().unwrap().clone();
            let v = vals.iter().copied().find(|&v| key![v] == sep).unwrap();

            let res =
                bt.find_predecessor_entry(root, &key![v + 1]).await.unwrap();
            let (k, d) = res.unwrap();
            assert_eq!(k, sep);
            assert_eq!(*d, value!(v));
        }

        #[tokio::test]
        async fn no_predecessor_target_le_smallest() {
            let bt = BTreeBuilder::default().build().unwrap();
            let root = build(&bt, &[10, 20, 30]).await;

            let res = bt.find_predecessor_entry(root, &key![10]).await.unwrap();
            assert!(res.is_none());

            let res = bt.find_predecessor_entry(root, &key![5]).await.unwrap();
            assert!(res.is_none());
        }

        #[tokio::test]
        async fn predecessor_at_internal_separator() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            // For every key `k` in 2..=20, the predecessor of `k`
            // must be `k-1`, regardless of whether `k-1` sits in a
            // leaf, an internal node, or an ancestor.
            let mut it = 2i64..=20;
            while let Some(v) = it.next() {
                let res =
                    bt.find_predecessor_entry(root, &key![v]).await.unwrap();
                let (k, _) = res.unwrap();
                assert_eq!(
                    k,
                    key![v - 1],
                    "predecessor of {v} should be {}",
                    v - 1
                );
            }
        }

        #[tokio::test]
        async fn predecessor_missing_key_between() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=10).map(|i| i * 2).collect();
            let root = build(&bt, &vals).await;

            // Target `7` is not in the tree; predecessor is `6`.
            let res = bt.find_predecessor_entry(root, &key![7]).await.unwrap();
            let (k, _) = res.unwrap();
            assert_eq!(k, key![6]);
        }
    }

    #[cfg(test)]
    mod scan_tests {
        use std::ops::Bound;

        use rumps_types::{Bounds, Key};

        use super::*;

        async fn build(bt: &BTree, vals: &[i64]) -> NodeId {
            let mut r = bt.create_tree().await.unwrap();
            let mut it = vals.iter();
            while let Some(&v) = it.next() {
                r = bt.set_at(r, &key![v], value!(v)).await.unwrap();
            }
            r
        }

        async fn collect_keys(
            bt: &BTree,
            root: NodeId,
            scan: Scan,
        ) -> Vec<Key> {
            bt.entries_at((), root, scan, None)
                .map_ok(|(k, _)| k)
                .try_collect()
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn full_forward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys = collect_keys(&bt, root, Scan::forward(..)).await;
            let expect: Vec<Key> = (1..=10).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn full_reverse() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys = collect_keys(&bt, root, Scan::reverse(..)).await;
            let expect: Vec<Key> = (1..=10).rev().map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn half_open_forward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys =
                collect_keys(&bt, root, Scan::forward(key![3]..key![7])).await;
            let expect: Vec<Key> = (3..7).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn half_open_reverse() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys =
                collect_keys(&bt, root, Scan::reverse(key![3]..key![7])).await;
            let expect: Vec<Key> = (3..7).rev().map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn closed_forward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys =
                collect_keys(&bt, root, Scan::forward(key![3]..=key![7])).await;
            let expect: Vec<Key> = (3..=7).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn closed_reverse() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys =
                collect_keys(&bt, root, Scan::reverse(key![3]..=key![7])).await;
            let expect: Vec<Key> = (3..=7).rev().map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn from_range_forward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys = collect_keys(&bt, root, Scan::forward(key![6]..)).await;
            let expect: Vec<Key> = (6..=10).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn to_range_forward() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys = collect_keys(&bt, root, Scan::forward(..key![5])).await;
            let expect: Vec<Key> = (1..5).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn to_inclusive_reverse() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys = collect_keys(&bt, root, Scan::reverse(..=key![5])).await;
            let expect: Vec<Key> = (1..=5).rev().map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn excluded_both_bounds() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let scan = Scan::forward(Bounds::new(
                Bound::Excluded(key![3]),
                Bound::Excluded(key![7]),
            ));
            let keys = collect_keys(&bt, root, scan).await;
            let expect: Vec<Key> = (4..7).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn empty_range() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=10).collect::<Vec<_>>()).await;

            let keys =
                collect_keys(&bt, root, Scan::forward(key![5]..key![5])).await;
            assert!(keys.is_empty());
        }

        #[tokio::test]
        async fn compat_none() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=5).collect::<Vec<_>>()).await;

            let scan = Scan::from(None);
            let keys = collect_keys(&bt, root, scan).await;
            let expect: Vec<Key> = (1..=5).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn compat_some() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=5).collect::<Vec<_>>()).await;

            let scan = Scan::from(Some(&key![3]));
            let keys = collect_keys(&bt, root, scan).await;
            let expect: Vec<Key> = (4..=5).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn excluded_start_skips_exact() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=5).collect::<Vec<_>>()).await;

            let scan = Scan::forward(Bounds::new(
                Bound::Excluded(key![2]),
                Bound::Unbounded,
            ));
            let keys = collect_keys(&bt, root, scan).await;
            let expect: Vec<Key> = (3..=5).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }

        #[tokio::test]
        async fn included_start_yields_exact() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build(&bt, &(1..=5).collect::<Vec<_>>()).await;

            let keys = collect_keys(&bt, root, Scan::forward(key![2]..)).await;
            let expect: Vec<Key> = (2..=5).map(|i| key![i]).collect();
            assert_eq!(keys, expect);
        }
    }

    #[cfg(test)]
    mod prefix_dir_tests {
        use rumps_types::{Dir, Key, Subscript};

        use super::*;

        async fn build_prefix_tree(bt: &BTree) -> NodeId {
            let mut r = bt.create_tree().await.unwrap();
            let keys = [
                key![1, "A"],
                key![1, "B"],
                key![1, "C"],
                key![2, "A"],
                key![2, "B"],
                key![3, "A"],
            ];
            let mut it = keys.iter();
            while let Some(k) = it.next() {
                r = bt.set_at(r, k, value!("v")).await.unwrap();
            }
            r
        }

        /// The keys under `prefix` in `dir`: a cursor seeked to the start
        /// of the prefix range, `Seek::At` forward and `Seek::Past` back,
        /// advanced until the first key outside the prefix.
        async fn prefix_keys(
            bt: &BTree,
            root: NodeId,
            prefix: &Key,
            dir: Dir,
        ) -> Vec<Key> {
            let mut cur = match dir {
                Dir::Forward => Cursor::seek(bt, root, Seek::At(prefix)).await,
                Dir::Reverse => {
                    Cursor::seek_back(bt, root, Seek::Past(prefix)).await
                }
            }
            .unwrap();
            let mut out = Vec::new();
            while let Some((k, _)) = match dir {
                Dir::Forward => cur.advance().await,
                Dir::Reverse => cur.advance_back().await,
            }
            .unwrap()
            .filter(|(k, _)| k.starts_with(prefix))
            {
                out.push(k);
            }
            out
        }

        #[tokio::test]
        async fn forward_prefix() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build_prefix_tree(&bt).await;

            let keys = prefix_keys(&bt, root, &key![1], Dir::Forward).await;
            assert_eq!(keys, vec![key![1, "A"], key![1, "B"], key![1, "C"]]);
        }

        #[tokio::test]
        async fn reverse_prefix() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build_prefix_tree(&bt).await;

            let keys = prefix_keys(&bt, root, &key![1], Dir::Reverse).await;
            assert_eq!(keys, vec![key![1, "C"], key![1, "B"], key![1, "A"]]);
        }

        #[tokio::test]
        async fn reverse_prefix_no_match() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build_prefix_tree(&bt).await;

            let keys = prefix_keys(&bt, root, &key![99], Dir::Reverse).await;
            assert!(keys.is_empty());
        }

        #[tokio::test]
        async fn reverse_prefix_upper_bound_exists_in_tree() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let mut r = bt.create_tree().await.unwrap();

            // `key![1]` has `prefix_upper_bound` = `key![next_float(1)]`.
            // Insert that exact upper bound key so seek_back lands on it;
            // it must be skipped since it doesn't match the prefix.
            let ub = key![1].prefix_upper_bound().unwrap();
            let keys = [key![1, "X"], key![1, "Y"], ub.clone(), key![5]];
            let mut it = keys.iter();
            while let Some(k) = it.next() {
                r = bt.set_at(r, k, value!("v")).await.unwrap();
            }

            let result = prefix_keys(&bt, r, &key![1], Dir::Reverse).await;
            assert_eq!(result, vec![key![1, "Y"], key![1, "X"]]);
        }

        #[tokio::test]
        async fn reverse_prefix_ceiling_subscript_boolean() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let mut r = bt.create_tree().await.unwrap();

            // `Boolean(true)` is at the ceiling; `successor()` returns `None`,
            // so `prefix_upper_bound` pops it and tries the parent subscript.
            // Prefix `key![1, true]`: upper bound pops `true`, tries `1` ->
            // `key![next_float(1)]`.
            let prefix =
                Key::from(vec![Subscript::from(1), Subscript::Boolean(true)]);
            let k1 = Key::from(vec![
                Subscript::from(1),
                Subscript::Boolean(true),
                Subscript::from("a"),
            ]);
            let k2 = Key::from(vec![
                Subscript::from(1),
                Subscript::Boolean(true),
                Subscript::from("b"),
            ]);
            let keys = [k1.clone(), k2.clone()];
            let mut it = keys.iter();
            while let Some(k) = it.next() {
                r = bt.set_at(r, k, value!("v")).await.unwrap();
            }

            let result = prefix_keys(&bt, r, &prefix, Dir::Reverse).await;
            assert_eq!(result, vec![k2, k1]);
        }

        #[tokio::test]
        async fn reverse_prefix_ceiling_subscript_json() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let mut r = bt.create_tree().await.unwrap();

            // `Json(...)` has no successor; `prefix_upper_bound` pops it.
            let json_sub = Subscript::Json(serde_json::json!({"x": 1}));
            let prefix = Key::from(vec![Subscript::from(1), json_sub.clone()]);
            let k1 = Key::from(vec![
                Subscript::from(1),
                json_sub.clone(),
                Subscript::from("p"),
            ]);
            let k2 = Key::from(vec![
                Subscript::from(1),
                json_sub.clone(),
                Subscript::from("q"),
            ]);
            let keys = [k1.clone(), k2.clone()];
            let mut it = keys.iter();
            while let Some(k) = it.next() {
                r = bt.set_at(r, k, value!("v")).await.unwrap();
            }

            let result = prefix_keys(&bt, r, &prefix, Dir::Reverse).await;
            assert_eq!(result, vec![k2, k1]);
        }
    }
}
