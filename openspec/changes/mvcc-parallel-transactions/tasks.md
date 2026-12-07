## 1. Write buffer kill ordering

- [ ] 1.1 In `Transaction::kill`, remove the buffered entries for `name` in `[key, key.prefix_upper_bound())` before inserting `WriteOp::KillSubtree` at `key`
- [ ] 1.2 In `Transaction::get`, `data`, `order`, `query` and `collect` (`MergeState`), hide snapshot entries under a buffered kill of any prefix, and stop treating buffered writes as unconditionally visible; drop the "sets after kills" doc comments
- [ ] 1.3 Remove the unused `WriteOp::Delete`
- [ ] 1.4 Test set then kill, kill then set, nested kills, and kill then set then kill, each read inside the transaction (including `collect`) and after commit; update any test that asserts the old behavior

## 2. Redo-only, batched WAL

- [ ] 2.1 Remove `old` from `WalRecord::Set` and `WalOp::Set`, and remove the `get_internal` descent in `set_with_txn` that captured it
- [ ] 2.2 Replace `WalRecord::KillEntry` with `WalRecord::Kill { txn_id, name, key }`; replay it in recovery through `kill_at`; remove the `collect_at` subtree walk from `kill_with_txn`
- [ ] 2.3 Add `WalCommand::AppendBatch` and `WalWriter::append_batch(Vec<WalRecord>) -> Result<WalSequence>`, returning the sequence of the last record and writing the batch contiguously
- [ ] 2.4 Make `Transaction::commit` build all of its records plus `TxnCommit` up front and append them with one `append_batch`; the per-key `wal_append` calls go away
- [ ] 2.5 Bump the WAL `FileHeader::VERSION` to `2` and reject version `1` files with a format version error
- [ ] 2.6 Test: a kill of a `10^5`-entry subtree writes one record and reads no entries; record round trips; recovery replays `Kill`; a version `1` WAL is rejected

## 3. Copy-on-write B-tree

- [ ] 3.1 Add `ApplyCtx` (`owned`, `retired`, `freed`) and `Garbage` (`Node`, `Subtree`) to `btree.rs`
- [ ] 3.2 Add the shadowing primitives to `ApplyCtx`: own the root; own a child of an owned parent (clone to a fresh `NodeId`, insert, rewrite the parent's child pointer, retire the original); `modify` that fails for a node that is not owned
- [ ] 3.3 Convert the insert path to `ApplyCtx`: `set_at_node`, `insert_non_full`, `insert_non_full_with_data`, `split_child`, `ensure_ancestors`, `update_descendants_flag`
- [ ] 3.4 Convert the kill path to `ApplyCtx`: `remove_prefix_range`, `merge_boundary_pair`, `merge_inner_boundary`, `fix_underfull_node`, `rebalance_with_ancestors`, `merge_nodes`, `shrink_root_chain`, `update_ancestors_after_kill`; retire unlinked subtrees (walking only their owned part) instead of calling `delete_subtree`
- [ ] 3.5 Free owned nodes discarded within the same apply immediately; retire unowned ones
- [ ] 3.6 Remove `NodeCache::modify` and `NodeCache::try_modify`
- [ ] 3.7 Add `BTree::apply(root: Option<NodeId>, ops: &[(Key, Op)], ctx: &mut ApplyCtx) -> Result<Option<NodeId>>` with `Op::{Set, Kill}`, neither of which can fail because of what it carries; skip ancestors already ensured earlier in the batch
- [ ] 3.8 Reimplement `set_at` and `kill_at` as single-operation applies; switch `Transaction::commit` and recovery to one `apply` per name
- [ ] 3.9 Until group 4 lands, keep retired garbage instead of freeing it (readers still use the live root)
- [ ] 3.10 Test: the root an apply started from still reads its old contents; a commit of `1000` keys into one leaf copies that leaf and each ancestor once (count allocations); untouched subtrees keep their `NodeId`s; mutating an unowned node errors; every existing B-tree test passes

## 4. Versions and pins

- [ ] 4.1 Add the `arc-swap` and `imbl` dependencies
- [ ] 4.2 Add `Version { ts, seq, roots: imbl::OrdMap<Name, NodeId>, next: OnceLock<Arc<Version>>, garbage }` with an iterative `Drop` that sends garbage to the reclaimer, releases the run of successors it was the last holder of, and records the oldest pinned timestamp
- [ ] 4.3 Replace `Database::roots` with `ArcSwap<Version>`; build the initial version from the registry at open; remove the lazy registry lookup from `get_root`
- [ ] 4.4 Pin per call in `Database::get`, `data`, `order` and `query`; capture the pin in the `collect` and `collect_prefix` streams
- [ ] 4.5 Replace `Snapshot` with the pinned `Arc<Version>` taken in `TransactionBuilder::start`; set `start_timestamp` from its `ts`; route all transaction reads through it rather than through `Database`
- [ ] 4.6 Add the background reclaimer: remove `Garbage::Node` from the cache and free its page; walk and free `Garbage::Subtree`; cache removal only for in-memory databases
- [ ] 4.7 Interim commit path: one commit mutex; apply every name, publish one version, attach the retired garbage to the superseded version
- [ ] 4.8 Add the live version count, the oldest pinned timestamp and its lag, and the unreclaimed node count to `DatabaseStats`
- [ ] 4.9 Remove `Epoch` and `GcCandidate`
- [ ] 4.10 Test: transactions do not see later commits and reads repeat; a reader never sees part of a commit; an open `collect` stream yields exactly its pinned version while commits split, merge and kill along its path; retired nodes survive until the last pin that can reach them drops; dropping a pin `10^5` versions old does not recurse; update tests that assumed transactions read committed data from the live tree

## 5. Commit pipeline

- [ ] 5.1 Add the sequencer (`tokio::sync::Mutex`) holding the commit timestamp counter, the mark map (`u64` to `TransactionTimestamp`), the per-commit mark history and the baton slots; reuse `TransactionTimestamp` for commit timestamps
- [ ] 5.2 Compute `Point`, `Desc` and `Kill` marks per commit, deduplicated, before entering the sequencer; inside it, validate them by lookup (skipped under `Overwrite`), record them by insert, and prune records at or below the oldest pinned timestamp; no hashing or WAL record construction under the lock
- [ ] 5.3 Remove `committed_writes`, `validate_no_conflicts`, `record_commit`, `validate_and_record` and `cleanup_old_commits`
- [ ] 5.4 Send the commit's WAL batch from inside the sequencer so log order equals timestamp order
- [ ] 5.5 Add per-name batons: swap in a `oneshot` per name under the sequencer; after it, await the previous baton for the latest root, apply, then send the new root on, or the error
- [ ] 5.6 Add the publisher: completed commits keyed by timestamp, publication of the contiguous run as one version, a `watch` of the published timestamp; `commit` returns once its timestamp is published
- [ ] 5.7 Wait for the WAL fsync before publishing under `OnCommit` and `Immediate` only; publish right after the apply for `Periodic`, `Relaxed` and in-memory databases
- [ ] 5.8 Run every stage after the sequencer in a spawned task, so dropping the commit future cannot stall a baton or leave a gap in publication
- [ ] 5.9 Add `StorageError::Poisoned`; poison on an engine failure (WAL write or fsync error, error from `BTree::apply`) after a timestamp is assigned; fail later commits; keep published versions readable
- [ ] 5.10 Make `Database::set`, `kill` and `increment` on locals implicit commits (no validation, marks recorded, no WAL, no wait for their own durability), published in timestamp order like every other commit
- [ ] 5.11 Evaluate an implicit `increment` after its baton delivers the latest root and before the apply: read the value with `get_at` on that root, compute it with `Value::increment`, then apply it as `Op::Set`; when `Value::increment` fails, send the delivered root on unchanged, complete as an empty commit (no root updates, no garbage), return the error to the caller, and do not poison
- [ ] 5.12 Remove `set_with_txn`, `kill_with_txn`, `flush_with_txn`, the registry write in `update_root`, and the per-commit flush; until group 6 lands, the data file is written only by `close`, `flush` and `Drop`
- [ ] 5.13 Test: same-key conflicts; every kill conflict scenario in the `commit-pipeline` spec; `Overwrite` records; disjoint keys of one global commit concurrently and are both visible; a same-global apply does not wait for the previous commit's fsync (inject a delay); WAL order equals timestamp order; out-of-order completion publishes in order (inject a delay); a dropped commit future still publishes and later commits proceed; an injected fsync error poisons; `100` concurrent local increments sum to `100`; an implicit increment of a string local fails with `WrongValueType` and of `i64::MAX` with `IntegerOverflow`, each leaving the value unchanged, the database unpoisoned and later commits to the same local working; concurrent increments around a `set` to a string fail only after it; a local `set` behind a delayed global fsync in the same `Database` is not visible before that commit is published

## 6. Checkpointing

- [ ] 6.1 Superblock version `2`: two slots at pages `0` and `1`, each with a generation, the image's WAL sequence and a checksum; open selects the newest valid slot; version `1` data files are rejected
- [ ] 6.2 Split the allocator state into `live` and `image` bitmaps: allocate only pages clear in both; freeing clears `live` only
- [ ] 6.3 Write the registry chain, bitmap pages and indirect pages to fresh pages on every checkpoint, and free the previous image's metadata pages after the superblock switch
- [ ] 6.4 Implement `checkpoint()` under a checkpoint mutex: pin the current version; walk the dirty nodes reachable from its global roots and write them; compute `image' = written | new_meta | ((image - old_meta) & live)`; write the registry and bitmap; fsync; write the inactive slot; fsync; update `image`; mark written nodes clean; `WalWriter::checkpoint(seq)`; unpin
- [ ] 6.5 Add the background checkpointer: WAL bytes (`64 MiB`), dirty pages (`16384`) and interval (`60` seconds) triggers as `DatabaseBuilder` options; counters updated on publish wake it; the interval does nothing when nothing was published; triggers during a checkpoint coalesce into one more
- [ ] 6.6 Route `Database::flush`, `close` and `Drop` through `checkpoint()`; make `dump` checkpoint and hold the checkpoint mutex until the archive is written
- [ ] 6.7 Recovery: load the image from the selected slot into the initial version and both bitmaps; replay committed transactions whose records follow the slot's WAL sequence, in log order, through `BTree::apply`; set the initial version's `seq`
- [ ] 6.8 Move the data file's `read_exact_at`, `write_all_at` and `sync_all` calls into `spawn_blocking`
- [ ] 6.9 Make `DatabaseReconfigure::apply` read the active superblock slot
- [ ] 6.10 Test: kill the process (or abort the checkpoint) after each checkpoint step and reopen without loss; a checkpoint writes only dirty reachable nodes; locals are never written; pages of the image are not reused before the next checkpoint while fresh pages are; WAL files before the checkpoint are deleted; recovery skips transactions the image contains, including after a crash between the switch and the WAL `Checkpoint` record; a dump taken during writes opens consistently; a commit performs no data file write or fsync

## 7. Documentation and measurement

- [ ] 7.1 Update `docs/concepts.org` and `docs/operations.org`: snapshot reads, `collect` streams pin their version, kill conflicts, kill ordering within a transaction, commit timeouts, poisoning and why a failed `increment` does not poison, and that local writes in a `Database` that also holds globals are published behind earlier global commits, so latency-sensitive embedded users should keep locals in a separate in-memory `Database`
- [ ] 7.2 Add a benchmark of `N` concurrent transactions writing disjoint keys of one global, and one of `N` writing different globals
- [ ] 7.3 Run the full benchmark suite on `master` and on this branch, and record both sets of results in this change directory
- [ ] 7.4 Run `cargo test`, `cargo clippy` and `openspec validate mvcc-parallel-transactions`
