//! The sequencer: the one short ordering point every commit passes through.
//!
//! Under its mutex a commit checks its conflict marks against those
//! recorded since it started, takes its commit timestamp, records its own
//! marks, hands its WAL batch to the WAL task, and takes its place in the
//! apply order of every name it writes. A commit prepares what does not
//! depend on that order, its marks and its WAL records, before it takes the
//! lock, so that the section is map operations and one channel send.

use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};

use rumps_types::Name;
use tokio::sync::oneshot;

use crate::error::Result;
use crate::node::NodeId;
use crate::transaction::TransactionTimestamp;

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
pub(crate) struct Mark(u64);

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
}

#[cfg(test)]
mod tests {
    use std::hash::BuildHasher;

    use super::*;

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
        assert_eq!(b.hash_one(Mark(0xdead_beef)), 0xdead_beef);
    }
}
