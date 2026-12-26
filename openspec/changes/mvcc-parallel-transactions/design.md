## Context

A commit today (`Transaction::commit`, `transaction.rs`) validates its write set under one global lock, then streams its writes into the shared B-tree key by key through `Database::set_with_txn` and `kill_with_txn`, then flushes. As a result:

- **No isolation**: every mutation goes through `NodeCache::modify` (`Arc::make_mut` on the `DashMap` entry), so any reader of the same tree can observe a partially applied commit. Transaction reads call straight into `Database` (`Transaction::get` calls `self.db.get`), so they read the live tree. `Snapshot` is always constructed empty and is never read.
- **Unsafe concurrent commits**: commits to the same global race on splits, merges and root updates.
- **Expensive commits**: each `set` does a `get_internal` descent only to log `old`; each `kill` collects its whole subtree to log one `KillEntry` per entry; each commit runs `flush_with_resolver`, which writes every dirty page, the whole bitmap and the registry chain, then fsyncs the data file.
- **Unbounded recovery**: nothing calls `WalWriter::checkpoint`, so the WAL is never truncated and every open replays the full history.
- **Torn images**: flushes overwrite node pages, the registry and the single superblock in place; a crash mid-flush can leave an image that logical WAL replay cannot repair.
- **Unbounded memory**: `NodeCache` is a `DashMap` that never evicts. Every node created or loaded stays resident until the tree deletes it, and `max_memory_bytes` is stored in the metadata page and passed to `BTreeBuilder` but never enforced. One full `collect` over a large global loads all of it for good, so a database cannot be larger than RAM.
- **Nodes that cannot be written**: a node is exactly one page, and `encode_node` fails with "node too large for page" when its encoding does not fit. Nothing limits key or value size on write, so a few large values in one node make it unwritable.
- **Stored prefix entries**: the tree stores an entry not only for every key that has a value, but also for every proper prefix of such a key, so that `data` can read a stored `has_descendants` flag. Setting `^A{1,2,3}` calls `BTree::set_internal`, which first calls `ensure_ancestors`: for `{1}` and then `{1,2}`, it looks the prefix up and either inserts a value-less entry with `has_descendants = true` (`NodeData::with_descendants`) or sets the flag on the existing entry through `update_descendants_flag`. Every kill that removes something ends in `update_ancestors_after_kill`, which looks up every proper prefix of the killed key again, scans for remaining descendants with `has_any_descendants`, and then sets the flag, clears it, or deletes the entry. The flags are derived state that every write path must keep consistent, and the kill path already recomputes them by scanning. Under copy on write, each of these extra lookups and writes would also copy a path.
- **Write buffer bug**: `kill` leaves buffered descendant writes in place, so `set ^A{1,"x"}` followed by `kill ^A{1}` keeps `^A{1,"x"}`, both inside the transaction and after commit. A `set` of the killed key itself replaces the buffered kill, so `kill ^A{1}` followed by `set ^A{1}` keeps `^A{1,"y"}` after commit.
- **No point delete**: there is no way to remove a key's value while keeping its descendants. `WriteOp::Delete` exists in the write buffer, but nothing constructs it, and every path that matches on it treats it as a kill.

`collect` is the iteration primitive and already runs on `Cursor`. Long-lived `collect` streams are normal: the server forwards them as NDJSON at the client's pace.

RUMPS is not in production, and no databases exist that must survive this change. It therefore breaks the current WAL and data file formats on purpose: both change in place, their format versions are not bumped, and files written before this change are neither detected nor migrated.

## Goals / Non-Goals

**Goals:**

- Snapshot isolation for transactions; every read, transactional or not, sees whole commits only
- `collect` streams are consistent snapshots for their entire lifetime
- Commits whose write sets do not conflict all succeed, whether they target the same global or different ones; their applies run in parallel across names and one at a time within a name, each overlapping the WAL fsync of the commits before it (Decision 10)
- Commit cost of one WAL append per commit and one fsync per group of commits, with no data file writes on the commit path
- An on-disk image that is never torn, and recovery that replays only the WAL written since the last checkpoint
- Node memory on a disk-backed database bounded by `max_memory_bytes`, whatever the size of the database and however long pins are held
- Every node can be written to disk; key and value sizes are bounded when they are written, not discovered at a checkpoint
- The tree stores only keys that have a value; prefix entries, the `has_descendants` flag and every function that maintains them are deleted, not converted to copy on write (Decision 20)
- `delete` removes the value at one key and leaves its descendants, in transactions, on locals, and through the server and client (Decision 21)
- The tree's algorithms are otherwise unchanged: a pure B-tree with values in internal nodes, the same search, split, merge and rebalance code and the same collation. Besides Decision 20 and generalizing `remove_prefix_range` to a key range (Decision 21), only the page format changes, so that a node can be larger than a page (Decision 18)

**Non-Goals:**

- Serializable isolation; write skew remains possible
- A write-optimized tree (B-epsilon tree); revisit only if measurements show node copying or reclamation dominates
- Byte-budgeted node capacity; overflow extents make every node fit (Decision 18), and the default `min_degree` is tuned by measurement instead (task `10.3`)
- Out-of-line storage for large values (see Decision 18)
- Per-session memory quotas for locals in the server; the server's limit covers all sessions together
- Reclaiming pages leaked by a crash (see Follow-ups)
- Faster `order` and `query`
- Reading WAL or data files written before this change (see Context)

## Decisions

### 1. Copy on write by shadowing on descent

No operation modifies a node that a published version can reach. Write paths obtain mutable nodes only from an `ApplyCtx`:

```rust
pub(crate) struct ApplyCtx {
    owned: HashMap<NodeId, Node>,
    retired: Vec<Garbage>,
    freed: Vec<NodeId>,
}

pub(crate) enum Garbage {
    Node(NodeId),
    Subtree(NodeId),
}
```

Descending for a write, each node on the path is shadowed: when the child is not owned, it is cloned to a fresh `NodeId`, the owned parent's child pointer is rewritten to the clone, and the original is retired. Owned nodes are then mutated in place, so the existing algorithms (`set_at_node`, `split_child`, the merge and rebalance helpers, `remove_prefix_range`) keep their structure and only change how they obtain a `&mut Node`. `ApplyCtx::modify` fails for a node that is not owned, which turns a missed conversion into a test failure instead of a data race. `NodeCache::modify` and `try_modify` are removed.

Owned nodes live in the `ApplyCtx`, not in the node cache, while the apply runs; reads within the apply check `owned` before the cache. When the apply finishes, its owned nodes enter the cache as dirty nodes and are never mutated again. The cache therefore only ever holds immutable nodes, which is what lets eviction and spilling (Decision 19) run without coordinating with applies.

**Why**: path copying is the standard way to get immutable versions from a B-tree, and shadowing on descent converts the existing code mechanically. Ownership lasts for the whole apply, so a commit copies each node it touches once: `1000` writes into one leaf copy that leaf and its ancestors once.

**Alternatives**: an undo log keeps in-place mutation but makes every reader reconstruct its version; copying a path per key allocates `O(height)` nodes per write, nearly all of them garbage before the commit ends.

### 2. One apply per name per commit

`BTree::apply(root: Option<NodeId>, ops: impl IntoIterator<Item = (Key, Op)>, ctx: &mut ApplyCtx) -> Result<Option<NodeId>>` applies one commit's operations for one name in key order and returns the new root, or `None` when the tree became empty. `Op` is `Set(Value)`, `Kill` or `Delete` (Decision 21). None can fail because of what it carries, so every error `apply` returns is an engine failure, which Decision 12 relies on; `increment` is evaluated before the apply, not inside it (Decision 13). A `Set` writes only the entry at its own key, a `Delete` removes only the entry at its own key, and a `Kill` removes only the entries under its own key; none looks up or writes any other key (Decision 20), so there is no per-batch bookkeeping of prefixes.

Key order is correct because the write buffer holds at most one operation per key and a kill has already removed every buffered write it supersedes (Decision 7): `kill ^A{1}` sorts before `set ^A{1,"x"}`, and that set is in the buffer only if it came after the kill. A `KillSet` at `k` (Decision 7) is passed to `apply` as `Kill` at `k` followed by `Set` at `k`, so `ops` may hold two operations at one key, the kill first; both sort before every write beneath `k`, which the buffer holds only if it came after the kill.

### 3. Retirement, not deletion

Removing a node from a tree retires it:

- a shadowed original, a merged-away sibling or a collapsed root that is not owned becomes `Garbage::Node`
- a subtree unlinked by a kill becomes `Garbage::Subtree(root)` without being walked; when its root is owned, the owned part is walked and freed and each unowned child below it is retired as a subtree. Owned nodes always form a connected top part of the tree, since a node is shadowed only after its parent
- an owned node that the same apply discards is never retired, because no reader has seen it; it is recorded in `freed` and its page released when the apply finishes, not where it is discarded, so that the allocator cannot hand the page back to a later `create` of the same apply while a node the apply unlinked still points to it

The kill path no longer walks the subtree it unlinks, so a kill costs its boundary paths, not the size of the subtree.

An apply that fails frees the other way around: every page it allocated goes back, and nothing it retired is freed. Nothing published can reach a node it created, since a node is shadowed only after its parent and the root pointer changes only on publication, while every retired node is still reachable from the published root, so the tree the apply started from is left exactly as it was.

### 4. Published versions

Committed state is a chain of immutable versions:

```rust
pub(crate) struct Version {
    ts: TransactionTimestamp,
    seq: Option<WalSequence>,
    roots: imbl::OrdMap<Name, NodeId>,
    next: OnceLock<Arc<Version>>,
    garbage: Mutex<Vec<Garbage>>,
}
```

`ts` is the timestamp of the last commit included, and `seq` the WAL position of the last logged commit included. A version includes every commit with a timestamp `<= ts` and none above. `Database` holds the current version in an `ArcSwap<Version>`, replacing `Arc<RwLock<BTreeMap<Name, NodeId>>>`. The root map is a persistent map, so publishing touches `O(log n)` entries rather than cloning one per name. The initial version is built from the registry at open, so reads never fall back to the registry.

`TransactionTimestamp` becomes the commit timestamp: a transaction's `start_timestamp` is the `ts` of the version it pinned, and its commit timestamp is assigned by the sequencer (Decision 9).

### 5. Pins, and why the chain makes reclamation safe

A pin is an `Arc<Version>`; taking one is a single `ArcSwap::load_full`, with no lock and no work per name.

When a version is superseded, the publisher gives it the garbage of the commits newly published, then a strong reference to its successor in `next`. Older versions therefore keep newer ones alive, never the reverse, and a version is dropped only when no reader holds it **and** every older version has been dropped. Its garbage consists of nodes reachable from it, or from older versions, but not from its successor, so at that moment no reader can reach any of them, and the garbage goes to the reclaimer.

This needs no epochs, no watermark scan and no diff walk; the commit already knows which nodes it retired. `Drop` hands garbage over with a channel send and releases a run of successors iteratively, never recursively, so a reader that pinned a version `10^5` commits ago cannot overflow the stack when it lets go. The same loop records the timestamp of the first successor still alive: the oldest pinned timestamp, which prunes conflict tracking (Decision 8).

### 6. Who pins, and for how long

- A transaction pins at `TransactionBuilder::start` and holds the pin until commit, rollback or drop. `get`, `data`, `order`, `query` and `collect` resolve against that version merged with its write buffer.
- `Database::get`, `data`, `order` and `query` pin for the duration of the call.
- `Database::collect`, `Transaction::collect` and `Database::entries` streams own a pin and hold it until the stream ends or is dropped.

**A stream's pin is part of its state, not its type.** A pin is an `Arc<Version>` (Decision 5); it has nothing to do with `std::pin::Pin`. A stream moves its pin into its own state when it is created, so pinning does not change what `collect` returns: `Database::collect` still returns `Result<impl Stream<Item = Result<(Key, Value)>> + Send + '_>`, and `Transaction::collect` keeps its signature, with the same item type. The `'_` still borrows the `Database` to reach the node cache; the version is owned, not borrowed, so it adds no lifetime. Both functions already box the stream (`.boxed()`) before returning it, which keeps the returned type `Unpin`, so callers poll it with `StreamExt::next` and chain `map`, `try_filter`, `take` or `try_collect` on it without `pin_mut!` or `Box::pin`. A `Transaction::collect` stream holds its own reference to the transaction's version, so dropping or exhausting the stream never releases the transaction's pin.

**The tree only carries the pin.** `BTree::entries_at` takes the pin as an opaque type parameter and never reads it, so `btree.rs` does not depend on `version.rs`, which already depends on `btree::Garbage`. Where the pin lives is what decides when it is released, and it lives in `CollectState`, so making it opaque costs nothing: `Database::entries` is the one place that decides a pin is an `Arc<Version>`, and a `BTree` test that wants a stream passes `()`.

**A stream releases its pin when it ends.** The state a stream moves to once it has yielded its last item (`CollectState::Done` today) holds no `Arc`, so a finished stream that is still alive holds back no reclamation. A stream that has not ended holds its pin until it is dropped, even when nothing polls it, and so does any combinator that wraps it: `s.take(10)` stops pulling after `10` items but keeps the inner stream, and with it the pin, until the `Take` is dropped. That is ordinary ownership, not something to work around; the oldest pinned timestamp in `DatabaseStats` (Decision 14) makes a stream kept alive by mistake visible.

**Long-lived streams pin for their whole lifetime.** This is the fastest option: each step is a plain cursor advance, with no version checks and no re-seeks. It is also the most correct: a stream is a consistent snapshot, so it never mixes two commits, never skips or repeats a key across a concurrent split, and never reads a freed node. The cost is space: while a stream is open, every node retired after its version stays allocated. That is the usual MVCC trade-off; it is bounded by the stream's lifetime, and diagnostics (Decision 14) make a stuck stream visible. On a disk-backed database the retained nodes need not stay in memory: they are evicted or spilled like any other node and reloaded if the stream reaches them (Decision 19), so a long pin holds disk space, not memory.

**Alternatives**:

- *Re-seek on change*: on each step, detect that the root moved and re-seek after the last yielded key on the newest version. Nothing is held back, but a stream becomes a mix of versions, every step pays a check, and each step still needs a pin.
- *Lease with re-pin*: pin for a bounded time, then re-pin and re-seek. The stream is a snapshot only per lease, and the policy needs tuning.

### 7. A kill removes the buffered writes it supersedes

`Transaction::kill(name, key)` removes the buffered entries for that name at `key` and beneath it, then inserts `KillSubtree` at `key`. A key sorts directly before its descendants, so `key` and its descendants form one contiguous range of the name's `BTreeMap<Key, WriteOp>`, ending at the last key that starts with `key`, and this is a range removal. `key.prefix_upper_bound()` does not bound that range: when the last subscript of `key` has no successor (`true`, `+inf`, `char::MAX` or any JSON subscript), it drops that subscript and increments the one before, so the range up to it also holds siblings of `key`, as `[{1,true}, {1,true}.prefix_upper_bound())` holds `{1,5}`. The end of the range is found by `starts_with`, as `remove_prefix_range` already does in the tree. A later `set` under the killed key is simply buffered after it. Reads in the transaction hide snapshot entries under a buffered kill of any prefix, and buffered writes are no longer visible unconditionally. `WriteOp::Delete` is kept for `delete` (Decision 21): a buffered delete hides only the snapshot entry at its own key, never entries beneath it, and a kill removes it like any other buffered write in its range.

**A write at the killed key itself.** A `set` of `k` after `kill k` cannot simply replace the buffered `KillSubtree`, since that would make the snapshot entries beneath `k` visible again and keep them after commit. `WriteOp::KillSet(Value)` records both facts: the subtree at `k` was killed, and `k` was then given a value. `set` buffers `KillSet` in place of a `KillSubtree` or `KillSet` at its key, and `Set` otherwise; `increment` goes through `set`. A `delete` of `k` buffers `KillSubtree` in place of a `KillSubtree` or `KillSet`, since the kill already removed the value, and `Delete` otherwise (Decision 21). `kill` is unchanged, and removes a `KillSet` in its range like any other buffered write. These rules cover every sequence of operations at one key, so the buffer still holds at most one operation per key (Decision 2). Reads treat a `KillSet` as a `Set` at its own key and as a kill for every key beneath it.

**Reads skip killed subtrees.** Every read but `get` is one merge of the name's buffer with the snapshot, so they cannot disagree. Each name's buffer also indexes its outermost kills (`KillSubtree` and `KillSet` keys that no other buffered kill covers); they are disjoint, so the kill covering a key, if any, is the greatest indexed key at or below it. When the snapshot reaches an entry under a buffered kill, the merge reopens it after the killed subtree: forward with `Cursor::seek(Seek::Past(k))`, the first key after `k` and every key that starts with it, and in reverse by ending the scan at `k`, so that it reopens at the last key below it. The entries a kill hides cost a constant, not the size of the subtree: the one entry that triggered the reopen, and in reverse `k` itself, which the reopened scan reaches and then rejects as its own excluded end bound. A snapshot entry costs one lookup among the indexed kills and nothing when there are none, and the buffer is read within the scan's bounds, plus the writes under `prefix + [after]` that `order` steps over. `data(k)` is the first two entries with a value at or under `k`, `query` the first one after `after`, and `order` the first one under `prefix` after the subtree of `prefix + [after]`.

**Why**: this fixes the ordering bug without recording an order. Nothing downstream needs to reason about kill versus descendant order within one commit.

**Alternatives**: a second ordered map of kills, merged ahead of the sets at equal keys (every read and the commit merge two maps); a `kill` flag on `WriteOp::Set` (the same information as `KillSet`, but a match on `Set(_)` silently ignores it).

### 8. Conflict detection with kill-aware marks

First committer wins, as today, but kills now conflict with writes beneath them. Each operation produces 64-bit marks, hashes of `(kind, name, key)`:

| Operation | Checks | Records |
|---|---|---|
| `set k` | `Point(k)`; `Kill(p)` for each proper prefix `p` of `k` | `Point(k)`; `Desc(p)` for each proper prefix `p` |
| `delete k` | `Point(k)`; `Kill(p)` for each proper prefix `p` | `Point(k)`; `Desc(p)` for each proper prefix `p` |
| `kill k` | `Point(k)`; `Desc(k)`; `Kill(p)` for each proper prefix `p` | `Point(k)`; `Kill(k)`; `Desc(p)` for each proper prefix `p` |

A `KillSet` (Decision 7) checks and records the marks of a `kill` of its key, which include every mark a `set` of that key checks and records. A check fails when the mark was recorded with a timestamp above the transaction's `start_timestamp`. Writes never check `Desc`, so two writes under the same parent never conflict; a kill conflicts with any concurrent write or kill beneath or above it. Marks are deduplicated per commit, so `1000` writes under `^A{123}` record one `Desc` mark per ancestor, and a write costs `O(depth)` hash operations.

**Why change the default**: when a kill and a concurrent write beneath it both commit, one silently clobbers data the other never saw: either the kill deletes a write it did not see, or the write resurrects part of a subtree the kill removed. Under snapshot isolation a kill writes every key in its range, so this is a write-write conflict. Hierarchical marks detect it with point lookups only, with no key ranges on the commit path.

`ConflictStrategy::Overwrite` skips the checks but still records, so other transactions still conflict with it. Records whose timestamp is `<=` the oldest pinned timestamp are pruned, since no open transaction can conflict with them. A hash collision causes a spurious abort, never a lost update.

**Alternatives**: retaining each committed transaction's key set and scanning recent commits (today: `O(recent commits * write set)` under one lock); an interval structure for kill ranges (needs ranges on the commit path; marks need none); kill conflicts as an opt-in strategy (leaves the default silently losing data).

### 9. The sequencer: one short ordering point

A commit with writes first computes its check and record marks (Decision 8), deduplicated, and builds its WAL records, all outside any lock. Neither depends on the commit timestamp: `TxnCommit` carries only the `txn_id`. It then enters a single `tokio::sync::Mutex`, the sequencer, and while holding it:

1. looks up its check marks, unless its strategy is `Overwrite`
2. takes the next commit timestamp
3. inserts its record marks and prunes records at or below the oldest pinned timestamp
4. sends its prebuilt WAL records, its writes followed by `TxnCommit`, to the WAL task as one batch, when it wrote a global and the database is on disk
5. takes its place in the apply order of every name it writes (Decision 10)

The section is one map lookup and one insert per deduplicated mark, pruning amortized over the commits that recorded the pruned marks, and one channel send. Nothing is hashed and no record is built while the lock is held, so a commit of `10^5` writes holds it for map operations only. Since the WAL send happens under the lock that assigns the timestamp, log order equals timestamp order, and recovery replays commits in the order they were applied. A read-only transaction never enters it.

**Why serial**: commits are already serialized at the log append, so validating in the same section costs little and makes check-and-record atomic without per-key locks or undoing partially recorded marks after an abort. Concurrent sharded validation needs one of those, and the order still has to be imposed at the log.

### 10. Applies run in parallel across names, in order within a name

Each name has a baton. Inside the sequencer, a commit swaps a fresh `oneshot` into the baton slot of each name it writes and keeps the receiver it replaced. After the sequencer it awaits that receiver, which delivers the latest applied root for the name (with no earlier commit in flight, the published root), applies its batch with `BTree::apply`, and sends the result through its own baton.

**A baton carries an error in place of a root.** A commit that fails after the sequencer must still release the successor of every name it holds a baton for, or those names stall for good. It applies its names one at a time and stops at the first failure: that name's baton carries the error, and the names it never reached carry the root their own baton delivered, unchanged. A commit that receives an error on a baton it awaited fails with `StorageError::Poisoned` and forwards `Poisoned` on each of its own batons, which needs no clone; `StorageError` is not `Clone`, and the original error belongs to the commit that produced it. Poisoning (Decision 12) is what stops later commits; the baton only keeps a name's apply order from deadlocking behind a commit that never sends.

Commits to different names apply concurrently. Commits to the same name apply in timestamp order, each on the result of the previous one, so the outcome is exactly what WAL replay produces. Applying on the latest root rather than the snapshot root is correct because validation has already excluded conflicting writes, and a batch is applied, not compared. An apply does not wait for the WAL fsync; it overlaps it. An applied root is invisible to readers until published.

Within one name, then, the parallelism is in committing, not in applying: concurrent commits with disjoint write sets all succeed, and each apply overlaps the fsync of the commits before it, but the applies themselves run one at a time. That is acceptable because an apply is in-memory and copies each node it touches once (Decision 1), while the fsync it overlaps costs far more; task `10.2` measures it.

### 11. Publication in timestamp order, after durability

After applying, a commit waits for durability according to `SyncMode`: under `OnCommit` and `Immediate`, for an fsync covering its records, shared with every commit in the same group; under `Periodic` and `Relaxed`, not at all. It then hands `(ts, root updates, garbage, seq)` to the publisher. The publisher keeps completed commits in a map and publishes the contiguous run that follows the current version as one new version. `Transaction::commit` returns once its timestamp is published, so every later pin sees it.

Under `OnCommit` readers never see data that is not durable, and every version is a prefix of the commit order, which is what makes `start_timestamp` a valid conflict threshold. In-memory databases publish right after the apply.

**Trade-off**: a small commit can wait for a large commit with an earlier timestamp on another name to finish its apply. Applies are in-memory, and prefix publication is what gives transactions a consistent view across names.

### 12. Cancellation safety and poisoning

Everything after the sequencer runs in a spawned task, and `commit` awaits it. Dropping the commit future, for example when `TransactionBuilder::timeout` fires, neither stalls a baton nor leaves a gap in publication. The caller then does not know whether the commit happened, which is inherent to timeouts.

An engine failure after the timestamp is assigned (a WAL write or fsync error, or an error from `BTree::apply`) poisons the database: that commit and every later one fail with a new `StorageError::Poisoned`. Published versions remain readable, and the WAL is the source of truth on reopen. Continuing would let the in-memory trees diverge from what recovery rebuilds.

An error caused by the caller's input never poisons. After the sequencer, the only such error is a failed implicit `increment` (Decision 13), which completes as an empty commit and returns its error to the caller alone. Every other input error is raised before the sequencer: `Transaction::increment` evaluates against the snapshot and buffers a `Set`, and no `Op` can fail in the apply (Decision 2).

### 13. Local writes outside transactions are implicit commits

`Database::set`, `delete`, `kill` and `increment` on locals go through the sequencer (no validation, marks recorded, no WAL), the baton and publication, without waiting for their own durability. This makes `collect` over a local a snapshot like any other.

**Increment is evaluated between the baton and the apply.** Once its baton delivers the latest root for the name, an implicit `increment` reads the current value from that root, computes the new value with `Value::increment`, and applies it as `Op::Set`. The baton orders every apply to the name, so concurrent increments never lose updates, and no lock is held across the read. This replaces the `roots` write lock that `increment` holds today.

**A failed increment does not poison.** `Value::increment` fails with `WrongValueType` when the current value is not numeric and with `IntegerOverflow` on overflow. Both are caller errors, and they are detected before any node is copied. The commit then sends the root it received on its own baton unchanged, completes as an empty commit (no root updates, no garbage), so its timestamp leaves no gap in publication, and returns the error to its caller. Nothing was logged and no node was modified, so the in-memory trees still match what recovery rebuilds. Its marks stay recorded, which can cause a spurious conflict for a concurrent transaction writing the same local key, never a lost update. This matters most in the server, where every session's locals share one in-memory `Database` (`Manager::locals_db`); poisoning it would break locals for every session.

**Locals share the publication order with globals.** Commits are published in timestamp order (Decision 11), so when locals and globals share a `Database`, an implicit local commit sequenced after a global commit that is waiting for its `OnCommit` fsync is published only after that fsync. A local write never waits for its own durability, but it can wait for an earlier global commit's. Publishing it out of order would break the prefix property that makes `start_timestamp` a valid conflict threshold. The server is unaffected, since its `locals_db` is a separate in-memory `Database` whose commits never wait for an fsync; embedded users who need consistently low local write latency should do the same. See Follow-ups for an independent publication order for locals.

### 14. Diagnostics

`DatabaseStats` gains the number of live versions, the oldest pinned timestamp and its lag behind the current one, and the number of retired nodes and of retired subtrees not yet reclaimed; a subtree a kill unlinked counts as one, since nothing walks it before the reclaimer does. It also reports node memory (Decision 19): resident bytes and the budget, dirty bytes, and counts of evictions, spills and backpressure waits.

### 15. Redo-only WAL, one append per commit

- `WalRecord::Set` drops `old`; recovery never used it, and capturing it costs a descent per write
- `WalRecord::KillEntry` becomes `Kill { txn_id, name, key }`, replayed through `BTree::apply`
- A buffered `KillSet` (Decision 7) is logged as a `Kill` record followed by a `Set` record for its key, adjacent in the commit's batch, so replay applies them in the order `apply` does
- `WalRecord::Delete { txn_id, name, key }` logs a `delete`, replayed through `BTree::apply` as `Op::Delete` (Decision 21)
- `WalWriter::append_batch(Vec<WalRecord>) -> Result<WalSequence>` sends one command per commit and returns the sequence of its last record; a commit's records are contiguous in the log

### 16. Checkpoints write shadow images

Commits never write the data file. A checkpoint makes a version durable as a new image without touching the previous one, so a crash at any point leaves the last image intact.

**Invariant**: a page referenced by the durable image is never written until another image is durable.

- **Two superblock slots** (pages `0` and `1`), each holding a generation, the WAL sequence of the image, the registry and bitmap locations, and a checksum. Open uses the valid slot with the higher generation; a checkpoint writes the other one.
- **Two allocation bitmaps in memory**: `live` (pages in use in memory) and `image` (pages the durable image references). A page is allocatable only when clear in both. Freeing clears `live` only, so a page of the image becomes reusable after the next checkpoint, while a page allocated and freed between checkpoints is reusable at once; most garbage is the latter.
- **Metadata is copied too**: the registry chain, bitmap pages and indirect pages go to fresh pages each checkpoint; the previous image's metadata pages are freed after the switch.

`checkpoint()`, serialized by a checkpoint mutex:

1. Pin the current version `V`.
2. Walk from `V`'s global roots, descending only into nodes whose first page is not in `image`, and collect the pages of every node visited into `W`. Write each visited node that is not yet on disk; a node that was spilled (Decision 19) is already on disk and is not written again, and one whose spill is in flight is waited for. A node in `image` was reachable from the image's version and is immutable, so its whole subtree is in `image` too, and the walk visits only nodes created since the last image. A spilled internal node that has been evicted is read back so the walk can descend through it.
3. Compute `image' = W | new_meta | ((image - old_meta) & live)`. This covers every page reachable from `V`, and possibly garbage still pinned by older readers, which a later checkpoint drops. Spilled pages that `V` does not reach, such as those of locals or of garbage, are not in `W` and stay out of the image.
4. Write the registry (`V`'s globals only; locals are never written) and the bitmap to fresh pages, then fsync the data file. The fsync also covers every earlier spill write.
5. Write the inactive superblock slot with the next generation and `V.seq`, then fsync.
6. Set `image = image'`, free the old metadata pages and mark the written nodes clean.
7. Call `WalWriter::checkpoint(V.seq)`, which rotates the WAL and deletes archived files at or before `V.seq`, then drop the pin on `V`.

**Triggers**: a checkpoint runs on `Database::flush`, `close` and `Drop`, and in the background when the first of these thresholds is reached. Each is a `DatabaseBuilder` option:

| Trigger | Default | What it bounds |
|---|---|---|
| WAL written since the last checkpoint | `64 MiB` | Recovery time. Replay is logical (every record goes back through `BTree::apply`), so it costs more per byte than physical redo; `64 MiB` is on the order of a million small writes, a few seconds of replay. It also matches the default WAL file size, so about one WAL file is live. |
| Pages allocated since the last checkpoint | `16384` (`64 MiB` of `4 KiB` pages) | File growth and checkpoint burst size. Each new node replaced a page of the image that cannot be reused until the next checkpoint, so the file can grow by about this much between checkpoints. Spilled nodes count too: they are written, but are not part of an image yet. |
| Interval | `60` seconds | Recovery time and garbage retention under a trickle of writes that reaches neither threshold. |

The counters are updated on publish, and crossing a threshold wakes the checkpointer. Triggers that fire during a checkpoint cause at most one further checkpoint. The interval trigger does nothing when nothing has been published since the last checkpoint. These defaults are a starting point; task `10.3` measures them.

`dump` checkpoints and holds the checkpoint mutex while it archives, so the archive is one image. Blocking file calls (`read_exact_at`, `write_all_at`, `sync_all`) move to `spawn_blocking`.

**Alternatives**: writing pages in place behind one superblock (today; torn images); a double-write buffer (every page written twice); flushing on every commit (what this change removes).

### 17. Recovery

Open selects the newest valid superblock slot, loads its bitmap into both `live` and `image`, builds the initial version from its registry, and replays every committed transaction whose records follow the slot's WAL sequence, in log order, with one `BTree::apply` per name per transaction. The superblock, not the WAL's own `Checkpoint` record, decides where replay starts: a crash between the superblock switch and the WAL truncation must not replay commits the image already contains. Under `OnCommit`, recovery rebuilds exactly the published state, because publication follows the fsync and log order is commit order. Replay is subject to the same memory budget as normal operation: the nodes it creates are dirty and are spilled under pressure (Decision 19). Pages spilled before a crash are not in the persisted bitmap, so they are free after reopening.

### 18. Every node can be written to disk

Eviction is only possible for a node that can be written, and under this design a node that cannot be written would also make every checkpoint fail, so the WAL could never be truncated. Today a node is exactly one page, and nothing stops it from outgrowing one. Two changes close this.

**Overflow extents.** A node's `NodeId` still names one page, allocated when the node is created. When the node's encoding is larger than one page's payload, the rest goes to an overflow extent of contiguous pages, allocated the first time the node is written and recorded in its first page's header together with the encoded length. A node is written at most once, so its extent is allocated at most once. Freeing a node frees its first page and its overflow extent; when the extent is not known in memory, as after a reopen, the reclaimer reads it from the first page's header. Most nodes still occupy one page. Overflow pages are allocated, like any page, only where both `live` and `image` are clear, so they obey the shadow invariant (Decision 16).

**Size limits at write time.** An encoded key may be at most `1 KiB`, and an encoded value at most `max_value_bytes`, a `DatabaseBuilder` option defaulting to `1 MiB`. `Database::set` and `Transaction::set` check them before anything is buffered or sequenced, and fail with `StorageError::KeyTooLarge` or `StorageError::ValueTooLarge`; these are caller errors and never poison. `increment` produces a number, which is always within the limit. A node holds at most `2 * min_degree - 1` entries, so its size is bounded: about `5 MiB` with the defaults. The builder rejects a configuration in which a node of maximal size exceeds a quarter of `max_memory_bytes`. Decoding bounds a node by the length stored in its header, not by the configured limits, so lowering `max_value_bytes` never makes existing data unreadable.

**Why extents rather than out-of-line values**: storing large values apart from their node keeps nodes small, but a copied node shares its values with the original, so freeing a retired node must not free them while freeing a killed subtree must. That is a second kind of garbage with its own rules. With extents, "freeing a node frees its pages" stays true. The cost is that a large value makes its whole node large: each commit that copies the node copies the value, and each write of the node writes it. With at most `5` entries per node by default this is bounded, and it can be revisited if large values become common.

### 19. Bounded node memory

`max_memory_bytes` bounds the memory held by nodes. On a disk-backed database it defaults to `512 MiB` and cannot be unlimited. The default is `8` times the `64 MiB` page trigger (Decision 16), so in normal operation checkpoints clean dirty nodes long before eviction has to spill them.

**Accounting.** Each node in the cache is charged an estimate of its heap size (keys, values and child pointers, plus a fixed overhead), computed when it enters the cache. One atomic counter holds the total resident bytes.

**Node states.** Every node in the cache is immutable (Decision 1) and is in one of three states:

- *clean*: an identical copy is on disk, because it was loaded from disk, written by a checkpoint, or spilled. Evicting it only drops the cache entry.
- *dirty*: it exists only in memory. It must be spilled before it can be evicted.
- *spilling*: a write of it is in flight.

**Eviction.** The cache uses CLOCK. Each entry carries an atomic referenced bit. A hit loads the bit and stores it only when it is clear, so reads take no lock, and a hot entry such as a root, which nearly every read reaches, is written once per sweep rather than on every hit. An unconditional store would bounce that entry's cache line between cores on every read and cap read scaling. When the resident total exceeds the budget, the task that pushed it over sweeps the clock: it evicts clean entries whose bit is clear, clears the bit of entries it passes, and queues dirty entries whose bit is clear for spilling. This involves no I/O, so a commit never writes a page.

**Spilling.** A background spiller writes queued dirty nodes in batches through `spawn_blocking`, then marks them clean so the next sweep can evict them. Writing a dirty node is safe at any time, because its pages were allocated where `image` is clear and no checkpoint has written them, so no durable image references them. A spill writes nothing a checkpoint would not write: the checkpoint walk finds the node already on disk and includes its pages in `W` without writing them again (Decision 16). Locals on a disk-backed database are spilled like any other node; they are never part of an image, so their pages are free after a reopen.

**Spills and frees.** A spill must never write pages that have been freed and reused. The reclaimer removes a node's cache entry before releasing its pages, and removing an entry in the spilling state waits for the write to finish.

**Backpressure.** When the resident total is over the budget and a sweep finds nothing clean to evict, tasks that would add nodes to the cache (a load after a miss, or an apply finishing) wait until the spiller has made entries clean. A task never waits when no resident node is evictable or spillable, so a single apply larger than the budget still completes. The resident total can therefore exceed the budget only by the nodes owned by in-flight applies, the nodes readers hold outside the cache (one path per reader), and one spill batch.

**Pins.** A pin keeps a version's nodes allocated, not resident. An evicted node that a pinned reader reaches again is reloaded from its pages, which cannot have been freed while the pin exists (Decision 5). This is what turns "a long pin retains memory" into "a long pin retains disk space".

**In-memory databases** have no disk to spill to, so they can evict nothing. `max_memory_bytes` is unlimited for them by default. When it is set, a commit that sets or increments is rejected with `StorageError::MemoryLimitExceeded` before the sequencer while the resident total exceeds the budget; kills and deletes are always accepted, since they only free memory. This is a caller error and never poisons. The limit is soft: the commits already past the check can exceed it by their own size. The server sets it on its shared `locals_db` from a new `session.locals_max_memory_bytes` option, defaulting to `256 MiB` for all sessions together.

**Alternatives**: LRU (a shared list touched on every hit, so reads would take a lock); a cache crate such as `moka` or `quick_cache` (both bound memory, but dirty nodes must never be evicted, which would need pinning support or a second map, and the spill and free interlock would still be ours); triggering a checkpoint under memory pressure instead of spilling (a checkpoint only cleans nodes reachable from the current version, so dirty garbage held by a long pin and every local would stay resident).

### 20. Only keys with a value are stored

Today the tree stores an entry for every key that has a value **and** for every proper prefix of such a key, so that `data` can read a stored `has_descendants` flag (see Context). This change removes the prefix entries, the flag and all the code that maintains them. The logical model does not change: a key can still have a value, descendants or both, and `data` still reports all four `DataStatus` states. What changes is that "has descendants" is computed when `data` asks for it, instead of being stored and kept up to date by every write.

This lands before the copy-on-write conversion (task group `3`), so the functions listed below are deleted, never converted to `ApplyCtx`.

**What is stored.** A tree entry is a key and its `Value`, and a key has an entry if and only if it has a value. `NodeData` (`value: Option<Value>`, `has_descendants: bool`) and its encoding tag `NodeDataTag` (`Empty`, `Intermediate`, `Leaf`, `Both`) are removed. `Node::values` holds `Arc<Value>`, so cloning a node to shadow it still shares its values (Decision 1). A node's page encoding stores each value without the tag byte. `WalRecord::Set` carries the `Value` it sets instead of a `NodeData`, and the write buffer's `WriteOp::Set` holds a `Value`.

**Why descendants can be computed.** `Key` compares lexicographically by subscript, so a key sorts before every one of its descendants, and the descendants of `k` are exactly the keys after `k` that start with `k`, with no other key between them. So `k` has descendants if and only if the smallest stored key greater than `k` has `k` as a proper prefix. That is one successor lookup (`find_successor_entry`), which usually ends in the same leaf as `k`. For example, with only `^A{1,2,3}` stored, the successor of `{1}` is `{1,2,3}`, so `data ^A{1}` is `HasDescendants`; with only `^A{1}` and `^A{2,5}` stored, the successor of `{1}` is `{2,5}`, so `data ^A{1}` is `HasValue`.

**Writes:**

- `Set(k, v)` inserts the entry at `k`, or replaces its value if it exists. It does not look up, create, modify or remove any other entry.
- `Kill(k)` removes the entry at `k` and every entry whose key starts with `k`, one contiguous run of the key order (Decision 7). It does not look up, modify or remove any entry outside that run. With no prefix entries, nothing outside the range can need updating.
- `Delete(k)` removes the entry at `k`, if there is one (Decision 21). The entries of its descendants stay, and nothing else needs updating, since prefixes have no entries.

**Reads:**

| Operation | Today | After |
|---|---|---|
| `get k` | the value of the entry at `k` | the same; `None` when `k` has no value, whether or not it has descendants |
| `data k` | `value` and `has_descendants` of the entry at `k` | the value from the entry at `k` and descendants from the successor of `k`, both read from the same version; same result |
| `query` | the successor, skipping entries without a value | the successor; same result |
| `order` | the first key under `prefix ++ [after]`, then its subscript at the level | unchanged; the first key found may now be deeper (`{1,2,3}` instead of a prefix entry `{1}`), and its subscript at the level is the same |
| `collect` | every entry, including `(k, None)` for each key that has descendants but no value | only keys that have a value, as `(Key, Value)` items instead of `(Key, Option<Value>)`. A scan with nothing in range, or over a name that does not exist, yields an empty stream, as today |
| `collect_prefix` | every entry under `prefix`, including `(k, None)` | removed; its last caller went away with the `order` rewrite (Decision 7) |

**`collect` yields `(Key, Value)`.** No public operation can give a key descendants without also giving one of its descendants a value, so the only items that ever carried `None` were prefix entries. Absence never needed the `Option`: a scan that reaches no key with a value yields an empty stream. With prefix entries gone, the item type narrows from `(Key, Option<Value>)` to `(Key, Value)` everywhere it appears:

- `Database::collect`, `Database::entries` and `Transaction::collect`, including `MergeState` and `SnapshotState` in `transaction.rs`
- `rumps-server`: the NDJSON encoder (`NdjsonSender::drive` and `CollectEntry`, whose `value` becomes a `Value`) and the client's `Entries` stream, returned by `Client::collect`, `Txn::collect` and `Locals::collect`

The NDJSON line keeps its shape, `{"key": [...], "value": ...}`; `"value"` is simply never `null`, and the client rejects a line without a value as malformed. `get` keeps `Option<Value>`, since a key it is asked about may have no value.

**Removed from `btree.rs`**, with what each one did:

- `ensure_ancestors`: called by `set_internal` before every set; for each proper prefix of the key, looked it up, then inserted a `NodeData::with_descendants()` entry or set the flag on the existing entry
- `update_descendants_flag` and `update_flag_in_node`: rewrote one entry's `has_descendants` in place
- `update_ancestors_after_kill`: called by the kill path after every kill that removed something; for each proper prefix of the killed key, looked it up, scanned for remaining descendants, then set the flag, cleared it, or deleted the entry
- `has_any_descendants` and `check_descendants_from_node`: a level-by-level scan for any descendant, used only by `update_ancestors_after_kill`; `data` uses the successor lookup instead
- `query_with_value`: the loop in `query` that skipped entries without a value; `query_at` returns the successor entry directly
- `insert_non_full_with_data`: an insert that merged into an existing entry (`has_descendants` ORed, the old value kept when the new one was `None`) so that creating a prefix entry twice was harmless; `insert_non_full` replaces the value
- `set_internal`: existed only to call `ensure_ancestors` before `set_at_node`; `set_at_node` is the one insert path

**What does not change**: `DataStatus`, and the result of `get`, `data`, `order` and `query` for any logical contents; the write buffer, which never stored prefix entries (`Transaction::data` already computes buffered descendants by prefix); conflict marks, which are computed from a key's prefixes and never depended on what the tree stores (Decision 8); and the tree algorithms (search, split, merge, rebalance and `remove_prefix_range`).

**Why**:

- Under copy on write, every entry an operation writes costs a copied path. With prefix entries, a set of a key of depth `d` does `d` extra lookups and can write up to `d` extra entries, and a kill does `d` lookups plus a descendant scan each; whenever a prefix entry sits in a different leaf from the key, that is another copied path. `apply` would also need a per-batch record of prefixes already ensured. Without them, a set touches one root-to-leaf path and a kill touches its boundary paths.
- The flags are derived state that every write path had to keep consistent, and the kill path already recomputed them by scanning.
- It removes an inconsistency: today a transaction's `collect` yields `(k, None)` for prefixes of committed keys but not for prefixes of keys set in the same transaction, because the write buffer has no prefix entries. After this change both yield only keys with a value.
- Prefix entries take space in every node they land in.

**Cost**: `data` does one more lookup. `collect` no longer reports keys that have descendants but no value, and its item type changes, so every caller that matches on the `Option` must be updated; a caller that needs the subscripts at a level uses `order`, or reads them from the keys `collect` yields, as `rumps-explorer` already does.

**Alternative**: keep the prefix entries and convert `ensure_ancestors`, `update_descendants_flag` and `update_ancestors_after_kill` to copy on write. That keeps the derived state, the extra lookups and copies on every write, and the per-batch record in `apply`.

### 21. `delete` removes the value at one key

`delete` removes a key's value and leaves its descendants; `kill` removes both. `WriteOp::Delete` already exists in the write buffer, but nothing constructs it, and every path that matches on it treats it as a kill. This change gives it point semantics end to end and exposes it.

**Semantics.** `delete ^X{1,2,3}` removes the entry at `{1,2,3}` and nothing else. Since only keys with a value are stored (Decision 20), there is no path of prefix entries to clean up: `{1}` and `{1,2}` never had entries, and `data` derives their descendants from the next stored key. When `{1,2,3}` was the last key under `{1}`, `data ^X{1}` reports `NoData` with no further work. When `{1,2,3}` has descendants, they keep their entries, and `data ^X{1,2,3}` reports `HasDescendants`. Deleting a key that has no value removes nothing.

**API.** `Transaction::delete(name, key) -> Result<()>` buffers a delete. `Database::delete(name, key) -> Result<()>` deletes a local as an implicit commit (Decision 13), and fails with `GlobalRequiresTransaction` for a global, like `set` and `kill`. The server adds `global.delete`, which requires `txn`, and `local.delete`, through a `delete` method on its `Context` trait; the client adds `Txn::delete` and `Locals::delete`, so a local is deleted with `client.locals().delete(name, key)`.

**Write buffer.** `Transaction::delete` replaces a buffered `Set` or `Delete` at its key with `Delete`, and a buffered `KillSubtree` or `KillSet` with `KillSubtree`, since the kill already removed the value (Decision 7); either way the buffer still holds at most one operation per key (Decision 2). A buffered delete hides only the snapshot entry at its own key, never entries beneath it. A later `set` of the key replaces the delete, and a later `kill` of the key or of a prefix removes it like any other buffered write (Decision 7). A delete buffered after a kill of a prefix sorts after that kill, so it is applied after it and finds nothing to remove.

**Conflicts.** A delete writes one key, so it checks and records the same marks as a `set` (Decision 8). It conflicts with a concurrent `set` or `delete` of the same key and with a concurrent `kill` of the key or a prefix, but not with writes beneath it.

**WAL and apply.** A delete is logged as one `WalRecord::Delete { txn_id, name, key }` and applied as `Op::Delete`, which cannot fail because of what it carries. `remove_prefix_range` is generalized to remove the entries in a key range: `Kill(k)` removes `k` and every key that starts with `k`, its end found by `starts_with` as today and never by `k.prefix_upper_bound()`, which would also remove siblings of `k` when its last subscript has no successor (Decision 7); `Delete(k)` removes `[k, k]`. A one-entry range goes through the same boundary walk, merges and rebalancing as a kill, including when the entry sits in an internal node, so there is no second removal algorithm to convert to copy on write.

**Memory limits.** Like a kill, a delete only frees memory, so an in-memory database over its limit always accepts it (Decision 19).

**Why it lands last.** Task group `9` builds `delete` once, on the final `apply`, WAL and sequencer, instead of threading it through each of their rewrites. Until then nothing constructs `WriteOp::Delete`, so the commit path's arms for it are unreachable, and group `9` replaces them. Group `1` gives it point semantics in transaction reads already, because group `1` rewrites those reads.

## Risks / Trade-offs

- [Kills now conflict with concurrent writes beneath them, and set followed by kill in one transaction now removes the set; both change observable behavior] Mitigation: Marked **BREAKING** in the proposal. Tests that assert the old behavior are updated, not worked around.
- [A long pin retains space: an open `collect` stream, including one feeding a slow NDJSON client, or a long-lived transaction keeps every node retired after its version allocated] Mitigation: Bounded by the pin's lifetime; on a disk-backed database the retained nodes are evicted or spilled, so they cost disk space, not memory; the server already reaps idle transactions; `DatabaseStats` exposes the oldest pin. In an in-memory database they stay resident and count toward its limit.
- [Prefix publication lets a large commit delay the visibility of later small commits on other names] Mitigation: Applies are in-memory; this is the cost of consistent snapshots across names.
- [The sequencer is a global critical section] Mitigation: marks are hashed and WAL records built before it; inside it, one lookup and one insert per deduplicated mark plus one channel send; the log append is serial regardless.
- [Applies to one global run one at a time] Mitigation: an apply is in-memory, copies each node once and overlaps the WAL fsync of the commits before it; task `10.2` measures concurrent commits to one global.
- [A crash leaks pages: the persisted bitmap may include garbage that was pinned during the last checkpoint] Mitigation: No data is affected, and the leak is bounded by garbage retained during one checkpoint. Reclaiming it is a possible follow-up, described under Follow-ups.
- [The data file grows between checkpoints, since pages of the image are reused only after the next one] Mitigation: Bounded by the pages rewritten per checkpoint interval; the allocated page trigger caps it.
- [Checkpoint errors now surface in the background] Mitigation: The "node too large for page" failure can no longer happen (Decision 18), so what remains is I/O errors. They are retried, and reported by `flush`, `close` and `DatabaseStats`. Committed data stays durable in the WAL, which cannot be truncated until a checkpoint succeeds.
- [Once the working set exceeds `max_memory_bytes`, reads miss and go to disk, and heavy write bursts make applies wait for spills] Mitigation: This is what bounding memory means; the budget is a builder option, and `DatabaseStats` reports evictions, spills and backpressure waits so an undersized budget is visible.
- [The default budget on disk-backed databases changes from unlimited to `512 MiB`] Mitigation: Marked **BREAKING** in the proposal; configurable through `DatabaseBuilder` and `DatabaseReconfigure`.
- [Writes with a key over `1 KiB` or a value over `max_value_bytes` now fail] Mitigation: Marked **BREAKING** in the proposal. Today such writes succeed in memory and then fail when their node is flushed; failing at the call is strictly better.
- [A large value makes its whole node large, so copying or writing the node costs the value's size] Mitigation: Bounded by `2 * min_degree - 1` entries per node; out-of-line values are the remedy if large values become common (Decision 18).
- [An in-memory database with a limit rejects writes while it is full] Mitigation: Only when a limit is set; kills and deletes are always accepted; the error is a caller error and never poisons.
- [Local writes outside transactions now pass through the commit pipeline, and in a `Database` that also holds globals they are published behind earlier global commits, including those commits' `OnCommit` fsyncs] Mitigation: Measured with the existing `increment_local` benchmark; the server keeps locals in a separate in-memory `Database`; documented for embedded users; see Follow-ups.
- [An implicit `increment` that fails after the sequencer could poison a database shared by every session] Mitigation: it is evaluated before the apply and completes as an empty commit (Decision 13); only engine failures poison.
- [`collect` no longer yields keys that have descendants but no value, and its item type changes from `(Key, Option<Value>)` to `(Key, Value)` in `rumps-storage` and the `rumps-server` client] Mitigation: Marked **BREAKING** in the proposal. The NDJSON line format is unchanged apart from `"value"` never being `null`; `order` lists the subscripts at a level, and `data` still reports descendants. `rumps-query` must be updated to the new item type.
- [A commit whose caller timed out may still have committed] Mitigation: Documented on `TransactionBuilder::timeout`.
- [**Correctness hazard, not a trade-off.** From task `5.7` until task `7.2`, a flush concurrent with reclamation loses a write. `Disk::flush_with_resolver` resolves and encodes every dirty page before writing any, so a page the reclaimer frees in that gap is reallocated, and `PageAllocator::free` rewinds `search_hint` to it, so it is the next page handed out. An apply fills it with a live node and marks it dirty; the flush then writes the retired node's bytes over it and `mark_flushed` clears the dirty bit unconditionally, with no generation to compare. The live node is left only in the node cache and the retired one on disk, so the loss surfaces when that node is evicted or after a reopen, not at the write] Mitigation: Task `7.2` must close it: freeing clears `live` only, so no page of the current image can be reused until the next checkpoint recomputes it. Task `7.4` closes it a second way, since its checkpoint walks from a pinned version and writes only the nodes that version reaches, which is disjoint from what the reclaimer frees; the clauses of task `7.10` that test both invariants are therefore load-bearing and must not be weakened. Until then only `flush`, `close`, `Drop` and `dump` write data pages, so reaching it takes one of those concurrently with a commit, and full WAL replay hides the damage on a reopen until task `7.3` makes the data file authoritative; `ensure_root` can already reach it through `delete_tree` when it loses the publish race, before task `5.7` lands at all. Closing it earlier would take a lock between `flush_with_resolver` and `Disk::deallocate`, which stalls reclamation behind every flush and which task `7.4` then removes.

## Migration Plan

Both the WAL format and the data file format change in place; neither format version is bumped, and nothing checks for files in the old formats. There is no migration: RUMPS has no users with existing data. Task groups land in order, and each leaves the test suite passing.

## Open Questions

None.

## Follow-ups

### Independent publication order for locals

**Status**: a possible follow-up, not part of this change.

**Problem**: when locals and globals share a `Database`, an implicit local commit is published behind every global commit sequenced before it, so a local `set` can wait for an unrelated `OnCommit` fsync (Decision 13).

**Sketch**: give locals their own sequencing domain: a separate timestamp counter, mark map, baton slots and version chain, with no WAL and no durability wait. A transaction pins one version of each chain at start and validates local marks against the local start timestamp. Implicit local commits then never wait on global commits. The hard part is a transaction that writes both locals and globals: to stay atomic to readers, it must take a slot in both orders and be published in both together, and a reader pinning both chains must see it in both or neither, which reintroduces the coupling for those commits only. Worth doing only if embedded users measure local write latency under concurrent durable commits and a separate `Database` for locals does not suit them.

### Reclaiming pages leaked by a crash

**Status**: a possible follow-up, not part of this change.

**Problem**: after a crash, some pages stay allocated in the data file although no tree references them, and nothing ever frees them. No data is lost; the space is simply never reused, and `DatabaseStats.storage.allocated_pages` overstates usage by that amount.

**How it happens**: step 3 of a checkpoint (Decision 16) computes `image' = W | new_meta | ((image - old_meta) & live)`. A page of the previous image that the checkpointed version `V` no longer reaches, but that is still set in `live`, stays in `image'`. Such a page was retired before `V` was published and has not been freed yet, either because a reader pinned a version older than `V`, or because the reclaimer had not reached it. In normal operation this is harmless: the reclaimer later frees the page (clearing `live`), and the next checkpoint drops it from the image. After a crash, however, open loads the persisted bitmap into both `live` and `image`, while the version chain and the reclaimer queue, the only record that the page was garbage, are gone. The page stays allocated forever.

Nothing else leaks:

- pages allocated after the image's version was captured are not in the persisted bitmap, so they are free after a reopen
- the previous image's metadata pages are excluded by `- old_meta`
- local trees are never part of an image

**Size**: per crash, at most the pages of the previous image that were retired before the last durable checkpoint's version and were still unreclaimed when that checkpoint computed its bitmap. That is small while pins are short, but a long-lived `collect` stream or transaction held open across a checkpoint makes it large, and leaks accumulate across crashes.

**Recommended fix: a mark sweep over the image**

1. *Detection*: add a `clean` flag to the superblock slot. Only the final checkpoint in `Database::close` sets it, and only when its bitmap is exact: the reclaimer queue was empty and no version older than the checkpointed one was pinned. Every other checkpoint clears it. Open schedules a sweep when the selected slot is not clean. An explicit `Database::sweep` makes it testable and lets an operator run it on demand.
2. *Mark from the image's roots, not from the recovered version*: read the registry of the selected slot and walk every global tree from those roots, reading pages directly from the data file (not through the node cache), collecting the set `R` of reachable pages. Marking from the recovered version would be wrong: WAL replay retires pages of the image, which the normal reclaimer frees, and counting them as leaked as well would free them twice.
3. *Leaked set*: `L = persisted_bitmap - R - meta(image)`.
4. *Free*: clear `live` for every page in `L`. They stay set in `image` until the next checkpoint recomputes it, so they become reusable exactly like any other freed page of the image. No page in `L` can be reused before this step, because it is set in `live` until then, and no garbage list refers to it, so the reclaimer never touches it.
5. *Concurrency*: the walk reads pages of the image, which stay intact only until another image is durable. Either run the sweep during open, before the database accepts operations, or hold the checkpoint mutex for the whole mark phase so that no checkpoint can make the image's pages reusable mid-walk. Holding the mutex delays checkpoints, so the WAL grows while the sweep runs.
6. *Cost*: one read of every node of every global tree, `O(file size)` I/O. That is why it runs only after an unclean shutdown or on request.

**Alternative: persist the pending garbage**: each checkpoint records the garbage that is retired but not yet freed (`Garbage::Node` ids and `Garbage::Subtree` roots) in the image, and open frees it directly, in `O(garbage)` instead of a full walk. The hazard is `Garbage::Subtree`: freeing a subtree means walking it from disk, and if some of its pages had already been freed and reused before the image's version was captured, the walk reaches pages that now hold live nodes of the image and frees them, corrupting data. It is safe only if the checkpoint expands each pending subtree into an explicit page list while the subtree is still pinned, and open frees only listed pages that are set in the persisted bitmap. That makes every checkpoint heavier, by `O(pending garbage)`, to save work only after a crash.

**Tests**: pin a version with an open `collect` stream; commit enough to retire pages of the image; checkpoint; drop the database without `close`; reopen. Assert that the slot is not clean, that the sweep frees exactly the leaked pages, that the allocated page count equals the reachable pages plus the image's metadata pages, and that every key still reads back. Assert that a reopen after a clean `close` does not sweep.
