//! Published versions of the committed state, and the pins that keep them
//! alive.
//!
//! Committed state is a chain of immutable versions. When a version is
//! superseded, it receives the garbage of the commits newly published and a
//! strong reference to its successor, so older versions keep newer ones
//! alive and never the reverse. A version is therefore dropped only when no
//! reader holds it and every older version has been dropped; at that moment
//! no reader can reach its garbage, which goes to the reclaimer.
//!
//! A pin is an `Arc<Version>`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;
use imbl::OrdMap;
use rumps_types::Name;
use tokio::sync::mpsc::UnboundedSender;

use crate::btree::Garbage;
use crate::error::{Result, StorageError};
use crate::node::NodeId;
use crate::transaction::TransactionTimestamp;
use crate::wal::WalSequence;

/// The garbage a chain has retired and not yet freed.
///
/// Garbage counts as retired from the moment a superseded version holds
/// it, and also as pending once a released version has queued it for the
/// reclaimer; both counts fall as the reclaimer frees each item. Pending
/// therefore reads `0` exactly when nothing queued is waiting, and the
/// retired counts also cover garbage that a pinned version still holds
/// back. The chain counts garbage in, and the reclaimer task counts it off.
#[derive(Debug, Default)]
pub(crate) struct Backlog {
    /// The items queued for the reclaimer and not yet freed.
    pending: AtomicU64,
    /// The `Garbage::Node`s retired and not yet freed.
    nodes: AtomicU64,
    /// The `Garbage::Subtree`s retired and not yet freed.
    subtrees: AtomicU64,
}

impl Backlog {
    /// The count of retired items of the kind of `g`.
    fn retired(&self, g: &Garbage) -> &AtomicU64 {
        match g {
            Garbage::Node(_) => &self.nodes,
            Garbage::Subtree(_) => &self.subtrees,
        }
    }

    /// Counts each item of `garbage` as retired.
    fn retire(&self, garbage: &[Garbage]) {
        garbage.iter().for_each(|g| {
            self.retired(g).fetch_add(1, Ordering::AcqRel);
        })
    }

    /// Counts off `g`, which was queued for the reclaimer and has now left
    /// the queue: freed, leaked by a failure to free it, or no longer in
    /// need of freeing.
    pub(crate) fn free(&self, g: &Garbage) {
        self.pending.fetch_sub(1, Ordering::AcqRel);
        self.retired(g).fetch_sub(1, Ordering::AcqRel);
    }
}

/// The half of the reclaimer that the chain holds: where the garbage of a
/// released version is queued, and how much garbage is still waiting to be
/// freed.
///
/// `Database` holds the other half: the task that receives the garbage,
/// frees each item and then counts it off its `Backlog`.
#[derive(Debug)]
pub(crate) struct Reclaimer {
    /// Sends the garbage of each released version to the reclaimer task.
    tx: UnboundedSender<Vec<Garbage>>,
    /// The garbage retired and not yet freed, shared with that task.
    backlog: Arc<Backlog>,
}

impl Reclaimer {
    /// The chain's half of a reclaimer that receives on the other end of
    /// `tx` and counts each item off `backlog` as it frees it.
    pub(crate) fn new(
        tx: UnboundedSender<Vec<Garbage>>,
        backlog: Arc<Backlog>,
    ) -> Self {
        Self { tx, backlog }
    }

    /// Queues `garbage`, which counts as pending until the reclaimer frees
    /// it.
    ///
    /// The count rises before the send, so it never reads low. The
    /// reclaimer is gone only when its runtime has shut down, and then the
    /// garbage no longer needs freeing, so it is counted off at once.
    fn send(&self, garbage: Vec<Garbage>) {
        self.backlog
            .pending
            .fetch_add(garbage.len() as u64, Ordering::AcqRel);
        self.tx
            .send(garbage)
            .unwrap_or_else(|e| e.0.iter().for_each(|g| self.backlog.free(g)));
    }

    /// The number of garbage items queued and not yet freed.
    pub(crate) fn pending(&self) -> u64 {
        self.backlog.pending.load(Ordering::Acquire)
    }

    /// The number of `Garbage::Node`s retired and not yet freed, whether
    /// queued here or still held back by a pinned version.
    fn nodes(&self) -> u64 {
        self.backlog.nodes.load(Ordering::Acquire)
    }

    /// The number of `Garbage::Subtree`s retired and not yet freed,
    /// counted the way `nodes` counts single nodes.
    fn subtrees(&self) -> u64 {
        self.backlog.subtrees.load(Ordering::Acquire)
    }
}

/// The state that every version of one database shares: where released
/// garbage goes, the oldest pinned timestamp, and how many versions are
/// alive.
pub(crate) struct Chain {
    /// Where the garbage of each released version goes.
    reclaim: Reclaimer,
    /// The `ts` of the oldest version still alive.
    oldest: AtomicU64,
    /// The number of versions created on this chain and not yet dropped.
    live: AtomicU64,
}

impl Chain {
    /// Creates the shared state of a chain whose first version has
    /// timestamp `ts`.
    pub(crate) fn new(reclaim: Reclaimer, ts: TransactionTimestamp) -> Self {
        Self {
            reclaim,
            oldest: AtomicU64::new(ts.into()),
            live: AtomicU64::new(0),
        }
    }

    /// The timestamp of the oldest version still alive.
    ///
    /// No pin can be older, so no open transaction started before it. It
    /// never decreases, since a new pin always takes the current version.
    pub(crate) fn oldest(&self) -> TransactionTimestamp {
        self.oldest.load(Ordering::Acquire).into()
    }

    /// The number of garbage items released to the reclaimer and not yet
    /// freed.
    ///
    /// It is `0` when nothing this chain has released is still waiting,
    /// which is what a checkpoint needs to call its page bitmap exact.
    /// Garbage that a pinned version still holds back is not counted
    /// here, since that version has not released it yet.
    pub(crate) fn pending(&self) -> u64 {
        self.reclaim.pending()
    }
}

/// Diagnostics of the published versions of a database and of the garbage
/// they hold back from reclamation.
///
/// A pin held for long shows up here: it keeps alive every version from
/// its own to the current one, along with the nodes each of them retired.
///
/// Every field is read on its own, so a version published or dropped
/// while the stats are taken can leave them disagreeing; a `live` from
/// before a drop beside an `oldest_ts` from after it, say. These are
/// diagnostics, and no field is consistent with the rest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct VersionStats {
    /// The number of versions alive: the current one, every pinned one, and
    /// every one between them, which the pinned ones keep alive.
    pub live: u64,
    /// The timestamp of the oldest version alive; no pin is older.
    pub oldest_ts: u64,
    /// How many timestamps the oldest version alive is behind the current
    /// one: `0` when no older version is pinned. Every publication takes a
    /// timestamp, and so does a commit that fails validation.
    pub lag: u64,
    /// The single retired nodes not yet freed: shadowed originals, merged
    /// away siblings and collapsed roots, either held by a version a pin
    /// keeps alive or queued for the reclaimer.
    pub unreclaimed_nodes: u64,
    /// The retired subtrees not yet freed, each unlinked whole by a kill
    /// and counted as `1` however many nodes it holds, since nothing walks
    /// it before it is freed.
    pub unreclaimed_subtrees: u64,
}

/// What a version receives when it is superseded: its successor, and the
/// nodes that the commits newly published in that successor retired.
///
/// Both arrive together and only once, so a version has garbage only if it
/// has a successor, and no version is superseded twice.
struct Successor {
    /// The next version, which the superseded one keeps alive.
    version: Arc<Version>,
    /// The nodes reachable from the superseded version, or from older ones,
    /// but not from `version`; released when it is dropped.
    garbage: Vec<Garbage>,
}

/// An immutable snapshot of the committed state: the root of every name's
/// tree after every commit with a timestamp at or below `ts`, and after no
/// commit above it.
pub(crate) struct Version {
    /// The timestamp of the last commit included.
    pub(crate) ts: TransactionTimestamp,
    /// The WAL position of the last logged commit included.
    pub(crate) seq: Option<WalSequence>,
    /// The root of each name's tree; a name with an empty tree has no entry.
    pub(crate) roots: OrdMap<Name, NodeId>,
    /// The successor and its garbage, set once this version is superseded.
    next: OnceLock<Successor>,
    /// The state shared by the whole chain.
    chain: Arc<Chain>,
}

impl Version {
    pub(crate) fn new(
        ts: TransactionTimestamp,
        seq: Option<WalSequence>,
        roots: OrdMap<Name, NodeId>,
        chain: Arc<Chain>,
    ) -> Self {
        chain.live.fetch_add(1, Ordering::AcqRel);
        Self {
            ts,
            seq,
            roots,
            next: OnceLock::new(),
            chain,
        }
    }

    /// The root of the tree of `name` in this version, or `None` when its
    /// tree is empty.
    pub(crate) fn root(&self, name: &Name) -> Option<NodeId> {
        self.roots.get(name).copied()
    }

    /// The timestamp of the oldest version alive on this version's chain;
    /// see `Chain::oldest`.
    pub(crate) fn oldest(&self) -> TransactionTimestamp {
        self.chain.oldest()
    }

    /// The diagnostics of this version's chain, with the lag measured from
    /// this version; `Database::debug` takes the current one.
    pub(crate) fn stats(&self) -> VersionStats {
        let c = &self.chain;
        let oldest = u64::from(c.oldest());
        VersionStats {
            live: c.live.load(Ordering::Acquire),
            oldest_ts: oldest,
            // No version alive is older than the oldest, this one included
            lag: u64::from(self.ts).saturating_sub(oldest),
            unreclaimed_nodes: c.reclaim.nodes(),
            unreclaimed_subtrees: c.reclaim.subtrees(),
        }
    }

    /// Supersedes this version with `next`, handing it `garbage`: the nodes
    /// that the commits newly published in `next` retired.
    ///
    /// Fails with `StorageError::InvalidOperation` when `next` is not newer
    /// than this version, or when this version was already superseded. The
    /// failure leaves this version unchanged and drops `garbage`, whose
    /// pages are then free only after the next reopen; a caller that sees
    /// it has published out of order and must not carry on.
    pub(crate) fn supersede(
        &self,
        next: Arc<Self>,
        garbage: Vec<Garbage>,
    ) -> Result<()> {
        if next.ts <= self.ts {
            Err(StorageError::InvalidOperation(format!(
                "version `{}` cannot be superseded by `{}`, which is older",
                self.ts, next.ts
            )))
        } else {
            Ok(())
        }?;

        let next = Successor {
            version: next,
            garbage,
        };
        self.next
            .set(next)
            .map_err(|n| {
                StorageError::InvalidOperation(format!(
                    "version `{}` already superseded; cannot supersede it with `{}`",
                    self.ts, n.version.ts
                ))
            })
            .map(|()| {
                // This version cannot be released while borrowed here, so its
                // garbage is counted in before the reclaimer can count it off
                self.next
                    .get()
                    .iter()
                    .for_each(|n| self.chain.reclaim.backlog.retire(&n.garbage))
            })
    }

    /// Sends this version's garbage to the reclaimer and takes its
    /// successor, leaving nothing for its `Drop` to release.
    fn release(&mut self) -> Option<Arc<Self>> {
        self.next.take().map(|n| {
            if !n.garbage.is_empty() {
                self.chain.reclaim.send(n.garbage);
            }
            n.version
        })
    }
}

/// The right to replace the current version, which one task holds at a
/// time.
///
/// `Database` keeps it behind its publication mutex, and every change of a
/// root happens while holding it, from reading the roots it starts from to
/// publishing the version that follows. No other task can therefore
/// publish in between, so the versions form one chain, each superseded by
/// the next in increasing timestamp order; a version that a concurrent
/// publication left out of the chain would never be handed the garbage of
/// the commits after it, and the garbage it was handed would be freed while
/// a reader pinned before it could still reach it.
pub(crate) struct Publication {
    /// The current version, which `readers` shares for pinning.
    current: Arc<ArcSwap<Version>>,
}

impl Publication {
    /// The right to replace the current version, which starts as `v`.
    pub(crate) fn new(v: Version) -> Self {
        Self {
            current: Arc::new(ArcSwap::from_pointee(v)),
        }
    }

    /// A handle on the current version, for readers to pin it without
    /// holding this; a reader only loads from it and never stores.
    pub(crate) fn readers(&self) -> Arc<ArcSwap<Version>> {
        Arc::clone(&self.current)
    }

    /// The current version, which no other task can replace while this is
    /// held.
    pub(crate) fn current(&self) -> Arc<Version> {
        self.current.load_full()
    }

    /// Publishes the version that follows the current one: at timestamp
    /// `ts`, with the root map of the current version changed by `f`, and
    /// at WAL position `seq`, or the current version's when `seq` is
    /// `None`. The current version is superseded by it and receives
    /// `garbage`, the nodes that the commits it includes retired.
    ///
    /// Fails, publishing nothing, when `ts` is not newer than the current
    /// version's timestamp; see `Version::supersede`.
    pub(crate) fn publish(
        &mut self,
        ts: TransactionTimestamp,
        seq: Option<WalSequence>,
        f: impl FnOnce(&mut OrdMap<Name, NodeId>),
        garbage: Vec<Garbage>,
    ) -> Result<()> {
        let cur = self.current();
        let mut roots = cur.roots.clone();
        f(&mut roots);
        let next = Arc::new(Version::new(
            ts,
            seq.or(cur.seq),
            roots,
            Arc::clone(&cur.chain),
        ));
        cur.supersede(Arc::clone(&next), garbage)?;
        self.current.store(next);
        Ok(())
    }
}

impl Drop for Version {
    /// Releases this version and the run of successors it was the last
    /// holder of, one at a time rather than recursively, and records the
    /// first successor still alive as the oldest pinned version.
    fn drop(&mut self) {
        self.chain.live.fetch_sub(1, Ordering::AcqRel);
        let mut next = self.release();
        // Each successor unwrapped here is dropped at the end of its arm,
        // after `release` emptied it, so its own `Drop` does nothing.
        while let Some(v) = next {
            next = match Arc::try_unwrap(v) {
                Ok(mut v) => v.release(),
                Err(v) => {
                    // A concurrent release of a later part of the chain may
                    // already have recorded a newer timestamp, so keep the
                    // maximum.
                    self.chain.oldest.fetch_max(v.ts.into(), Ordering::AcqRel);
                    None
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use rumps_types::local;
    use tokio::sync::mpsc::{self, UnboundedReceiver};

    use super::*;

    /// A chain with no reclaimer behind it, so that nothing it releases is
    /// ever counted off as freed.
    fn chain() -> (Arc<Chain>, UnboundedReceiver<Vec<Garbage>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let reclaim = Reclaimer::new(tx, Arc::new(Backlog::default()));
        (
            Arc::new(Chain::new(reclaim, TransactionTimestamp::from(0))),
            rx,
        )
    }

    fn version(c: &Arc<Chain>, ts: u64) -> Arc<Version> {
        Arc::new(Version::new(
            TransactionTimestamp::from(ts),
            None,
            OrdMap::new(),
            Arc::clone(c),
        ))
    }

    fn received(rx: &mut UnboundedReceiver<Vec<Garbage>>) -> Vec<Garbage> {
        iter::from_fn(|| rx.try_recv().ok()).flatten().collect()
    }

    #[test]
    fn drop_sends_garbage_and_records_oldest() {
        let (c, mut rx) = chain();
        let v1 = version(&c, 1);
        let v2 = version(&c, 2);
        v1.supersede(Arc::clone(&v2), vec![Garbage::Node(NodeId::from(7))])
            .unwrap();

        assert!(received(&mut rx).is_empty());
        drop(v1);
        assert_eq!(received(&mut rx), vec![Garbage::Node(NodeId::from(7))]);
        assert_eq!(c.oldest(), TransactionTimestamp::from(2));
        assert_eq!(Arc::strong_count(&v2), 1);
    }

    /// Garbage counts as pending from the moment it is released, item by
    /// item, and a chain that has released nothing has none.
    #[test]
    fn released_garbage_counts_as_pending() {
        let (c, _rx) = chain();
        let v1 = version(&c, 1);
        let v2 = version(&c, 2);
        v1.supersede(
            Arc::clone(&v2),
            vec![
                Garbage::Node(NodeId::from(7)),
                Garbage::Subtree(NodeId::from(8)),
            ],
        )
        .unwrap();
        v2.supersede(version(&c, 3), vec![]).unwrap();

        // Superseding alone releases nothing: `v1` still holds the garbage
        assert_eq!(c.pending(), 0);

        drop(v1);
        assert_eq!(c.pending(), 2);

        drop(v2);
        assert_eq!(c.pending(), 2);
    }

    /// With the reclaimer gone, released garbage no longer needs freeing
    /// and does not count as pending.
    #[test]
    fn garbage_released_without_a_reclaimer_is_not_pending() {
        let (c, rx) = chain();
        let v1 = version(&c, 1);
        v1.supersede(version(&c, 2), vec![Garbage::Node(NodeId::from(7))])
            .unwrap();

        drop(rx);
        drop(v1);
        assert_eq!(c.pending(), 0);
    }

    /// A version counts as live from its creation to its drop, including
    /// the successors a drop releases one at a time.
    #[test]
    fn live_counts_versions_until_dropped() {
        let (c, _rx) = chain();
        let v1 = version(&c, 1);
        let v2 = version(&c, 2);
        let v3 = version(&c, 3);
        v1.supersede(Arc::clone(&v2), vec![]).unwrap();
        v2.supersede(Arc::clone(&v3), vec![]).unwrap();
        assert_eq!(v3.stats().live, 3);

        drop(v2);
        assert_eq!(v3.stats().live, 3, "`v1` keeps `v2` alive");

        drop(v1);
        assert_eq!(v3.stats().live, 1);
    }

    /// Garbage counts as unreclaimed, by kind, from the moment a version
    /// is superseded, while a pin still holds it back, until the reclaimer
    /// counts it off; garbage that a failed supersede drops never counts.
    #[test]
    fn retired_garbage_counts_until_freed() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let backlog = Arc::new(Backlog::default());
        let reclaim = Reclaimer::new(tx, Arc::clone(&backlog));
        let c = Arc::new(Chain::new(reclaim, TransactionTimestamp::from(0)));
        let v1 = version(&c, 1);
        let v2 = version(&c, 2);
        v1.supersede(
            Arc::clone(&v2),
            vec![
                Garbage::Node(NodeId::from(7)),
                Garbage::Subtree(NodeId::from(8)),
                Garbage::Node(NodeId::from(9)),
            ],
        )
        .unwrap();
        assert!(
            v1.supersede(version(&c, 3), vec![Garbage::Node(NodeId::from(1))])
                .is_err()
        );

        let held = VersionStats {
            live: 2,
            oldest_ts: 0,
            lag: 2,
            unreclaimed_nodes: 2,
            unreclaimed_subtrees: 1,
        };
        assert_eq!(v2.stats(), held);
        assert_eq!(c.pending(), 0);

        drop(v1);
        assert_eq!(
            v2.stats(),
            VersionStats {
                live: 1,
                oldest_ts: 2,
                lag: 0,
                ..held
            }
        );
        assert_eq!(c.pending(), 3);

        received(&mut rx).iter().for_each(|g| backlog.free(g));
        assert_eq!(
            v2.stats(),
            VersionStats {
                live: 1,
                oldest_ts: 2,
                ..VersionStats::default()
            }
        );
        assert_eq!(c.pending(), 0);
    }

    /// The oldest pin and its lag behind the version the stats are taken
    /// from follow the first version still alive.
    #[test]
    fn stats_report_the_oldest_pin_and_its_lag() {
        let (c, _rx) = chain();
        let v0 = version(&c, 0);
        let v1 = version(&c, 1);
        let v2 = version(&c, 2);
        let v3 = version(&c, 3);
        v0.supersede(Arc::clone(&v1), vec![]).unwrap();
        v1.supersede(Arc::clone(&v2), vec![]).unwrap();
        v2.supersede(Arc::clone(&v3), vec![]).unwrap();
        drop(v2);
        let at = |live, oldest_ts| VersionStats {
            live,
            oldest_ts,
            lag: 3 - oldest_ts,
            ..VersionStats::default()
        };

        assert_eq!(v3.stats(), at(4, 0));

        drop(v0);
        assert_eq!(v3.stats(), at(3, 1));

        drop(v1);
        assert_eq!(v3.stats(), at(1, 3));
    }

    #[test]
    fn supersede_twice_fails() {
        let (c, _rx) = chain();
        let v1 = version(&c, 1);
        v1.supersede(version(&c, 2), vec![]).unwrap();
        assert!(matches!(
            v1.supersede(version(&c, 3), vec![Garbage::Node(NodeId::from(1))]),
            Err(StorageError::InvalidOperation(_))
        ));
    }

    #[test]
    fn supersede_with_older_version_fails() {
        let (c, _rx) = chain();
        let v2 = version(&c, 2);
        assert!(matches!(
            v2.supersede(version(&c, 1), vec![]),
            Err(StorageError::InvalidOperation(_))
        ));
        assert!(matches!(
            v2.supersede(version(&c, 2), vec![]),
            Err(StorageError::InvalidOperation(_))
        ));
        v2.supersede(version(&c, 3), vec![]).unwrap();
    }

    #[test]
    fn older_pin_holds_newer_garbage() {
        let (c, mut rx) = chain();
        let v1 = version(&c, 1);
        let v2 = version(&c, 2);
        let v3 = version(&c, 3);
        v1.supersede(Arc::clone(&v2), vec![Garbage::Node(NodeId::from(1))])
            .unwrap();
        v2.supersede(Arc::clone(&v3), vec![Garbage::Subtree(NodeId::from(2))])
            .unwrap();

        drop(v2);
        assert!(received(&mut rx).is_empty());
        assert_eq!(c.oldest(), TransactionTimestamp::from(0));

        drop(v1);
        assert_eq!(
            received(&mut rx),
            vec![
                Garbage::Node(NodeId::from(1)),
                Garbage::Subtree(NodeId::from(2))
            ]
        );
        assert_eq!(c.oldest(), TransactionTimestamp::from(3));
    }

    /// A publication supersedes the current version with the next one,
    /// which takes the place of the current version and keeps its WAL
    /// position unless given one, and hands the superseded version the
    /// garbage, which it releases once dropped.
    #[test]
    fn publish_supersedes_the_current_version() {
        let (c, mut rx) = chain();
        let v0 = Version::new(
            TransactionTimestamp::from(0),
            Some(WalSequence::from(3)),
            OrdMap::new(),
            Arc::clone(&c),
        );
        let mut publ = Publication::new(v0);
        let readers = publ.readers();
        let pin = readers.load_full();

        publ.publish(
            TransactionTimestamp::from(1),
            None,
            |r| {
                r.insert(local!("A"), NodeId::from(5));
            },
            vec![Garbage::Node(NodeId::from(7))],
        )
        .unwrap();
        let v1 = readers.load_full();
        assert_eq!(v1.ts, TransactionTimestamp::from(1));
        assert_eq!(v1.seq, Some(WalSequence::from(3)));
        assert_eq!(v1.root(&local!("A")), Some(NodeId::from(5)));
        assert!(Arc::ptr_eq(&v1, &publ.current()));

        publ.publish(
            TransactionTimestamp::from(2),
            Some(WalSequence::from(9)),
            |r| {
                r.remove(&local!("A"));
            },
            vec![],
        )
        .unwrap();
        let v2 = readers.load_full();
        assert_eq!(v2.seq, Some(WalSequence::from(9)));
        assert!(v2.roots.is_empty());

        drop(v1);
        assert!(received(&mut rx).is_empty());
        drop(pin);
        assert_eq!(received(&mut rx), vec![Garbage::Node(NodeId::from(7))]);
        assert_eq!(c.oldest(), TransactionTimestamp::from(2));
    }

    /// A publication at a timestamp that is not newer than the current
    /// version's publishes nothing.
    #[test]
    fn publish_at_an_older_timestamp_fails() {
        let (c, _rx) = chain();
        let mut publ = Publication::new(Version::new(
            TransactionTimestamp::from(4),
            None,
            OrdMap::new(),
            Arc::clone(&c),
        ));

        assert!(matches!(
            publ.publish(TransactionTimestamp::from(4), None, |_| (), vec![]),
            Err(StorageError::InvalidOperation(_))
        ));
        assert_eq!(publ.current().ts, TransactionTimestamp::from(4));
    }

    #[test]
    fn long_chain_drops_iteratively() {
        const N: u64 = 100_000;
        let (c, mut rx) = chain();
        let first = version(&c, 0);
        let last = (1..=N).fold(Arc::clone(&first), |prev, ts| {
            let v = version(&c, ts);
            prev.supersede(
                Arc::clone(&v),
                vec![Garbage::Node(NodeId::from(ts))],
            )
            .unwrap();
            v
        });

        drop(first);
        assert_eq!(received(&mut rx).len(), usize::try_from(N).unwrap());
        assert_eq!(c.oldest(), TransactionTimestamp::from(N));
        assert_eq!(Arc::strong_count(&last), 1);
    }
}
