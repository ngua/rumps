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

/// The half of the reclaimer that the chain holds: where the garbage of a
/// released version is queued, and how much of it is still waiting to be
/// freed.
///
/// The count rises as garbage is queued and falls as each item is freed,
/// so it reads `0` exactly when nothing this chain retired is waiting.
/// `Database` holds the other half: the task that receives the garbage,
/// frees each item and then counts it off.
#[derive(Debug)]
pub(crate) struct Reclaimer {
    /// Sends the garbage of each released version to the reclaimer task.
    tx: UnboundedSender<Vec<Garbage>>,
    /// The items queued and not yet freed, shared with that task.
    pending: Arc<AtomicU64>,
}

impl Reclaimer {
    /// The chain's half of a reclaimer that receives on the other end of
    /// `tx` and decrements `pending` as it frees each item.
    pub(crate) fn new(
        tx: UnboundedSender<Vec<Garbage>>,
        pending: Arc<AtomicU64>,
    ) -> Self {
        Self { tx, pending }
    }

    /// Queues `garbage`, which counts as pending until the reclaimer frees
    /// it.
    ///
    /// The count rises before the send, so it never reads low. The
    /// reclaimer is gone only when its runtime has shut down, and then the
    /// garbage no longer needs freeing, so it stops being pending.
    fn send(&self, garbage: Vec<Garbage>) {
        let n = garbage.len() as u64;
        self.pending.fetch_add(n, Ordering::AcqRel);
        self.tx.send(garbage).unwrap_or_else(|_| {
            self.pending.fetch_sub(n, Ordering::AcqRel);
        });
    }

    /// The number of garbage items queued and not yet freed.
    pub(crate) fn pending(&self) -> u64 {
        self.pending.load(Ordering::Acquire)
    }
}

/// The state that every version of one database shares: where released
/// garbage goes, and the oldest pinned timestamp.
pub(crate) struct Chain {
    /// Where the garbage of each released version goes.
    reclaim: Reclaimer,
    /// The `ts` of the oldest version still alive.
    oldest: AtomicU64,
}

impl Chain {
    /// Creates the shared state of a chain whose first version has
    /// timestamp `ts`.
    pub(crate) fn new(reclaim: Reclaimer, ts: TransactionTimestamp) -> Self {
        Self {
            reclaim,
            oldest: AtomicU64::new(ts.into()),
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
    /// It is `0` when every node this chain has retired is free, which is
    /// what a checkpoint needs to call its page bitmap exact.
    pub(crate) fn pending(&self) -> u64 {
        self.reclaim.pending()
    }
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
        self.next.set(next).map_err(|n| {
            StorageError::InvalidOperation(format!(
                "version `{}` already superseded; cannot supersede it with `{}`",
                self.ts, n.version.ts
            ))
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
        let reclaim = Reclaimer::new(tx, Arc::new(AtomicU64::new(0)));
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
