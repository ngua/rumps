## Context

A commit today (`Transaction::commit`, `transaction.rs`) validates its write set under one global lock, then streams its writes into the shared B-tree key by key through `Database::set_with_txn` and `kill_with_txn`, then flushes. As a result:

- **No isolation**: every mutation goes through `NodeCache::modify` (`Arc::make_mut` on the `DashMap` entry), so any reader of the same tree can observe a partially applied commit. Transaction reads call straight into `Database` (`Transaction::get` calls `self.db.get`), so they read the live tree. `Snapshot` is always constructed empty and is never read.
- **Unsafe concurrent commits**: commits to the same global race on splits, merges and root updates.
- **Expensive commits**: each `set` does a `get_internal` descent only to log `old`; each `kill` collects its whole subtree to log one `KillEntry` per entry; each commit runs `flush_with_resolver`, which writes every dirty page, the whole bitmap and the registry chain, then fsyncs the data file.
- **Unbounded recovery**: nothing calls `WalWriter::checkpoint`, so the WAL is never truncated and every open replays the full history.
- **Torn images**: flushes overwrite node pages, the registry and the single superblock in place; a crash mid-flush can leave an image that logical WAL replay cannot repair.
- **Write buffer bug**: `kill` leaves buffered descendant writes in place, so `set ^A{1,"x"}` followed by `kill ^A{1}` keeps `^A{1,"x"}`, both inside the transaction and after commit.

`collect` is the iteration primitive and already runs on `Cursor`. Long-lived `collect` streams are normal: the server forwards them as NDJSON at the client's pace.

## Goals / Non-Goals

**Goals:**

- Snapshot isolation for transactions; every read, transactional or not, sees whole commits only
- `collect` streams are consistent snapshots for their entire lifetime
- Commits whose write sets do not conflict all succeed, whether they target the same global or different ones; their applies run in parallel across names and one at a time within a name, each overlapping the WAL fsync of the commits before it (Decision 10)
- Commit cost of one WAL append per commit and one fsync per group of commits, with no data file writes on the commit path
- An on-disk image that is never torn, and recovery that replays only the WAL written since the last checkpoint
- The tree itself is unchanged: a pure B-tree with values in internal nodes, the same node format and the same collation

**Non-Goals:**

- Serializable isolation; write skew remains possible
- A write-optimized tree (B-epsilon tree); revisit only if measurements show node copying or reclamation dominates
- Node cache eviction; `max_memory_bytes` stays unenforced
- Reclaiming pages leaked by a crash (see Follow-ups)
- Faster `order` and `query`
- Bounding value size (an existing limitation)

## Decisions

### 1. Copy on write by shadowing on descent

No operation modifies a node that a published version can reach. Write paths obtain mutable nodes only from an `ApplyCtx`:

```rust
pub(crate) struct ApplyCtx {
    owned: HashSet<NodeId>,
    retired: Vec<Garbage>,
    freed: Vec<NodeId>,
}

pub(crate) enum Garbage {
    Node(NodeId),
    Subtree(NodeId),
}
```

Descending for a write, each node on the path is shadowed: when the child is not owned, it is cloned to a fresh `NodeId`, the owned parent's child pointer is rewritten to the clone, and the original is retired. Owned nodes are then mutated in place, so the existing algorithms (`set_at_node`, `split_child`, the merge and rebalance helpers, `remove_prefix_range`) keep their structure and only change how they obtain a `&mut Node`. `ApplyCtx::modify` fails for a node that is not owned, which turns a missed conversion into a test failure instead of a data race. `NodeCache::modify` and `try_modify` are removed.

**Why**: path copying is the standard way to get immutable versions from a B-tree, and shadowing on descent converts the existing code mechanically. Ownership lasts for the whole apply, so a commit copies each node it touches once: `1000` writes into one leaf copy that leaf and its ancestors once.

**Alternatives**: an undo log keeps in-place mutation but makes every reader reconstruct its version; copying a path per key allocates `O(height)` nodes per write, nearly all of them garbage before the commit ends.

### 2. One apply per name per commit

`BTree::apply(root: Option<NodeId>, ops: &[(Key, Op)], ctx: &mut ApplyCtx) -> Result<Option<NodeId>>` applies one commit's operations for one name in key order and returns the new root, or `None` when the tree became empty. `Op` is `Set(Value)` or `Kill`. Neither can fail because of what it carries, so every error `apply` returns is an engine failure, which Decision 12 relies on; `increment` is evaluated before the apply, not inside it (Decision 13). Ancestors already ensured for an earlier key in the same batch are not looked up again.

Key order is correct because the write buffer holds at most one operation per key and a kill has already removed every buffered write it supersedes (Decision 7): `kill ^A{1}` sorts before `set ^A{1,"x"}`, and that set is in the buffer only if it came after the kill.

### 3. Retirement, not deletion

Removing a node from a tree retires it:

- a shadowed original, a merged-away sibling or a collapsed root that is not owned becomes `Garbage::Node`
- a subtree unlinked by a kill becomes `Garbage::Subtree(root)` without being walked; when its root is owned, the owned part is walked and freed and each unowned child below it is retired as a subtree. Owned nodes always form a connected top part of the tree, since a node is shadowed only after its parent
- an owned node that the same apply discards is freed immediately, because no reader has seen it

The kill path no longer calls `delete_subtree`, so a kill costs its boundary paths, not the size of the subtree.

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
- `Database::collect`, `Transaction::collect` and `collect_prefix` streams capture the pin and hold it until the stream is dropped.

**Long-lived streams pin for their whole lifetime.** This is the fastest option: each step is a plain cursor advance, with no version checks and no re-seeks. It is also the most correct: a stream is a consistent snapshot, so it never mixes two commits, never skips or repeats a key across a concurrent split, and never reads a freed node. The cost is memory: while a stream is open, every node retired after its version is kept. That is the usual MVCC trade-off; it is bounded by the stream's lifetime, and diagnostics (Decision 14) make a stuck stream visible.

**Alternatives**:

- *Re-seek on change*: on each step, detect that the root moved and re-seek after the last yielded key on the newest version. Nothing is held back, but a stream becomes a mix of versions, every step pays a check, and each step still needs a pin.
- *Lease with re-pin*: pin for a bounded time, then re-pin and re-seek. The stream is a snapshot only per lease, and the policy needs tuning.

### 7. A kill removes the buffered writes it supersedes

`Transaction::kill(name, key)` removes the buffered entries in `[key, key.prefix_upper_bound())` for that name, then inserts `KillSubtree` at `key`. A key's descendants form one contiguous range of the `BTreeMap<(Name, Key), WriteOp>`, so this is a range removal. A later `set` under the killed key is simply buffered after it. Reads in the transaction hide snapshot entries under a buffered kill of any prefix, and buffered writes are no longer visible unconditionally. The unused `WriteOp::Delete` is removed.

**Why**: this fixes the ordering bug without recording an order. Nothing downstream needs to reason about kill versus descendant order within one commit.

### 8. Conflict detection with kill-aware marks

First committer wins, as today, but kills now conflict with writes beneath them. Each operation produces 64-bit marks, hashes of `(kind, name, key)`:

| Operation | Checks | Records |
|---|---|---|
| `set k` | `Point(k)`; `Kill(p)` for each proper prefix `p` of `k` | `Point(k)`; `Desc(p)` for each proper prefix `p` |
| `kill k` | `Point(k)`; `Desc(k)`; `Kill(p)` for each proper prefix `p` | `Point(k)`; `Kill(k)`; `Desc(p)` for each proper prefix `p` |

A check fails when the mark was recorded with a timestamp above the transaction's `start_timestamp`. Writes never check `Desc`, so two writes under the same parent never conflict; a kill conflicts with any concurrent write or kill beneath or above it. Marks are deduplicated per commit, so `1000` writes under `^A{123}` record one `Desc` mark per ancestor, and a write costs `O(depth)` hash operations.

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

Commits to different names apply concurrently. Commits to the same name apply in timestamp order, each on the result of the previous one, so the outcome is exactly what WAL replay produces. Applying on the latest root rather than the snapshot root is correct because validation has already excluded conflicting writes, and a batch is applied, not compared. An apply does not wait for the WAL fsync; it overlaps it. An applied root is invisible to readers until published.

Within one name, then, the parallelism is in committing, not in applying: concurrent commits with disjoint write sets all succeed, and each apply overlaps the fsync of the commits before it, but the applies themselves run one at a time. That is acceptable because an apply is in-memory and copies each node it touches once (Decision 1), while the fsync it overlaps costs far more; task `7.2` measures it.

### 11. Publication in timestamp order, after durability

After applying, a commit waits for durability according to `SyncMode`: under `OnCommit` and `Immediate`, for an fsync covering its records, shared with every commit in the same group; under `Periodic` and `Relaxed`, not at all. It then hands `(ts, root updates, garbage, seq)` to the publisher. The publisher keeps completed commits in a map and publishes the contiguous run that follows the current version as one new version. `Transaction::commit` returns once its timestamp is published, so every later pin sees it.

Under `OnCommit` readers never see data that is not durable, and every version is a prefix of the commit order, which is what makes `start_timestamp` a valid conflict threshold. In-memory databases publish right after the apply.

**Trade-off**: a small commit can wait for a large commit with an earlier timestamp on another name to finish its apply. Applies are in-memory, and prefix publication is what gives transactions a consistent view across names.

### 12. Cancellation safety and poisoning

Everything after the sequencer runs in a spawned task, and `commit` awaits it. Dropping the commit future, for example when `TransactionBuilder::timeout` fires, neither stalls a baton nor leaves a gap in publication. The caller then does not know whether the commit happened, which is inherent to timeouts.

An engine failure after the timestamp is assigned (a WAL write or fsync error, or an error from `BTree::apply`) poisons the database: that commit and every later one fail with a new `StorageError::Poisoned`. Published versions remain readable, and the WAL is the source of truth on reopen. Continuing would let the in-memory trees diverge from what recovery rebuilds.

An error caused by the caller's input never poisons. After the sequencer, the only such error is a failed implicit `increment` (Decision 13), which completes as an empty commit and returns its error to the caller alone. Every other input error is raised before the sequencer: `Transaction::increment` evaluates against the snapshot and buffers a `Set`, and `Set` and `Kill` cannot fail in the apply (Decision 2).

### 13. Local writes outside transactions are implicit commits

`Database::set`, `kill` and `increment` on locals go through the sequencer (no validation, marks recorded, no WAL), the baton and publication, without waiting for their own durability. This makes `collect` over a local a snapshot like any other.

**Increment is evaluated between the baton and the apply.** Once its baton delivers the latest root for the name, an implicit `increment` reads the current value from that root, computes the new value with `Value::increment`, and applies it as `Op::Set`. The baton orders every apply to the name, so concurrent increments never lose updates, and no lock is held across the read. This replaces the `roots` write lock that `increment` holds today.

**A failed increment does not poison.** `Value::increment` fails with `WrongValueType` when the current value is not numeric and with `IntegerOverflow` on overflow. Both are caller errors, and they are detected before any node is copied. The commit then sends the root it received on its own baton unchanged, completes as an empty commit (no root updates, no garbage), so its timestamp leaves no gap in publication, and returns the error to its caller. Nothing was logged and no node was modified, so the in-memory trees still match what recovery rebuilds. Its marks stay recorded, which can cause a spurious conflict for a concurrent transaction writing the same local key, never a lost update. This matters most in the server, where every session's locals share one in-memory `Database` (`Manager::locals_db`); poisoning it would break locals for every session.

**Locals share the publication order with globals.** Commits are published in timestamp order (Decision 11), so when locals and globals share a `Database`, an implicit local commit sequenced after a global commit that is waiting for its `OnCommit` fsync is published only after that fsync. A local write never waits for its own durability, but it can wait for an earlier global commit's. Publishing it out of order would break the prefix property that makes `start_timestamp` a valid conflict threshold. The server is unaffected, since its `locals_db` is a separate in-memory `Database` whose commits never wait for an fsync; embedded users who need consistently low local write latency should do the same. See Follow-ups for an independent publication order for locals.

### 14. Diagnostics

`DatabaseStats` gains the number of live versions, the oldest pinned timestamp and its lag behind the current one, and the number of retired nodes not yet reclaimed.

### 15. Redo-only WAL, one append per commit

- `WalRecord::Set` drops `old`; recovery never used it, and capturing it costs a descent per write
- `WalRecord::KillEntry` becomes `Kill { txn_id, name, key }`, replayed through `BTree::apply`
- `WalWriter::append_batch(Vec<WalRecord>) -> Result<WalSequence>` sends one command per commit and returns the sequence of its last record; a commit's records are contiguous in the log
- the WAL file format version goes from `1` to `2`; version `1` files are rejected

### 16. Checkpoints write shadow images

Commits never write the data file. A checkpoint makes a version durable as a new image without touching the previous one, so a crash at any point leaves the last image intact.

**Invariant**: a page referenced by the durable image is never written until another image is durable.

- **Two superblock slots** (pages `0` and `1`), each holding a generation, the WAL sequence of the image, the registry and bitmap locations, and a checksum. Open uses the valid slot with the higher generation; a checkpoint writes the other one.
- **Two allocation bitmaps in memory**: `live` (pages in use in memory) and `image` (pages the durable image references). A page is allocatable only when clear in both. Freeing clears `live` only, so a page of the image becomes reusable after the next checkpoint, while a page allocated and freed between checkpoints is reusable at once; most garbage is the latter.
- **Metadata is copied too**: the registry chain, bitmap pages and indirect pages go to fresh pages each checkpoint; the previous image's metadata pages are freed after the switch.

`checkpoint()`, serialized by a checkpoint mutex:

1. Pin the current version `V`.
2. Walk from `V`'s global roots, descending only into dirty nodes, and write them. Under copy on write a clean node never has a dirty descendant, so the walk visits only nodes written since the last image.
3. Compute `image' = written | new_meta | ((image - old_meta) & live)`. This covers every page reachable from `V`, and possibly garbage still pinned by older readers, which a later checkpoint drops.
4. Write the registry (`V`'s globals only; locals are never written) and the bitmap to fresh pages, then fsync the data file.
5. Write the inactive superblock slot with the next generation and `V.seq`, then fsync.
6. Set `image = image'`, free the old metadata pages and mark the written nodes clean.
7. Call `WalWriter::checkpoint(V.seq)`, which rotates the WAL and deletes archived files at or before `V.seq`, then drop the pin on `V`.

**Triggers**: a checkpoint runs on `Database::flush`, `close` and `Drop`, and in the background when the first of these thresholds is reached. Each is a `DatabaseBuilder` option:

| Trigger | Default | What it bounds |
|---|---|---|
| WAL written since the last checkpoint | `64 MiB` | Recovery time. Replay is logical (every record goes back through `BTree::apply`), so it costs more per byte than physical redo; `64 MiB` is on the order of a million small writes, a few seconds of replay. It also matches the default WAL file size, so about one WAL file is live. |
| Dirty pages | `16384` (`64 MiB` of `4 KiB` pages) | File growth and checkpoint burst size. Each dirty node replaced a page of the image that cannot be reused until the next checkpoint, so the file can grow by about this much between checkpoints. |
| Interval | `60` seconds | Recovery time and garbage retention under a trickle of writes that reaches neither threshold. |

The counters are updated on publish, and crossing a threshold wakes the checkpointer. Triggers that fire during a checkpoint cause at most one further checkpoint. The interval trigger does nothing when nothing has been published since the last checkpoint. These defaults are a starting point; task `7.3` measures them.

`dump` checkpoints and holds the checkpoint mutex while it archives, so the archive is one image. Blocking file calls (`read_exact_at`, `write_all_at`, `sync_all`) move to `spawn_blocking`.

**Alternatives**: writing pages in place behind one superblock (today; torn images); a double-write buffer (every page written twice); flushing on every commit (what this change removes).

### 17. Recovery

Open selects the newest valid superblock slot, loads its bitmap into both `live` and `image`, builds the initial version from its registry, and replays every committed transaction whose records follow the slot's WAL sequence, in log order, with one `BTree::apply` per name per transaction. The superblock, not the WAL's own `Checkpoint` record, decides where replay starts: a crash between the superblock switch and the WAL truncation must not replay commits the image already contains. Under `OnCommit`, recovery rebuilds exactly the published state, because publication follows the fsync and log order is commit order.

## Risks / Trade-offs

- [Kills now conflict with concurrent writes beneath them, and set followed by kill in one transaction now removes the set; both change observable behavior] Mitigation: Marked **BREAKING** in the proposal. Tests that assert the old behavior are updated, not worked around.
- [A long pin retains memory: an open `collect` stream, including one feeding a slow NDJSON client, or a long-lived transaction keeps every node retired after its version] Mitigation: Bounded by the pin's lifetime; the server already reaps idle transactions; `DatabaseStats` exposes the oldest pin.
- [Prefix publication lets a large commit delay the visibility of later small commits on other names] Mitigation: Applies are in-memory; this is the cost of consistent snapshots across names.
- [The sequencer is a global critical section] Mitigation: marks are hashed and WAL records built before it; inside it, one lookup and one insert per deduplicated mark plus one channel send; the log append is serial regardless.
- [Applies to one global run one at a time] Mitigation: an apply is in-memory, copies each node once and overlaps the WAL fsync of the commits before it; task `7.2` measures concurrent commits to one global.
- [A crash leaks pages: the persisted bitmap may include garbage that was pinned during the last checkpoint] Mitigation: No data is affected, and the leak is bounded by garbage retained during one checkpoint. Reclaiming it is a possible follow-up, described under Follow-ups.
- [The data file grows between checkpoints, since pages of the image are reused only after the next one] Mitigation: Bounded by the pages rewritten per checkpoint interval; the dirty page trigger caps it.
- [Checkpoint errors, such as the existing "node too large for page" failure, now surface in the background] Mitigation: Retried, and reported by `flush`, `close` and `DatabaseStats`. Committed data stays durable in the WAL, which cannot be truncated until a checkpoint succeeds.
- [Local writes outside transactions now pass through the commit pipeline, and in a `Database` that also holds globals they are published behind earlier global commits, including those commits' `OnCommit` fsyncs] Mitigation: Measured with the existing `increment_local` benchmark; the server keeps locals in a separate in-memory `Database`; documented for embedded users; see Follow-ups.
- [An implicit `increment` that fails after the sequencer could poison a database shared by every session] Mitigation: it is evaluated before the apply and completes as an empty commit (Decision 13); only engine failures poison.
- [A commit whose caller timed out may still have committed] Mitigation: Documented on `TransactionBuilder::timeout`.

## Migration Plan

Both the WAL format and the data file format change. Version `1` files are rejected with a format version error. There is no migration: RUMPS has no users with existing data. Task groups land in order, and each leaves the test suite passing.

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

**How it happens**: step 3 of a checkpoint (Decision 16) computes `image' = written | new_meta | ((image - old_meta) & live)`. A page of the previous image that the checkpointed version `V` no longer reaches, but that is still set in `live`, stays in `image'`. Such a page was retired before `V` was published and has not been freed yet, either because a reader pinned a version older than `V`, or because the reclaimer had not reached it. In normal operation this is harmless: the reclaimer later frees the page (clearing `live`), and the next checkpoint drops it from the image. After a crash, however, open loads the persisted bitmap into both `live` and `image`, while the version chain and the reclaimer queue, the only record that the page was garbage, are gone. The page stays allocated forever.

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
