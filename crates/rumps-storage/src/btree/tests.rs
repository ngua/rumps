#[cfg(test)]
#[allow(clippy::module_inception, reason = "`btree::tests` is a test file")]
mod tests {
    use std::sync::Arc;

    use futures::{StreamExt, TryStreamExt, future};
    use rumps_types::{Scan, Value, key, value};
    use smallvec::smallvec;
    use tokio::task;

    use crate::btree::*;
    use crate::error::StorageError;
    use crate::node::NodeData;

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
        assert_eq!(stats.key_count, 0);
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
        r = btree
            .set_internal(r, &key![1], NodeData::with_value(value!(1)))
            .await
            .unwrap();
        r = btree
            .set_internal(r, &key![2], NodeData::with_value(value!(2)))
            .await
            .unwrap();

        let node_count_before = btree.node_count();
        assert!(node_count_before >= 1);

        let freed = btree.delete_tree(r).await.unwrap();
        assert!(freed >= 1);
        assert_eq!(btree.node_count(), 0);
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
                Arc::new(NodeData::with_value(value!(10))),
                Arc::new(NodeData::with_value(value!(20))),
                Arc::new(NodeData::with_value(value!(30))),
                Arc::new(NodeData::with_value(value!(40))),
                Arc::new(NodeData::with_value(value!(50))),
            ],
            is_leaf: true,
        };

        btree.nodes.insert(node_id, Arc::new(node));

        let result = btree.split_node(node_id).await;
        assert!(result.is_ok());
        let (median_key, median_value, right_id) = result.unwrap();

        assert_eq!(median_key, key![30]);
        assert_eq!(median_value.value, Some(value!(30)));

        let left = btree.find_node(node_id).await.unwrap();
        assert_eq!(left.keys.len(), 2);
        assert_eq!(left.keys[0], key![10]);
        assert_eq!(left.keys[1], key![20]);

        let right = btree.find_node(right_id).await.unwrap();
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
        let sep_val = Arc::new(NodeData::with_value(value!(30)));

        let left_node = Node {
            keys: smallvec![key![10], key![20]],
            children: smallvec![],
            values: smallvec![
                Arc::new(NodeData::with_value(value!(10))),
                Arc::new(NodeData::with_value(value!(20))),
            ],
            is_leaf: true,
        };

        let right_node = Node {
            keys: smallvec![key![40], key![50]],
            children: smallvec![],
            values: smallvec![
                Arc::new(NodeData::with_value(value!(40))),
                Arc::new(NodeData::with_value(value!(50))),
            ],
            is_leaf: true,
        };

        btree.nodes.insert(left_id, Arc::new(left_node));
        btree.nodes.insert(right_id, Arc::new(right_node));

        btree
            .merge_nodes(left_id, sep_key, sep_val, right_id)
            .await
            .unwrap();

        let merged = btree.find_node(left_id).await.unwrap();
        assert_eq!(merged.keys.len(), 5);
        assert_eq!(merged.keys[0], key![10]);
        assert_eq!(merged.keys[2], key![30]);
        assert_eq!(merged.keys[4], key![50]);

        assert!(btree.find_node(right_id).await.is_err());

        #[cfg(feature = "debug")]
        {
            let stats = btree.stats().await;
            assert_eq!(stats.merges, 1);
        }
    }

    #[cfg(test)]
    mod get_internal_tests {
        use super::*;

        #[tokio::test]
        async fn empty_tree_returns_none() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let result = btree.get_internal(root, &key![123]).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn exact_match() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();
            let value = value!("test");

            let root = btree
                .set_internal(
                    root,
                    &key![123],
                    NodeData::with_value(value.clone()),
                )
                .await
                .unwrap();

            let result = btree.get_internal(root, &key![123]).await.unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap().value, Some(value));
        }

        #[tokio::test]
        async fn nonexistent_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![100], NodeData::with_value(value!(1)))
                .await
                .unwrap();
            let root = btree
                .set_internal(root, &key![200], NodeData::with_value(value!(2)))
                .await
                .unwrap();

            // Key between existing keys
            assert!(
                btree
                    .get_internal(root, &key![150])
                    .await
                    .unwrap()
                    .is_none()
            );
            // Key before all
            assert!(
                btree.get_internal(root, &key![50]).await.unwrap().is_none()
            );
            // Key after all
            assert!(
                btree
                    .get_internal(root, &key![300])
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn multiple_keys() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(1)))
                .await
                .unwrap();
            let root = btree
                .set_internal(root, &key![2], NodeData::with_value(value!(2)))
                .await
                .unwrap();
            let root = btree
                .set_internal(root, &key![3], NodeData::with_value(value!(3)))
                .await
                .unwrap();

            assert_eq!(
                btree
                    .get_internal(root, &key![1])
                    .await
                    .unwrap()
                    .unwrap()
                    .value,
                Some(value!(1))
            );
            assert_eq!(
                btree
                    .get_internal(root, &key![2])
                    .await
                    .unwrap()
                    .unwrap()
                    .value,
                Some(value!(2))
            );
            assert_eq!(
                btree
                    .get_internal(root, &key![3])
                    .await
                    .unwrap()
                    .unwrap()
                    .value,
                Some(value!(3))
            );
        }

        #[tokio::test]
        async fn nested_keys() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(
                    root,
                    &key![1, 2, 3],
                    NodeData::with_value(value!("nested")),
                )
                .await
                .unwrap();

            let result =
                btree.get_internal(root, &key![1, 2, 3]).await.unwrap();
            assert!(result.is_some());
            assert_eq!(result.unwrap().value, Some(value!("nested")));

            // Ancestor should exist with has_descendants
            let ancestor = btree.get_internal(root, &key![1]).await.unwrap();
            assert!(ancestor.is_some());
            assert!(ancestor.unwrap().has_descendants);
        }

        #[tokio::test]
        async fn after_tree_splits() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap()); // min_degree=3, max_keys=5
            let root = btree.create_tree().await.unwrap();

            let keys_to_insert = [10i64, 20, 30, 40, 50, 60, 70, 80];
            let r = futures::stream::iter(keys_to_insert.iter())
                .fold(root, |acc, &i| {
                    let bt = Arc::clone(&btree);
                    async move {
                        bt.set_internal(
                            acc,
                            &key![i],
                            NodeData::with_value(value!(i)),
                        )
                        .await
                        .unwrap()
                    }
                })
                .await;

            // Verify keys are retrievable after splits
            assert_eq!(
                btree
                    .get_internal(r, &key![30])
                    .await
                    .unwrap()
                    .unwrap()
                    .value,
                Some(value!(30))
            );
            assert_eq!(
                btree
                    .get_internal(r, &key![60])
                    .await
                    .unwrap()
                    .unwrap()
                    .value,
                Some(value!(60))
            );
        }
    }

    #[cfg(test)]
    mod set_internal_tests {
        use super::*;

        #[tokio::test]
        async fn creates_ancestors() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(
                    root,
                    &key![1, 2, 3],
                    NodeData::with_value(value!("leaf")),
                )
                .await
                .unwrap();

            // Leaf should have value
            let leaf = btree
                .get_internal(root, &key![1, 2, 3])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(leaf.value, Some(value!("leaf")));

            // Ancestors should exist with has_descendants=true
            let anc1 =
                btree.get_internal(root, &key![1]).await.unwrap().unwrap();
            assert!(anc1.has_descendants);
            assert!(anc1.value.is_none());

            let anc2 = btree
                .get_internal(root, &key![1, 2])
                .await
                .unwrap()
                .unwrap();
            assert!(anc2.has_descendants);
            assert!(anc2.value.is_none());
        }

        /// A key promoted into an internal node by a split is updated in
        /// place, not copied into a leaf below it
        #[tokio::test]
        async fn update_internal_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // `min_degree` `3`, so these six entries (`[1]` comes from
            // `ensure_ancestors`) split the root and promote `[1, "b"]`
            let bt = &btree;
            let keys =
                [key![1, "a"], key![1, "b"], key![2], key![2, "a"], key![3]];
            let root = futures::stream::iter(keys.iter())
                .map(Ok::<_, StorageError>)
                .try_fold(root, |r, k| async move {
                    bt.set_internal(r, k, NodeData::with_value(value!("old")))
                        .await
                })
                .await
                .unwrap();

            let root = btree
                .set_internal(
                    root,
                    &key![1, "b"],
                    NodeData::with_value(value!("new")),
                )
                .await
                .unwrap();

            assert_eq!(
                btree
                    .get_internal(root, &key![1, "b"])
                    .await
                    .unwrap()
                    .unwrap()
                    .value,
                Some(value!("new"))
            );

            let found: Vec<(Key, NodeData)> = btree
                .collect_at(root, Scan::forward(..), None)
                .try_filter(|(k, _)| future::ready(*k == key![1, "b"]))
                .try_collect()
                .await
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(
                found.first().unwrap().1.value.clone(),
                Some(value!("new")),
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
                    bt.set_internal(
                        r,
                        &key![i],
                        NodeData::with_value(value!(i)),
                    )
                    .await
                })
                .await
                .unwrap();

            let root = btree
                .set_internal(root, &key![6], NodeData::with_value(value!(60)))
                .await
                .unwrap();

            let found: Vec<(Key, NodeData)> = btree
                .collect_at(root, Scan::forward(..), None)
                .try_collect()
                .await
                .unwrap();
            let expected: Vec<(Key, Option<Value>)> = (1..=7i64)
                .map(|i| {
                    (key![i], Some(if i == 6 { value!(60) } else { value!(i) }))
                })
                .collect();
            assert_eq!(
                found
                    .iter()
                    .map(|(k, d)| (k.clone(), d.value.clone()))
                    .collect::<Vec<_>>(),
                expected
            );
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
                    bt.set_internal(
                        r,
                        &key![i],
                        NodeData::with_value(value!(i)),
                    )
                    .await
                })
                .await
                .unwrap();

            let root = futures::stream::iter(0..200i64)
                .map(Ok::<_, StorageError>)
                .try_fold(root, |r, i| async move {
                    bt.set_internal(
                        r,
                        &key![i],
                        NodeData::with_value(value!(i + 1000)),
                    )
                    .await
                })
                .await
                .unwrap();

            let found: Vec<(Key, NodeData)> = btree
                .collect_at(root, Scan::forward(..), None)
                .try_collect()
                .await
                .unwrap();
            let expected: Vec<(Key, Option<Value>)> = (0..200i64)
                .map(|i| (key![i], Some(value!(i + 1000))))
                .collect();
            assert_eq!(
                found
                    .iter()
                    .map(|(k, d)| (k.clone(), d.value.clone()))
                    .collect::<Vec<_>>(),
                expected
            );
        }

        #[tokio::test]
        async fn update_existing_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(100)))
                .await
                .unwrap();

            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(200)))
                .await
                .unwrap();

            let result =
                btree.get_internal(root, &key![1]).await.unwrap().unwrap();
            assert_eq!(result.value, Some(value!(200)));
        }

        #[tokio::test]
        async fn preserves_has_descendants_on_update() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Create a node with descendants
            let root = btree
                .set_internal(
                    root,
                    &key![1, 2],
                    NodeData::with_value(value!(12)),
                )
                .await
                .unwrap();

            // Parent [1] should have has_descendants=true
            let parent =
                btree.get_internal(root, &key![1]).await.unwrap().unwrap();
            assert!(parent.has_descendants);

            // Set a value on parent
            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(1)))
                .await
                .unwrap();

            // Parent should still have has_descendants=true AND the new value
            let parent =
                btree.get_internal(root, &key![1]).await.unwrap().unwrap();
            assert!(parent.has_descendants);
            assert_eq!(parent.value, Some(value!(1)));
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
            let r = futures::stream::iter(0..20i64)
                .fold(root, |acc, i| {
                    let bt = Arc::clone(&btree);
                    async move {
                        bt.set_internal(
                            acc,
                            &key![i],
                            NodeData::with_value(value!(i)),
                        )
                        .await
                        .unwrap()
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
                            bt.get_internal(r, &key![i]).await.unwrap();
                        assert!(result.is_some(), "Key {} should exist", i);
                    }
                })
                .await;
        }
    }

    #[cfg(test)]
    mod kill_internal_tests {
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
        async fn kill_single_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(1)))
                .await
                .unwrap();

            let result = btree.kill_internal(root, &key![1]).await.unwrap();

            // Tree might be empty now
            match result {
                Some(r) => {
                    assert!(
                        btree
                            .get_internal(r, &key![1])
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
            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(1)))
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![1, 2],
                    NodeData::with_value(value!(12)),
                )
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![1, 2, 3],
                    NodeData::with_value(value!(123)),
                )
                .await
                .unwrap();

            // Kill [1] should remove [1], [1,2], and [1,2,3]
            let result = btree.kill_internal(root, &key![1]).await.unwrap();

            match result {
                Some(r) => {
                    assert!(
                        btree
                            .get_internal(r, &key![1])
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        btree
                            .get_internal(r, &key![1, 2])
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        btree
                            .get_internal(r, &key![1, 2, 3])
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

            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(1)))
                .await
                .unwrap();

            // Kill nonexistent key should not affect existing data
            let result = btree.kill_internal(root, &key![999]).await.unwrap();

            assert!(result.is_some());
            let r = result.unwrap();
            assert!(btree.get_internal(r, &key![1]).await.unwrap().is_some());
        }

        /// Helper: sequential bulk insert via `try_fold`.
        async fn bulk_insert(
            bt: &BTree,
            root: NodeId,
            keys: impl IntoIterator<Item = (rumps_types::Key, NodeData)>,
        ) -> NodeId {
            futures::stream::iter(keys.into_iter().map(Ok::<_, StorageError>))
                .try_fold(root, |r, (k, v)| async move {
                    bt.set_internal(r, &k, v).await
                })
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
                        bt.get_internal(root, &k).await.unwrap().is_none(),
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
                        bt.get_internal(root, &k).await.unwrap().is_some(),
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
                (0..10i64)
                    .map(|i| (key![1, i], NodeData::with_value(value!(i)))),
            )
            .await;
            let r = btree
                .set_internal(
                    r,
                    &key![0],
                    NodeData::with_value(value!("before")),
                )
                .await
                .unwrap();
            let r = btree
                .set_internal(
                    r,
                    &key![2],
                    NodeData::with_value(value!("after")),
                )
                .await
                .unwrap();

            eprintln!("=== BEFORE KILL ===");
            dump_tree(&btree, r, 0).await;

            let result = btree.kill_internal(r, &key![1]).await.unwrap();

            match result {
                Some(r2) => {
                    eprintln!("=== AFTER KILL ===");
                    dump_tree(&btree, r2, 0).await;
                    let has0 = btree
                        .get_internal(r2, &key![0])
                        .await
                        .unwrap()
                        .is_some();
                    let has2 = btree
                        .get_internal(r2, &key![2])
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
                (0..50).map(|i| (key![1, i], NodeData::with_value(value!(i)))),
            )
            .await;
            let r = btree
                .set_internal(
                    r,
                    &key![0],
                    NodeData::with_value(value!("before")),
                )
                .await
                .unwrap();
            let r = btree
                .set_internal(
                    r,
                    &key![2],
                    NodeData::with_value(value!("after")),
                )
                .await
                .unwrap();

            let result = btree.kill_internal(r, &key![1]).await.unwrap();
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
                (0..20).map(|i| (key![1, i], NodeData::with_value(value!(i)))),
            )
            .await;
            let r = btree
                .set_internal(r, &key![1], NodeData::with_value(value!("root")))
                .await
                .unwrap();

            let result = btree.kill_internal(r, &key![1]).await.unwrap();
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
                    (0..20i64).map(move |i| {
                        (key![g, i], NodeData::with_value(value!(g * 100 + i)))
                    })
                }),
            )
            .await;

            let result = btree.kill_internal(r, &key![1]).await.unwrap();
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
                (1..=depth)
                    .map(|d| (mk(d), NodeData::with_value(value!(d as i64)))),
            )
            .await;
            let r = btree
                .set_internal(
                    r,
                    &key![2],
                    NodeData::with_value(value!("other")),
                )
                .await
                .unwrap();

            let result = btree.kill_internal(r, &key![1]).await.unwrap();
            let r = result.unwrap();

            assert_all_gone(&btree, r, (1..=depth).map(mk)).await;
            assert_all_present(&btree, r, [key![2]]).await;
        }
    }

    #[cfg(test)]
    mod data_internal_tests {
        use rumps_types::DataStatus;

        use super::*;

        #[tokio::test]
        async fn no_data() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let status = btree.data_internal(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::NoData);
        }

        #[tokio::test]
        async fn has_value_only() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(1)))
                .await
                .unwrap();

            let status = btree.data_internal(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::HasValue);
        }

        #[tokio::test]
        async fn has_descendants_only() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Create child - parent will have has_descendants but no value
            let root = btree
                .set_internal(
                    root,
                    &key![1, 2],
                    NodeData::with_value(value!(12)),
                )
                .await
                .unwrap();

            let status = btree.data_internal(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::HasDescendants);
        }

        #[tokio::test]
        async fn has_both() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Create child first
            let root = btree
                .set_internal(
                    root,
                    &key![1, 2],
                    NodeData::with_value(value!(12)),
                )
                .await
                .unwrap();

            // Set value on parent
            let root = btree
                .set_internal(root, &key![1], NodeData::with_value(value!(1)))
                .await
                .unwrap();

            let status = btree.data_internal(root, &key![1]).await.unwrap();
            assert_eq!(status, DataStatus::Both);
        }
    }

    #[cfg(test)]
    mod query_internal_tests {
        use super::*;

        #[tokio::test]
        async fn empty_tree() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let result = btree.query_internal(root, None).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn first_key() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![10], NodeData::with_value(value!(10)))
                .await
                .unwrap();
            let root = btree
                .set_internal(root, &key![20], NodeData::with_value(value!(20)))
                .await
                .unwrap();

            let result = btree.query_internal(root, None).await.unwrap();
            assert_eq!(result, Some(key![10]));
        }

        #[tokio::test]
        async fn successor() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![10], NodeData::with_value(value!(10)))
                .await
                .unwrap();
            let root = btree
                .set_internal(root, &key![20], NodeData::with_value(value!(20)))
                .await
                .unwrap();
            let root = btree
                .set_internal(root, &key![30], NodeData::with_value(value!(30)))
                .await
                .unwrap();

            let result =
                btree.query_internal(root, Some(&key![10])).await.unwrap();
            assert_eq!(result, Some(key![20]));

            let result =
                btree.query_internal(root, Some(&key![20])).await.unwrap();
            assert_eq!(result, Some(key![30]));
        }

        #[tokio::test]
        async fn end_of_iteration() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(root, &key![10], NodeData::with_value(value!(10)))
                .await
                .unwrap();

            let result =
                btree.query_internal(root, Some(&key![10])).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn iterate_all() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap());
            let root = btree.create_tree().await.unwrap();

            let keys = [5i64, 15, 25, 35, 45];
            let r = futures::stream::iter(keys.iter())
                .fold(root, |acc, &i| {
                    let bt = Arc::clone(&btree);
                    async move {
                        bt.set_internal(
                            acc,
                            &key![i],
                            NodeData::with_value(value!(i)),
                        )
                        .await
                        .unwrap()
                    }
                })
                .await;

            // Iterate and collect all keys
            let mut collected = Vec::new();
            let mut cursor = None;

            // Manual iteration since we can't use while loop
            let result =
                btree.query_internal(r, cursor.as_ref()).await.unwrap();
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
                                match bt
                                    .query_internal(r, Some(c))
                                    .await
                                    .unwrap()
                                {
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
    }

    #[cfg(test)]
    mod query_at_tests {
        use super::*;

        #[tokio::test]
        async fn skips_intermediate_nodes() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Insert nested keys; `ensure_ancestors` creates intermediate nodes
            let root = btree
                .set_internal(
                    root,
                    &key![1, "age"],
                    NodeData::with_value(value!(30)),
                )
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![1, "name"],
                    NodeData::with_value(value!("Alice")),
                )
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![2, "name"],
                    NodeData::with_value(value!("Bob")),
                )
                .await
                .unwrap();

            // Verify intermediate node [2] exists but has no value
            let intermediate =
                btree.get_internal(root, &key![2]).await.unwrap();
            assert!(intermediate.is_some());
            assert!(intermediate.unwrap().value.is_none());

            // query_at should skip [2] and return [2, "name"]
            let result = btree
                .query_at(root, Some(&key![1, "name"]), None)
                .await
                .unwrap();
            assert_eq!(result, Some(key![2, "name"]));
        }

        #[tokio::test]
        async fn first_key_skips_intermediate() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Insert only nested keys so [1] is intermediate
            let root = btree
                .set_internal(
                    root,
                    &key![1, "data"],
                    NodeData::with_value(value!("value")),
                )
                .await
                .unwrap();

            // Verify [1] exists as intermediate
            let intermediate =
                btree.get_internal(root, &key![1]).await.unwrap();
            assert!(intermediate.is_some());
            assert!(intermediate.unwrap().value.is_none());

            // query_at(None) should skip [1] and return [1, "data"]
            let result = btree.query_at(root, None, None).await.unwrap();
            assert_eq!(result, Some(key![1, "data"]));
        }

        #[tokio::test]
        async fn skips_multiple_intermediates() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            // Deep nesting: [1, 2, 3, "leaf"] creates intermediates [1], [1, 2], [1, 2, 3]
            let root = btree
                .set_internal(
                    root,
                    &key![1, 2, 3, "leaf"],
                    NodeData::with_value(value!("deep")),
                )
                .await
                .unwrap();

            // query_at(None) should skip all intermediates
            let result = btree.query_at(root, None, None).await.unwrap();
            assert_eq!(result, Some(key![1, 2, 3, "leaf"]));
        }
    }

    #[cfg(test)]
    mod order_internal_tests {
        use rumps_types::Subscript;

        use super::*;

        #[tokio::test]
        async fn empty_tree() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let result =
                btree.order_internal(root, &key![], None).await.unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn first_subscript_at_root() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(
                    root,
                    &key![1, "A"],
                    NodeData::with_value(value!(1)),
                )
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![2, "B"],
                    NodeData::with_value(value!(2)),
                )
                .await
                .unwrap();

            let result =
                btree.order_internal(root, &key![], None).await.unwrap();
            assert_eq!(result, Some(Subscript::from(1)));
        }

        #[tokio::test]
        async fn next_subscript_at_root() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(
                    root,
                    &key![1, "A"],
                    NodeData::with_value(value!(1)),
                )
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![2, "B"],
                    NodeData::with_value(value!(2)),
                )
                .await
                .unwrap();

            let result = btree
                .order_internal(root, &key![], Some(&Subscript::from(1)))
                .await
                .unwrap();
            assert_eq!(result, Some(Subscript::from(2)));
        }

        #[tokio::test]
        async fn subscript_at_nested_level() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(
                    root,
                    &key![1, "A"],
                    NodeData::with_value(value!(1)),
                )
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![1, "B"],
                    NodeData::with_value(value!(2)),
                )
                .await
                .unwrap();
            let root = btree
                .set_internal(
                    root,
                    &key![2, "C"],
                    NodeData::with_value(value!(3)),
                )
                .await
                .unwrap();

            // First subscript under [1]
            let result =
                btree.order_internal(root, &key![1], None).await.unwrap();
            assert_eq!(result, Some(Subscript::from("A")));

            // Next subscript under [1] after "A"
            let result = btree
                .order_internal(root, &key![1], Some(&Subscript::from("A")))
                .await
                .unwrap();
            assert_eq!(result, Some(Subscript::from("B")));

            // No more subscripts under [1] after "B"
            let result = btree
                .order_internal(root, &key![1], Some(&Subscript::from("B")))
                .await
                .unwrap();
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn no_subscripts_at_nonexistent_prefix() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let root = btree
                .set_internal(
                    root,
                    &key![1, "A"],
                    NodeData::with_value(value!(1)),
                )
                .await
                .unwrap();

            // No keys under [2]
            let result =
                btree.order_internal(root, &key![2], None).await.unwrap();
            assert!(result.is_none());
        }
    }

    #[cfg(test)]
    mod collect_internal_tests {
        use super::*;

        #[tokio::test]
        async fn empty_tree() {
            let btree = BTreeBuilder::default().build().unwrap();
            let root = btree.create_tree().await.unwrap();

            let results: Vec<Value> = btree
                .collect_at(root, Scan::from(None), None)
                .try_filter_map(|(_, data)| future::ready(Ok(data.value)))
                .try_collect()
                .await
                .unwrap();

            assert!(results.is_empty());
        }

        #[tokio::test]
        async fn collect_all() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap());
            let root = btree.create_tree().await.unwrap();

            let r = futures::stream::iter(1..=5i64)
                .fold(root, |acc, i| {
                    let bt = Arc::clone(&btree);
                    async move {
                        bt.set_internal(
                            acc,
                            &key![i],
                            NodeData::with_value(value!(i)),
                        )
                        .await
                        .unwrap()
                    }
                })
                .await;

            let results: Vec<Value> = btree
                .collect_at(r, Scan::from(None), None)
                .try_filter_map(|(_, data)| future::ready(Ok(data.value)))
                .try_collect()
                .await
                .unwrap();

            assert_eq!(results.len(), 5);
        }

        #[tokio::test]
        async fn filter_predicate() {
            let btree = Arc::new(BTreeBuilder::default().build().unwrap());
            let root = btree.create_tree().await.unwrap();

            let r = futures::stream::iter(1..=10i64)
                .fold(root, |acc, i| {
                    let bt = Arc::clone(&btree);
                    async move {
                        bt.set_internal(
                            acc,
                            &key![i],
                            NodeData::with_value(value!(i)),
                        )
                        .await
                        .unwrap()
                    }
                })
                .await;

            // Only collect even numbers
            let results: Vec<i64> = btree
                .collect_at(r, Scan::from(None), None)
                .try_filter_map(|(_, data)| {
                    let out = data.value.and_then(|v| match v {
                        Value::Integer(i) if i % 2 == 0 => Some(i),
                        _ => None,
                    });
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
                async move {
                    bt.set_internal(
                        acc,
                        &key![i],
                        NodeData::with_value(value!(i)),
                    )
                    .await
                    .unwrap()
                }
            })
            .await;

        // Verify all keys
        futures::stream::iter(0..num_keys)
            .for_each(|i| {
                let bt = Arc::clone(&btree);
                async move {
                    let result = bt.get_internal(r, &key![i]).await.unwrap();
                    assert!(result.is_some(), "Key {} should exist", i);
                    assert_eq!(result.unwrap().value, Some(value!(i)));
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
                    bt.set_internal(
                        acc,
                        &key![i, i * 10, i * 100],
                        NodeData::with_value(value!(i)),
                    )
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
                        .get_internal(r, &key![i, i * 10, i * 100])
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
            .set_internal(
                root1,
                &key![1],
                NodeData::with_value(value!("tree1")),
            )
            .await
            .unwrap();

        // Insert into tree2
        let root2 = btree
            .set_internal(
                root2,
                &key![1],
                NodeData::with_value(value!("tree2")),
            )
            .await
            .unwrap();

        // Each tree has its own data
        let val1 = btree.get_internal(root1, &key![1]).await.unwrap().unwrap();
        let val2 = btree.get_internal(root2, &key![1]).await.unwrap().unwrap();

        assert_eq!(val1.value, Some(value!("tree1")));
        assert_eq!(val2.value, Some(value!("tree2")));
    }

    #[cfg(test)]
    mod cursor_tests {
        use rumps_types::{Dir, Key, Subscript};

        use super::*;

        async fn build(bt: &BTree, vals: &[i64]) -> NodeId {
            let mut r = bt.create_tree().await.unwrap();
            let mut it = vals.iter();
            while let Some(&v) = it.next() {
                r = bt
                    .set_internal(r, &key![v], NodeData::with_value(value!(v)))
                    .await
                    .unwrap();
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
            assert_eq!(data.value, Some(value!(10)));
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
                r = bt
                    .set_internal(r, k, NodeData::with_value(value!(1)))
                    .await
                    .unwrap();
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
                bt.order_at(r, &p, after.as_ref(), None).await.unwrap()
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

            let rev: Vec<Key> = bt
                .collect_prefix_at(r, &key![7, true], Dir::Reverse)
                .map_ok(|(k, _)| k)
                .try_collect()
                .await
                .unwrap();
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
                r = bt
                    .set_internal(r, &key![v], NodeData::with_value(value!(v)))
                    .await
                    .unwrap();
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
            assert_eq!(d.value, Some(value!(20)));
        }

        #[tokio::test]
        async fn predecessor_in_ancestor() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let vals: Vec<i64> = (1..=20).collect();
            let root = build(&bt, &vals).await;

            // Find the smallest key in the tree whose predecessor
            // must come from an ancestor node. We pick `4` since with
            // `min_degree=2` it is likely at the start of a leaf whose
            // predecessor `3` sits in an ancestor.
            let res = bt.find_predecessor_entry(root, &key![4]).await.unwrap();
            let (k, _) = res.unwrap();
            assert_eq!(k, key![3]);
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
                r = bt
                    .set_internal(r, &key![v], NodeData::with_value(value!(v)))
                    .await
                    .unwrap();
            }
            r
        }

        async fn collect_keys(
            bt: &BTree,
            root: NodeId,
            scan: Scan,
        ) -> Vec<Key> {
            bt.collect_at(root, scan, None)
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
                r = bt
                    .set_internal(r, k, NodeData::with_value(value!("v")))
                    .await
                    .unwrap();
            }
            r
        }

        async fn collect_prefix_keys(
            bt: &BTree,
            root: NodeId,
            prefix: &Key,
            dir: Dir,
        ) -> Vec<Key> {
            bt.collect_prefix_at(root, prefix, dir)
                .try_filter_map(|(k, data)| {
                    future::ready(Ok(data.value.map(|_| k)))
                })
                .try_collect()
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn forward_prefix() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build_prefix_tree(&bt).await;

            let keys =
                collect_prefix_keys(&bt, root, &key![1], Dir::Forward).await;
            assert_eq!(keys, vec![key![1, "A"], key![1, "B"], key![1, "C"]]);
        }

        #[tokio::test]
        async fn reverse_prefix() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build_prefix_tree(&bt).await;

            let keys =
                collect_prefix_keys(&bt, root, &key![1], Dir::Reverse).await;
            assert_eq!(keys, vec![key![1, "C"], key![1, "B"], key![1, "A"]]);
        }

        #[tokio::test]
        async fn reverse_prefix_no_match() {
            let bt = BTreeBuilder::default().min_degree(2).build().unwrap();
            let root = build_prefix_tree(&bt).await;

            let keys =
                collect_prefix_keys(&bt, root, &key![99], Dir::Reverse).await;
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
                r = bt
                    .set_internal(r, k, NodeData::with_value(value!("v")))
                    .await
                    .unwrap();
            }

            let result =
                collect_prefix_keys(&bt, r, &key![1], Dir::Reverse).await;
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
                r = bt
                    .set_internal(r, k, NodeData::with_value(value!("v")))
                    .await
                    .unwrap();
            }

            let result =
                collect_prefix_keys(&bt, r, &prefix, Dir::Reverse).await;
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
                r = bt
                    .set_internal(r, k, NodeData::with_value(value!("v")))
                    .await
                    .unwrap();
            }

            let result =
                collect_prefix_keys(&bt, r, &prefix, Dir::Reverse).await;
            assert_eq!(result, vec![k2, k1]);
        }
    }
}
