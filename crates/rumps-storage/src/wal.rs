//! Write-Ahead Log (WAL) for crash recovery and durability.
//!
//! The WAL ensures durability by logging all modifications before they are
//! applied to the main data file. The log is redo-only: recovery replays the
//! operations of committed transactions, and the operations of a transaction
//! that never committed are discarded rather than undone.
//!
//! # Components
//!
//! - [`WalRecord`]: The different record types that can be written
//! - [`WalWriter`]: Appends records to WAL files with configurable sync
//! - [`WalReader`]: Reads records sequentially with checksum verification
//! - [`SyncMode`]: When to sync writes to disk
//!
//! # Design: Logical Kill Records
//!
//! A KILL of a subtree (e.g., `KILL ^PATIENT(123)` which has children `NAME`,
//! `DOB`, `ADDR`) is logged as one `Kill` record naming the root of the
//! subtree, never as one record per deleted key. Recovery replays it by
//! killing the same subtree again.
//!
//! The log is redo-only, so the deleted data is never needed; producing the
//! record reads nothing from the tree, and its size does not depend on the
//! size of the subtree.

mod files;
mod format;
mod reader;
mod recovery;
mod writer;

use std::fmt::{self, Display};
use std::ops::Deref;

pub(crate) use reader::WalReader;
// Used by tests in submodules
#[allow(unused_imports)]
pub(crate) use recovery::{CommittedOp, WalOp, recover_from_dir};
use rumps_types::{Key, Name, Value};
use serde::{Deserialize, Serialize};
pub(crate) use writer::{PendingAppend, WalWriter};
pub use writer::{SyncMode, WalWriterConfig};

use crate::transaction::TransactionId;

/// A WAL sequence number - monotonically increasing across all WAL files.
///
/// Sequence numbers uniquely identify each record in the WAL and are used to:
/// - Order records for replay during recovery
/// - Detect gaps in the WAL (indicating corruption or missing files)
/// - Determine which archived files can be safely deleted after checkpointing
///
/// The sequence is formatted as 16-digit hex for consistency with archive filenames.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    Serialize,
    Deserialize
)]
#[repr(transparent)]
pub(crate) struct WalSequence(u64);

impl WalSequence {
    /// The zero sequence number (start of a fresh WAL).
    pub const ZERO: Self = Self(0);

    /// Get the next sequence number.
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }

    /// Saturating subtraction - returns `ZERO` if result would underflow.
    pub fn saturating_sub(self, n: u64) -> Self {
        Self(self.0.saturating_sub(n))
    }
}

impl Deref for WalSequence {
    type Target = u64;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<u64> for WalSequence {
    fn from(n: u64) -> Self {
        Self(n)
    }
}

impl From<WalSequence> for u64 {
    fn from(seq: WalSequence) -> Self {
        seq.0
    }
}

impl Display for WalSequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

/// A record in the Write-Ahead Log.
///
/// Each record represents either a transaction lifecycle event (begin, commit,
/// abort) or a single data modification operation (set, kill).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum WalRecord {
    /// Transaction has started.
    TxnBegin {
        /// The transaction's unique identifier.
        txn_id: TransactionId,
    },

    /// Transaction committed successfully.
    ///
    /// All operations from this transaction should be made durable.
    TxnCommit {
        /// The transaction's unique identifier.
        txn_id: TransactionId,
    },

    /// Transaction was aborted.
    ///
    /// All operations from this transaction should be discarded.
    TxnAbort {
        /// The transaction's unique identifier.
        txn_id: TransactionId,
    },

    /// A SET operation within a transaction.
    Set {
        /// The transaction performing this operation.
        txn_id: TransactionId,
        /// The variable name (global only; locals aren't persisted).
        name: Name,
        /// The key path.
        key: Key,
        /// The value being set.
        value: Value,
    },

    /// A KILL operation within a transaction.
    ///
    /// Removes `key` and every key beneath it; one record covers the whole
    /// subtree.
    Kill {
        /// The transaction performing this operation.
        txn_id: TransactionId,
        /// The variable name (global only; locals aren't persisted).
        name: Name,
        /// The key path of the root of the killed subtree.
        key: Key,
    },

    /// A checkpoint marker.
    ///
    /// Indicates that all data up to this point has been flushed to the main
    /// data file. WAL entries before this checkpoint can be discarded.
    Checkpoint {
        /// Monotonically increasing checkpoint sequence number.
        seq: WalSequence,
    },
}

// NOTE on tests: We obviously never test `Name::Local`s here because they are
// ephemeral. I.e. we can't (intentionally) round-trip a local, so everything
// below is a global (which is what will really be written)
#[cfg(test)]
mod tests {
    use rumps_types::{global, json, key};

    use super::*;

    #[test]
    fn txn_begin_roundtrip() {
        let rec = WalRecord::TxnBegin { txn_id: 42.into() };
        let bytes = bincode::serialize(&rec).expect("serialize");
        let decoded: WalRecord =
            bincode::deserialize(&bytes).expect("deserialize");
        assert_eq!(rec, decoded);
    }

    #[test]
    fn txn_commit_roundtrip() {
        let rec = WalRecord::TxnCommit { txn_id: 123.into() };
        let bytes = bincode::serialize(&rec).expect("serialize");
        let decoded: WalRecord =
            bincode::deserialize(&bytes).expect("deserialize");
        assert_eq!(rec, decoded);
    }

    #[test]
    fn txn_abort_roundtrip() {
        let rec = WalRecord::TxnAbort { txn_id: 999.into() };
        let bytes = bincode::serialize(&rec).expect("serialize");
        let decoded: WalRecord =
            bincode::deserialize(&bytes).expect("deserialize");
        assert_eq!(rec, decoded);
    }

    #[test]
    fn set_roundtrip() {
        let rec = WalRecord::Set {
            txn_id: 1.into(),
            name: global!("PATIENT"),
            key: key![123, "NAME"],
            value: "John".into(),
        };
        let bytes = bincode::serialize(&rec).expect("serialize");
        let decoded: WalRecord =
            bincode::deserialize(&bytes).expect("deserialize");
        assert_eq!(rec, decoded);
    }

    #[test]
    fn kill_roundtrip() {
        let rec = WalRecord::Kill {
            txn_id: 3.into(),
            name: global!("PATIENT"),
            key: key![123, "NAME"],
        };
        let bytes = bincode::serialize(&rec).expect("serialize");
        let decoded: WalRecord =
            bincode::deserialize(&bytes).expect("deserialize");
        assert_eq!(rec, decoded);
    }

    /// A `Kill` round trips whatever its key: the whole global, one
    /// subscript, or every subscript type
    #[test]
    fn kill_key_shapes_roundtrip() {
        let keys = [
            key![],
            key![1],
            key![false, -1.5, 'X', "NAME", json!({"a": [1, 2]})],
        ];

        keys.into_iter()
            .try_for_each(|key| {
                let rec = WalRecord::Kill {
                    txn_id: 4.into(),
                    name: global!("PATIENT"),
                    key,
                };
                let bytes = bincode::serialize(&rec)?;
                let decoded: WalRecord = bincode::deserialize(&bytes)?;
                assert_eq!(rec, decoded);
                Ok::<_, Box<bincode::ErrorKind>>(())
            })
            .expect("roundtrip");
    }

    #[test]
    fn checkpoint_roundtrip() {
        let rec = WalRecord::Checkpoint {
            seq: WalSequence::from(12345),
        };
        let bytes = bincode::serialize(&rec).expect("serialize");
        let decoded: WalRecord =
            bincode::deserialize(&bytes).expect("deserialize");
        assert_eq!(rec, decoded);
    }

    #[test]
    fn all_value_types_roundtrip() {
        let values: [Value; 7] = [
            "hello".into(),
            42i64.into(),
            i64::MIN.into(),
            3.14f64.into(),
            true.into(),
            'X'.into(),
            json!({"a": [1, null, "b"]}).into(),
        ];

        values
            .into_iter()
            .enumerate()
            .try_for_each(|(i, val)| {
                let rec = WalRecord::Set {
                    txn_id: (i as u64).into(),
                    name: global!("TEST"),
                    key: key![i as i64],
                    value: val,
                };
                let bytes = bincode::serialize(&rec)?;
                let decoded: WalRecord = bincode::deserialize(&bytes)?;
                assert_eq!(rec, decoded);
                Ok::<_, Box<bincode::ErrorKind>>(())
            })
            .expect("roundtrip");
    }

    #[test]
    fn encoding_sizes() {
        // Check bincode encoding overhead for each variant
        let txn_begin = WalRecord::TxnBegin { txn_id: 1.into() };
        let txn_commit = WalRecord::TxnCommit { txn_id: 1.into() };
        let checkpoint = WalRecord::Checkpoint {
            seq: WalSequence::from(1),
        };
        let set_minimal = WalRecord::Set {
            txn_id: 1.into(),
            name: global!("X"),
            key: key![1],
            value: 1i64.into(),
        };
        let kill_minimal = WalRecord::Kill {
            txn_id: 1.into(),
            name: global!("X"),
            key: key![1],
        };

        let sizes = [
            ("TxnBegin", bincode::serialize(&txn_begin).unwrap().len()),
            ("TxnCommit", bincode::serialize(&txn_commit).unwrap().len()),
            ("Checkpoint", bincode::serialize(&checkpoint).unwrap().len()),
            (
                "Set (minimal)",
                bincode::serialize(&set_minimal).unwrap().len(),
            ),
            (
                "Kill (minimal)",
                bincode::serialize(&kill_minimal).unwrap().len(),
            ),
        ];

        // Print sizes for inspection (visible with --nocapture)
        sizes.iter().for_each(|(name, size)| {
            eprintln!("{name}: {size} bytes");
        });

        // Sanity checks - these should be reasonably small
        assert!(sizes[0].1 <= 16, "TxnBegin too large: {}", sizes[0].1);
        assert!(sizes[1].1 <= 16, "TxnCommit too large: {}", sizes[1].1);
        assert!(sizes[2].1 <= 16, "Checkpoint too large: {}", sizes[2].1);
        // `Set` and `Kill` have more fields, but minimal versions should be
        // bounded; `Set` is `50` bytes and `Kill` `41` today
        assert!(sizes[3].1 <= 56, "Set too large: {}", sizes[3].1);
        assert!(sizes[4].1 <= 48, "Kill too large: {}", sizes[4].1);
    }

    // WalSequence tests

    #[test]
    fn seq_zero_constant() {
        assert_eq!(*WalSequence::ZERO, 0);
    }

    #[test]
    fn seq_from_and_deref() {
        let seq: WalSequence = 42u64.into();
        assert_eq!(*seq, 42);
    }

    #[test]
    fn seq_next_increments() {
        let seq: WalSequence = 10u64.into();
        assert_eq!(*seq.next(), 11);
    }

    #[test]
    fn seq_saturating_sub() {
        let seq: WalSequence = 10u64.into();
        assert_eq!(*seq.saturating_sub(3), 7);
        assert_eq!(
            WalSequence::from(5u64).saturating_sub(10),
            WalSequence::ZERO
        );
    }

    #[test]
    fn seq_display_hex() {
        assert_eq!(format!("{}", WalSequence::ZERO), "0000000000000000");
        assert_eq!(
            format!("{}", WalSequence::from(255u64)),
            "00000000000000ff"
        );
        assert_eq!(
            format!("{}", WalSequence::from(u64::MAX)),
            "ffffffffffffffff"
        );
    }

    #[test]
    fn seq_ordering() {
        let a: WalSequence = 1u64.into();
        let b: WalSequence = 2u64.into();
        assert!(a < b);
        assert!(b > a);
        assert_eq!(b, 2u64.into());
    }
}
