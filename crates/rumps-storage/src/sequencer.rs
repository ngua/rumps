//! The sequencer: the one short ordering point every commit passes through.
//!
//! Under its mutex a commit checks its conflict marks against those
//! recorded since it started, takes its commit timestamp, records its own
//! marks, hands its WAL batch to the WAL task, and takes its place in the
//! apply order of every name it writes. A commit prepares what does not
//! depend on that order, its marks and its WAL records, before it takes the
//! lock, so that the section is map operations and one channel send.

use std::collections::{HashMap, VecDeque, hash_map};
use std::hash::{BuildHasherDefault, DefaultHasher, Hash, Hasher};
use std::iter;

use rumps_types::{Key, Name, Subscript};
use tokio::sync::oneshot;

use crate::error::{Result, StorageError};
use crate::node::NodeId;
use crate::transaction::{
    ConflictStrategy, TransactionId, TransactionTimestamp, WriteOp,
};
use crate::version::Version;

/// What a mark says about its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    /// The key itself was written or killed.
    Point,
    /// A key beneath the key was written or killed.
    Desc,
    /// The key and every key beneath it were killed.
    Kill,
}

/// A conflict mark: the 64-bit hash of the kind of a mark, a name and a
/// key.
///
/// A collision between two marks causes a spurious conflict, never a lost
/// update.
///
/// Its field is private to this module, so a `Mark` can be built only
/// here. The constructor that hashes the kind, the name and the key is the
/// one way to build one, and must stay so: `MarkHasher` rests on every
/// `Mark` being the output of a hash, and a `From<u64>` or a visible field
/// would let a caller mint one that is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Mark(u64);

impl Mark {
    /// The mark of `kind` at `key` of `name`.
    ///
    /// `key` is the subscripts of a key, so that a prefix of a written key
    /// is marked without building it as a `Key`.
    fn new(kind: Kind, name: &Name, key: &[Subscript]) -> Self {
        let mut h = DefaultHasher::new();
        kind.hash(&mut h);
        name.hash(&mut h);
        key.hash(&mut h);
        Self(h.finish())
    }
}

/// A mark a commit looks up, with the write it was derived from, which a
/// conflict on it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Check<'a> {
    mark: Mark,
    name: &'a Name,
    key: &'a Key,
}

/// The conflict marks of one commit, deduplicated, computed before it
/// enters the sequencer so that nothing is hashed under the lock.
///
/// A write of `k`, a `Set` or a `Delete`, checks `Point(k)` and `Kill(p)`
/// for each proper prefix `p` of `k`, and records `Point(k)` and `Desc(p)`
/// for each `p`. A kill of `k`, a `KillSubtree` or a `KillSet`, checks
/// `Point(k)`, `Desc(k)` and `Kill(p)` for each `p`, and records `Point(k)`,
/// `Kill(k)` and `Desc(p)` for each `p`; these include every mark a write
/// of `k` checks and records, so a `KillSet` needs nothing more. Writes
/// never check `Desc`, so writes under one parent never conflict, while a
/// kill conflicts with any write or kill beneath or above it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marks<'a> {
    /// The marks to look up, each with the first write that produced it.
    check: Vec<Check<'a>>,
    /// The marks to record.
    record: Vec<Mark>,
}

impl<'a> Marks<'a> {
    /// The marks of a commit of `ops`, or `None` when there are no ops and
    /// the commit has nothing to sequence.
    pub(crate) fn new(
        ops: impl IntoIterator<Item = (&'a Name, &'a Key, &'a WriteOp)>,
    ) -> Option<Self> {
        let (mut check, mut record) = (Vec::new(), Vec::new());
        ops.into_iter().for_each(|(name, key, op)| {
            let subs = key.as_slice();
            let mark = |kind, k| Mark::new(kind, name, k);
            let prefixes = (0..subs.len()).filter_map(|i| subs.get(..i));
            let point = mark(Kind::Point, subs);
            let (desc, kill) = match op {
                WriteOp::Set(_) | WriteOp::Delete => (None, None),
                WriteOp::KillSubtree | WriteOp::KillSet(_) => {
                    (Some(mark(Kind::Desc, subs)), Some(mark(Kind::Kill, subs)))
                }
            };
            check.extend(
                iter::once(point)
                    .chain(desc)
                    .chain(prefixes.clone().map(|p| mark(Kind::Kill, p)))
                    .map(|mark| Check { mark, name, key }),
            );
            record.extend(
                iter::once(point)
                    .chain(kill)
                    .chain(prefixes.map(|p| mark(Kind::Desc, p))),
            );
        });
        // Stable, so a mark that several writes produced keeps the first of
        // them, which is the write a conflict on it names
        check.sort_by_key(|c| c.mark);
        check.dedup_by(|a, b| a.mark == b.mark);
        record.sort_unstable();
        record.dedup();
        (!record.is_empty()).then_some(Self { check, record })
    }
}

/// Hashes a `Mark` to itself: a mark is already a uniformly distributed
/// hash, so nothing is hashed under the sequencer's lock.
///
/// The identity holds for one `u64` and for nothing else. `write_u64`
/// assigns rather than mixes, so a key that writes two of them, a tuple or
/// a struct of several fields, would keep only the last one and collapse
/// every such key onto its neighbors. No key this module uses reaches
/// `write`, since the derived `Hash` of a `Mark` calls `write_u64`. The
/// mark map is therefore keyed on a `Mark` alone, and this hasher belongs
/// to that map only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct MarkHasher(u64);

impl Hasher for MarkHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.0 = bytes
            .iter()
            .fold(self.0, |h, b| h.rotate_left(8) ^ u64::from(*b));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}

/// The marks one commit recorded, kept so that pruning finds them without
/// scanning the mark map.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Recorded {
    /// The commit's timestamp.
    ts: TransactionTimestamp,
    /// The marks the commit recorded, deduplicated.
    marks: Vec<Mark>,
}

/// The receiving end of a name's baton. It delivers the root that the
/// commit holding the sending end left in the name's tree, `None` for an
/// empty tree, once that commit has applied, or the error that stopped it.
pub(crate) type Baton = oneshot::Receiver<Result<Option<NodeId>>>;

/// The state that orders commits, behind one `tokio::sync::Mutex`.
#[derive(Debug)]
pub(crate) struct Sequencer {
    /// The last commit timestamp handed out.
    ts: TransactionTimestamp,

    /// For each mark, the timestamp of the latest commit that recorded it.
    ///
    /// A commit conflicts when one of its check marks is here with a
    /// timestamp above its start timestamp.
    marks: HashMap<Mark, TransactionTimestamp, BuildHasherDefault<MarkHasher>>,

    /// The marks each commit recorded, in timestamp order, oldest first.
    ///
    /// Pruning pops commits at or below the oldest pinned timestamp off the
    /// front, and removes each of their marks from `marks` unless a later
    /// commit has recorded it since, so its cost is amortized over the
    /// commits that recorded the pruned marks.
    history: VecDeque<Recorded>,

    /// For each name, the baton of the latest commit sequenced to it.
    ///
    /// A commit swaps its own baton in for each name it writes and awaits
    /// the one it replaced for the root to apply to. A name with no baton
    /// here has had no commit sequenced to it, and its root is the one in
    /// the published version.
    batons: HashMap<Name, Baton>,
}

impl Sequencer {
    /// A sequencer whose first commit timestamp follows `ts`, the
    /// timestamp of the database's initial version, with no marks recorded
    /// and no commit in flight.
    pub(crate) fn new(ts: TransactionTimestamp) -> Self {
        Self {
            ts,
            marks: HashMap::default(),
            history: VecDeque::new(),
            batons: HashMap::new(),
        }
    }

    /// Takes the next commit timestamp, which is above every one handed
    /// out before it.
    pub(crate) fn next_ts(&mut self) -> TransactionTimestamp {
        self.ts = self.ts.increment();
        self.ts
    }

    /// Sequences the commit of transaction `txn`, which started from the
    /// version `pin` and produced `marks`: checks its marks, unless
    /// `strategy` is `Overwrite`, takes its commit timestamp, prunes the
    /// records at or below the oldest pinned timestamp, and records its
    /// marks at its timestamp, which it returns.
    ///
    /// Fails with `WriteConflict`, naming a write of `txn` that a check
    /// mark was derived from, when that mark was recorded above the
    /// timestamp of `pin`. A failed commit leaves no trace: it takes no
    /// timestamp and records nothing.
    ///
    /// Both timestamps come from `pin`, so a caller cannot pass two that
    /// disagree, which is what makes pruning safe: `pin` is alive, so the
    /// oldest pinned timestamp is at or below its own, and a record at or
    /// below it cannot conflict with any open transaction, whose start
    /// timestamp is that of a version still alive, nor with any later one,
    /// which pins a version at least as new.
    pub(crate) fn sequence(
        &mut self,
        marks: Marks<'_>,
        txn: TransactionId,
        pin: &Version,
        strategy: ConflictStrategy,
    ) -> Result<TransactionTimestamp> {
        let (start, oldest) = (pin.ts, pin.oldest());

        match strategy {
            ConflictStrategy::Abort => marks
                .check
                .iter()
                .find(|c| self.marks.get(&c.mark).is_some_and(|ts| *ts > start))
                .map_or(Ok(()), |c| {
                    Err(StorageError::WriteConflict {
                        txn_id: u64::from(txn),
                        name: c.name.clone(),
                        key: c.key.clone(),
                    })
                }),
            ConflictStrategy::Overwrite => Ok(()),
        }?;

        let ts = self.next_ts();

        let Self {
            marks: map,
            history,
            ..
        } = self;
        let n = history.iter().take_while(|r| r.ts <= oldest).count();
        history.drain(..n).for_each(|r| {
            r.marks.into_iter().for_each(|m| {
                if let hash_map::Entry::Occupied(e) = map.entry(m)
                    && *e.get() <= oldest
                {
                    e.remove();
                }
            })
        });

        marks.record.iter().for_each(|m| {
            map.insert(*m, ts);
        });
        history.push_back(Recorded {
            ts,
            marks: marks.record,
        });
        Ok(ts)
    }
}

#[cfg(test)]
mod tests {
    use std::hash::BuildHasher;
    use std::sync::Arc;

    use imbl::OrdMap;
    use rumps_types::{global, key, value};
    use tokio::sync::mpsc;

    use super::*;
    use crate::version::{Backlog, Chain, Reclaimer};

    /// A version at `ts` on a chain whose oldest version alive is at
    /// `oldest`: the two timestamps `sequence` reads off a pin.
    ///
    /// Nothing supersedes it, so it releases no garbage and the dropped
    /// receiving end of the reclaimer is never reached.
    fn pin(ts: u64, oldest: u64) -> Version {
        let (tx, _) = mpsc::unbounded_channel();
        let reclaim = Reclaimer::new(tx, Arc::new(Backlog::default()));
        Version::new(
            TransactionTimestamp::from(ts),
            None,
            OrdMap::new(),
            Arc::new(Chain::new(reclaim, TransactionTimestamp::from(oldest))),
        )
    }

    /// Sequences a commit of `ops` under `strategy`, started at `start`,
    /// with nothing pinned below `oldest`.
    fn commit(
        s: &mut Sequencer,
        ops: &[(Name, Key, WriteOp)],
        start: u64,
        strategy: ConflictStrategy,
        oldest: u64,
    ) -> Result<u64> {
        let ms = Marks::new(ops.iter().map(|(n, k, op)| (n, k, op)))
            .ok_or_else(|| StorageError::InvalidOperation("no ops".into()))?;
        s.sequence(ms, TransactionId::from(1), &pin(start, oldest), strategy)
            .map(u64::from)
    }

    fn set(k: Key) -> (Name, Key, WriteOp) {
        (global!("O"), k, WriteOp::Set(value!(1)))
    }

    fn kill(k: Key) -> (Name, Key, WriteOp) {
        (global!("O"), k, WriteOp::KillSubtree)
    }

    /// Whether a commit of `b`, started before a commit of `a`, conflicts
    /// with it.
    fn conflicts(a: (Name, Key, WriteOp), b: (Name, Key, WriteOp)) -> bool {
        let mut s = Sequencer::new(TransactionTimestamp::from(0));
        let abort = ConflictStrategy::Abort;
        commit(&mut s, &[a], 0, abort, 0)
            .and_then(|_| commit(&mut s, &[b], 0, abort, 0))
            .is_err()
    }

    /// Commit timestamps follow the initial version's, in order.
    #[test]
    fn next_ts_follows_the_initial_timestamp() {
        let mut s = Sequencer::new(TransactionTimestamp::from(7));
        let ts: Vec<u64> = (0..3).map(|_| s.next_ts().into()).collect();
        assert_eq!(ts, vec![8, 9, 10]);
    }

    /// A mark hashes to itself.
    #[test]
    fn mark_hashes_to_itself() {
        let b = BuildHasherDefault::<MarkHasher>::default();
        let m = Mark::new(Kind::Point, &global!("A"), key![1].as_slice());
        assert_eq!(b.hash_one(m), m.0);
    }

    /// Marks differ by kind, name and key.
    #[test]
    fn marks_differ_by_kind_name_and_key() {
        let k = key![1];
        let a = Mark::new(Kind::Point, &global!("A"), k.as_slice());
        assert_ne!(a, Mark::new(Kind::Desc, &global!("A"), k.as_slice()));
        assert_ne!(a, Mark::new(Kind::Point, &global!("B"), k.as_slice()));
        assert_ne!(
            a,
            Mark::new(Kind::Point, &global!("A"), key![2].as_slice())
        );
        assert_eq!(a, Mark::new(Kind::Point, &global!("A"), k.as_slice()));
    }

    /// `1000` writes under one parent record one `Desc` mark per ancestor.
    #[test]
    fn marks_are_deduplicated() {
        let ops: Vec<_> = (0..1000).map(|i| set(key![123, i])).collect();
        let ms = Marks::new(ops.iter().map(|(n, k, op)| (n, k, op)));
        // One `Point` per write, and `Desc` of `{123}` and of `{}`
        assert_eq!(ms.as_ref().map(|m| m.record.len()), Some(1002));
        // One `Point` per write, and `Kill` of `{123}` and of `{}`
        assert_eq!(ms.map(|m| m.check.len()), Some(1002));
    }

    /// A commit with no ops has no marks.
    #[test]
    fn no_ops_no_marks() {
        assert_eq!(Marks::new(iter::empty()), None);
    }

    /// A `KillSet` produces the marks of a kill of its key.
    #[test]
    fn kill_set_marks_as_a_kill() {
        let ks = (global!("O"), key![1], WriteOp::KillSet(value!(5)));
        let k = kill(key![1]);
        let m = |(n, k, op): &(Name, Key, WriteOp)| {
            Marks::new(iter::once((n, k, op))).map(|m| m.record)
        };
        assert_eq!(m(&ks), m(&k));
    }

    /// Writes of the same key conflict; writes of siblings, or of a key
    /// and its descendants, do not.
    #[test]
    fn write_conflicts() {
        assert!(conflicts(set(key![1]), set(key![1])));
        assert!(!conflicts(set(key![1, "a"]), set(key![1, "b"])));
        assert!(!conflicts(set(key![1, "a"]), set(key![1])));
        assert!(!conflicts(set(key![1]), set(key![1, "a"])));
    }

    /// A kill conflicts with writes and kills at, beneath and above its
    /// key, in either order, and not with disjoint subtrees.
    #[test]
    fn kill_conflicts() {
        let w = || set(key![42, "ITEM", 7]);
        assert!(conflicts(kill(key![42]), w()));
        assert!(conflicts(w(), kill(key![42])));
        assert!(conflicts(kill(key![42]), kill(key![42, "ITEM"])));
        assert!(conflicts(kill(key![42, "ITEM"]), kill(key![42])));
        assert!(conflicts(kill(key![42]), set(key![42])));
        assert!(conflicts(set(key![42]), kill(key![42])));
        assert!(conflicts(kill(key![]), w()));
        assert!(conflicts(w(), kill(key![])));
        assert!(!conflicts(kill(key![42]), set(key![43, "ITEM", 1])));
        assert!(!conflicts(set(key![43, "ITEM", 1]), kill(key![42])));
    }

    /// A write already in a transaction's snapshot does not conflict.
    #[test]
    fn earlier_commits_do_not_conflict() {
        let mut s = Sequencer::new(TransactionTimestamp::from(0));
        let abort = ConflictStrategy::Abort;
        let ts = commit(&mut s, &[set(key![1])], 0, abort, 0);
        assert!(matches!(ts, Ok(1)));
        assert!(matches!(
            commit(&mut s, &[set(key![1])], 1, abort, 0),
            Ok(2)
        ));
    }

    /// A failed commit names the conflicting write, takes no timestamp and
    /// records nothing.
    #[test]
    fn failed_validation_leaves_no_trace() {
        let mut s = Sequencer::new(TransactionTimestamp::from(0));
        let abort = ConflictStrategy::Abort;
        assert!(commit(&mut s, &[kill(key![1])], 0, abort, 0).is_ok());
        let (marks, history) = (s.marks.clone(), s.history.clone());
        let r = commit(&mut s, &[set(key![2]), set(key![1, "x"])], 0, abort, 0);
        assert!(matches!(
            r,
            Err(StorageError::WriteConflict { txn_id: 1, ref key, .. })
                if *key == key![1, "x"]
        ));
        assert_eq!(s.marks, marks);
        assert_eq!(s.history, history);
        assert_eq!(s.next_ts(), TransactionTimestamp::from(2));
    }

    /// `Overwrite` skips the checks but still records, so a later `Abort`
    /// commit conflicts with it.
    #[test]
    fn overwrite_records() {
        let mut s = Sequencer::new(TransactionTimestamp::from(0));
        let abort = ConflictStrategy::Abort;
        let over = ConflictStrategy::Overwrite;
        assert!(commit(&mut s, &[set(key![1])], 0, abort, 0).is_ok());
        assert!(commit(&mut s, &[set(key![1])], 0, over, 0).is_ok());
        assert!(commit(&mut s, &[set(key![1])], 1, abort, 0).is_err());
    }

    /// Records at or below the oldest pinned timestamp are pruned, and a
    /// mark recorded again since is kept.
    #[test]
    fn records_are_pruned() {
        let mut s = Sequencer::new(TransactionTimestamp::from(0));
        let abort = ConflictStrategy::Abort;
        (0..100_000u64).for_each(|i| {
            assert!(
                commit(&mut s, &[set(key![i.cast_signed() % 7])], i, abort, i)
                    .is_ok()
            );
        });
        assert_eq!(s.history.len(), 1);
        // The last commit's `Point` and the `Desc` of `{}`
        assert_eq!(s.marks.len(), 2);
        let d = Mark::new(Kind::Desc, &global!("O"), &[]);
        assert_eq!(s.marks.get(&d), Some(&TransactionTimestamp::from(100_000)));
    }
}
