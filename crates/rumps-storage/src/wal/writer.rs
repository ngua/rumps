//! WAL writer for appending records and managing file rotation.
//!
//! # Construction
//!
//! `WalWriter` cannot be constructed directly. Instead, use the
//! [`WalReader::into_writer`] method:
//!
//! ```ignore
//! let mut reader = WalReader::open(dir).await?;
//! while let Some(entry) = reader.next().await? {
//!     // Handle recovery...
//! }
//! let writer = reader.into_writer(cfg).await?;
//! ```
//!
//! See the [`reader`] module documentation for the rationale behind
//! this design.
//!
//! # Thread Safety
//!
//! `WalWriter` uses channels internally and is safe to share via
//! `Arc<WalWriter>` across tasks. The background task serializes
//! all file operations.
//!
//! # Group Commit
//!
//! When multiple tasks call [`sync`] concurrently, their requests are
//! batched into a single `fsync()` call. This amortizes the cost of
//! durable writes across many transactions.
//!
//! Appends are batched the same way, into a single write syscall, and
//! [`append_batch`] logs a whole group of records at once without letting
//! another task's record fall between them.
//!
//! [`WalReader::into_writer`]: super::WalReader::into_writer
//! [`reader`]: super::reader
//! [`sync`]: WalWriter::sync
//! [`append_batch`]: WalWriter::append_batch

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::fs::{self, File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use super::files::WalFileInfo;
use super::format::{FileHeader, RecordHeader};
use super::{WalRecord, WalSequence};
use crate::error::{Result, StorageError};

/// When to sync WAL data to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Sync on every write (slowest but safest).
    ///
    /// Each [`append`] call is immediately flushed and synced to disk.
    /// Maximum durability, minimum performance.
    ///
    /// [`append`]: WalWriter::append
    Immediate,

    /// Sync only on transaction commit.
    ///
    /// Writes are buffered until [`sync`] is explicitly called.
    /// Good balance of durability and performance.
    ///
    /// [`sync`]: WalWriter::sync
    #[default]
    OnCommit,

    /// Sync periodically at a specified interval.
    ///
    /// A background task (managed externally) should call [`sync`]
    /// at the specified interval. Until then, writes are buffered.
    ///
    /// [`sync`]: WalWriter::sync
    Periodic(Duration),

    /// Never explicitly sync; rely on OS page cache flush.
    ///
    /// Highest throughput, but a crash may lose recent commits.
    /// Useful for batch imports, analytics workloads, or development.
    Relaxed,
}

impl SyncMode {
    /// Converts to raw `(mode, interval_ms)` for metadata serialization.
    pub(crate) fn to_raw(self) -> (u8, u64) {
        match self {
            Self::Immediate => (0, 0),
            Self::OnCommit => (1, 0),
            Self::Periodic(d) => (2, d.as_millis() as u64),
            Self::Relaxed => (3, 0),
        }
    }
}

/// Configuration for [`WalWriter`].
#[derive(Debug, Clone)]
pub struct WalWriterConfig {
    /// When to sync writes to disk.
    pub sync_mode: SyncMode,

    /// Maximum WAL file size in bytes before rotation.
    ///
    /// When the current file exceeds this threshold, a new file
    /// is created. Default: `64` MiB.
    pub max_file_size: u64,
}

impl Default for WalWriterConfig {
    fn default() -> Self {
        Self {
            sync_mode: SyncMode::default(),
            max_file_size: 64 * 1024 * 1024, // 64 MiB
        }
    }
}

/// Commands sent to the WAL background task.
enum WalCommand {
    /// Append `recs` contiguously; `reply` receives the sequence of the last
    /// one. Never sent with an empty `recs`.
    AppendBatch {
        recs: Vec<WalRecord>,
        reply: oneshot::Sender<Result<WalSequence>>,
    },
    Sync {
        reply: oneshot::Sender<Result<()>>,
    },
    Rotate {
        reply: oneshot::Sender<Result<()>>,
    },
    Checkpoint {
        flushed_seq: WalSequence,
        reply: oneshot::Sender<Result<WalSequence>>,
    },
    /// Graceful shutdown - sync and exit.
    Shutdown {
        reply: oneshot::Sender<Result<()>>,
    },
}

/// Signal from command handlers indicating whether the task should continue or exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskSignal {
    Continue,
    Shutdown,
}

impl TaskSignal {
    /// Combine two signals - `Shutdown` takes precedence.
    fn or(self, other: Self) -> Self {
        match self {
            Self::Shutdown => Self::Shutdown,
            Self::Continue => other,
        }
    }
}

/// Background task state that owns the WAL file exclusively.
struct WalTask {
    dir: PathBuf,
    cfg: WalWriterConfig,
    file: File,
    path: PathBuf,
    file_size: u64,
    next_seq: WalSequence,
    first_seq_in_file: WalSequence,
    rx: mpsc::Receiver<WalCommand>,
}

impl WalTask {
    /// Main loop: receive commands and handle them.
    async fn run(mut self) {
        while let Some(cmd) = self.rx.recv().await {
            let signal = self.handle_cmd(cmd).await;

            match signal {
                TaskSignal::Continue => {}
                TaskSignal::Shutdown => self.rx.close(),
            }
        }
    }

    /// Dispatch a command and return whether to continue or shutdown.
    async fn handle_cmd(&mut self, cmd: WalCommand) -> TaskSignal {
        match cmd {
            WalCommand::AppendBatch { recs, reply } => {
                self.handle_append_batched(recs, reply).await
            }
            WalCommand::Sync { reply } => self.handle_sync_batched(reply).await,
            WalCommand::Rotate { reply } => {
                let result = self.handle_rotate().await;
                let _ = reply.send(result);
                TaskSignal::Continue
            }
            WalCommand::Checkpoint { flushed_seq, reply } => {
                let result = self.handle_checkpoint(flushed_seq).await;
                let _ = reply.send(result);
                TaskSignal::Continue
            }
            WalCommand::Shutdown { reply } => {
                let result =
                    self.file.sync_all().await.map_err(StorageError::from);
                let _ = reply.send(result);
                TaskSignal::Shutdown
            }
        }
    }

    /// Handle an append of the group `recs`, batching any pending appends via
    /// `try_recv`.
    ///
    /// The other commands gathered meanwhile run only after the batch is
    /// written, in the order they arrived, so none of them overtakes an
    /// append that arrived before it. An `fsync` run first would let a
    /// commit whose records are still in the batch be reported durable.
    /// Deferring never runs a command too early: a `Sync` covers more bytes
    /// than it was asked to; a `Rotate` leaves the appends that arrived
    /// before it in the older file, and the ones gathered after it as
    /// well, which costs nothing, since `write_batch` holds the file
    /// within `max_file_size` on its own and recovery reads the files in
    /// sequence order; a `Checkpoint` archives the batch above
    /// `flushed_seq`, so `cleanup_archived_files` keeps it; and a
    /// `Shutdown` syncs the batch too.
    async fn handle_append_batched(
        &mut self,
        recs: Vec<WalRecord>,
        reply: oneshot::Sender<Result<WalSequence>>,
    ) -> TaskSignal {
        let mut batch = vec![(recs, reply)];
        let mut deferred = VecDeque::new();

        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                WalCommand::AppendBatch { recs, reply } => {
                    batch.push((recs, reply))
                }
                other => deferred.push_back(other),
            }
        }

        self.handle_append_batch(batch).await;

        let mut signal = TaskSignal::Continue;
        while let Some(cmd) = deferred.pop_front() {
            signal = signal.or(self.handle_interleaved(cmd).await);
        }
        signal
    }

    /// Handle a sync command, batching any pending syncs via `try_recv` (group commit).
    async fn handle_sync_batched(
        &mut self,
        reply: oneshot::Sender<Result<()>>,
    ) -> TaskSignal {
        let mut waiters = vec![reply];
        let mut signal = TaskSignal::Continue;

        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                WalCommand::Sync { reply } => waiters.push(reply),
                other => {
                    signal = signal.or(self.handle_interleaved(other).await)
                }
            }
        }

        // One fsync for all waiters
        let result = self.file.sync_all().await;
        let err_msg = result.as_ref().err().map(|e| e.to_string());

        waiters.into_iter().for_each(|w| {
            let r = err_msg.as_ref().map_or(Ok(()), |msg| {
                Err(StorageError::IoGeneric(io::Error::other(msg.clone())))
            });
            let _ = w.send(r);
        });

        signal
    }

    /// Handle commands that arrive interleaved during batch collection.
    async fn handle_interleaved(&mut self, cmd: WalCommand) -> TaskSignal {
        match cmd {
            // An append arrived while batching another command type; it must
            // be processed immediately to avoid dropping the reply channel
            WalCommand::AppendBatch { recs, reply } => {
                self.handle_append_batch(vec![(recs, reply)]).await;
                TaskSignal::Continue
            }
            WalCommand::Sync { reply } => {
                let result = self.file.sync_all().await;
                let _ = reply.send(result.map_err(StorageError::from));
                TaskSignal::Continue
            }
            WalCommand::Rotate { reply } => {
                let result = self.handle_rotate().await;
                let _ = reply.send(result);
                TaskSignal::Continue
            }
            WalCommand::Checkpoint { flushed_seq, reply } => {
                let result = self.handle_checkpoint(flushed_seq).await;
                let _ = reply.send(result);
                TaskSignal::Continue
            }
            WalCommand::Shutdown { reply } => {
                let result =
                    self.file.sync_all().await.map_err(StorageError::from);
                let _ = reply.send(result);
                TaskSignal::Shutdown
            }
        }
    }

    /// Append groups of records to the WAL with a single write syscall.
    ///
    /// Each group's records get consecutive sequence numbers and are written
    /// in order, with no record of another group between them; each group's
    /// reply receives the sequence of its last record. A group that cannot be
    /// serialized fails alone; a failure of the file itself fails every
    /// group.
    async fn handle_append_batch(
        &mut self,
        batch: Vec<(Vec<WalRecord>, oneshot::Sender<Result<WalSequence>>)>,
    ) {
        let (groups, replies): (Vec<_>, Vec<_>) = batch.into_iter().unzip();

        match self.write_batch(&groups).await {
            Ok(results) => {
                replies.into_iter().zip(results).for_each(|(reply, r)| {
                    let _ = reply.send(r);
                })
            }
            Err(e) => replies.into_iter().for_each(|reply| {
                let _ = reply.send(Err(StorageError::IoGeneric(
                    io::Error::other(e.to_string()),
                )));
            }),
        }
    }

    /// Frame every record of `groups` into one buffer and write it, rotating
    /// first if the buffer would overflow the current file, so a group never
    /// spans two files. Returns each group's own outcome: the sequence of its
    /// last record, or the error that kept it out of the write.
    ///
    /// A group whose records fail to serialize contributes no bytes and
    /// consumes no sequence number, so the groups around it are still
    /// written. An error from the file is returned whole, since the groups
    /// share one write.
    async fn write_batch(
        &mut self,
        groups: &[Vec<WalRecord>],
    ) -> Result<Vec<Result<WalSequence>>> {
        let n = groups.iter().map(Vec::len).sum::<usize>();
        let mut buf = Vec::with_capacity(n * (RecordHeader::SIZE + 256));

        let (next, results) = groups.iter().fold(
            (self.next_seq, Vec::with_capacity(groups.len())),
            |(seq, mut results), recs| {
                let at = buf.len();
                let framed = recs.iter().try_fold(seq, |seq, rec| {
                    // Each record is framed in place: its payload is
                    // serialized straight into `buf`, then its header is
                    // written over the slot reserved ahead of it. Serializing
                    // into a scratch buffer and appending would read clearer
                    // but copy the payload twice, and a payload holds a whole
                    // `Value`, up to `max_value_bytes` long
                    let hdr = buf.len();
                    let start = hdr + RecordHeader::SIZE;
                    buf.resize(start, 0);
                    bincode::serialize_into(&mut buf, rec).map_err(|e| {
                        StorageError::Serialization(format!("WAL record: {e}"))
                    })?;

                    let bytes = buf
                        .get(start..)
                        .map(|p| RecordHeader::new(seq, p).to_bytes());
                    bytes
                        .zip(buf.get_mut(hdr..start))
                        .map(|(b, h)| h.copy_from_slice(&b))
                        .ok_or_else(|| {
                            StorageError::Serialization(
                                "WAL record frame".into(),
                            )
                        })?;

                    Ok::<_, StorageError>(seq.next())
                });

                match framed {
                    Ok(next) => {
                        results.push(Ok(next.saturating_sub(1)));
                        (next, results)
                    }
                    Err(e) => {
                        // Drop the header slot and payload bytes that the
                        // failing record and the ones before it left behind
                        buf.truncate(at);
                        results.push(Err(e));
                        (seq, results)
                    }
                }
            },
        );

        let size = buf.len() as u64;
        if size == 0 {
            // Every group failed to serialize, so there is nothing to write
            Ok(results)
        } else {
            if self.file_size + size > self.cfg.max_file_size {
                self.handle_rotate().await
            } else {
                Ok(())
            }?;

            // Rotation names the archive after `next_seq`, so advance it
            // only now
            self.next_seq = next;
            self.file.write_all(&buf).await?;
            self.file_size += size;

            if self.cfg.sync_mode == SyncMode::Immediate {
                self.file.sync_all().await
            } else {
                Ok(())
            }?;

            Ok(results)
        }
    }

    /// Rotate to a new WAL file.
    async fn handle_rotate(&mut self) -> Result<()> {
        // Sync current file before rotation
        self.file.sync_all().await?;

        // Rename old file with sequence range suffix
        let old_path = self.path.clone();
        let new_name = format!(
            "wal.{:016x}-{:016x}.log",
            *self.first_seq_in_file,
            *self.next_seq.saturating_sub(1)
        );
        let archive_path = self.dir.join(new_name);
        fs::rename(&old_path, &archive_path).await?;

        // Create new file
        let (file, file_size) =
            Self::create_new_file(&old_path, self.next_seq).await?;

        self.file = file;
        self.path = old_path;
        self.file_size = file_size;
        self.first_seq_in_file = self.next_seq;

        Ok(())
    }

    /// Perform a WAL checkpoint.
    async fn handle_checkpoint(
        &mut self,
        flushed_seq: WalSequence,
    ) -> Result<WalSequence> {
        // Write checkpoint record; `write_batch` yields one result per group,
        // and this call gives it a single group of one record
        let results = self
            .write_batch(&[vec![WalRecord::Checkpoint { seq: flushed_seq }]])
            .await?;
        let checkpoint_seq =
            results.into_iter().next().unwrap_or_else(|| {
                Err(StorageError::InvalidOperation("empty WAL batch".into()))
            })?;

        // Sync to ensure checkpoint is durable
        self.file.sync_all().await?;

        // Rotate to start fresh file
        self.handle_rotate().await?;

        // Clean up old archived files
        self.cleanup_archived_files(flushed_seq).await?;

        Ok(checkpoint_seq)
    }

    /// Create a new WAL file with the given first sequence number.
    async fn create_new_file(
        path: &Path,
        first_seq: WalSequence,
    ) -> Result<(File, u64)> {
        let mut file = OpenOptions::new()
            .write(true)
            .read(true)
            .create(true)
            .truncate(true)
            .open(path)
            .await?;

        // Write file header
        let hdr = FileHeader::new(first_seq);
        file.write_all(&hdr.to_bytes()).await?;
        file.sync_all().await?;

        Ok((file, FileHeader::SIZE as u64))
    }

    /// Delete archived WAL files that are entirely before the checkpoint.
    async fn cleanup_archived_files(
        &self,
        checkpoint_seq: WalSequence,
    ) -> Result<()> {
        let mut entries = fs::read_dir(&self.dir).await?;

        // Collect files to delete
        let mut to_delete = Vec::new();

        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();

            if let Some(info) =
                WalFileInfo::from_archive_name(entry.path(), &name_str)
                && info.last_seq.is_some_and(|seq| seq <= checkpoint_seq)
            {
                to_delete.push(info.path);
            }
        }

        // Delete old files
        futures::future::try_join_all(to_delete.iter().map(fs::remove_file))
            .await?;

        Ok(())
    }
}

/// A batch handed to the WAL task by [`WalWriter::send_batch`], whose
/// position in the log is already fixed but which may not be written yet.
#[derive(Debug)]
pub(crate) struct PendingAppend(oneshot::Receiver<Result<WalSequence>>);

impl PendingAppend {
    /// Waits for the batch to be written, and returns the sequence of its
    /// last record.
    pub(crate) async fn wait(self) -> Result<WalSequence> {
        self.0.await.map_err(|_| StorageError::WalShutdown)?
    }
}

/// WAL writer that appends records and manages file rotation.
///
/// # Construction
///
/// This type cannot be constructed directly. Use [`WalReader::into_writer`]:
///
/// ```ignore
/// let reader = WalReader::open(dir).await?;
/// // ... iterate for recovery ...
/// let writer = reader.into_writer(cfg).await?;
/// ```
///
/// # Group Commit
///
/// Concurrent [`sync`] calls are automatically batched into a single
/// `fsync()` operation, improving throughput under concurrent workloads.
/// Concurrent appends are likewise batched into a single write syscall,
/// and each [`append_batch`] call keeps its own records contiguous: they
/// take consecutive sequence numbers in one file, with no other record
/// between them, so a transaction can log all of its writes and its commit
/// marker in one call.
///
/// # Shutdown
///
/// Call [`shutdown`] for graceful termination. This ensures all pending
/// writes are synced and the background task exits cleanly. Dropping
/// without calling `shutdown` will abort the background task.
///
/// [`WalReader::into_writer`]: super::WalReader::into_writer
/// [`sync`]: Self::sync
/// [`append_batch`]: Self::append_batch
/// [`shutdown`]: Self::shutdown
pub(crate) struct WalWriter {
    tx: mpsc::Sender<WalCommand>,
    task_handle: tokio::task::JoinHandle<()>,
    dir: PathBuf,
    cfg: WalWriterConfig,
}

impl WalWriter {
    /// Create a writer from a reader.
    ///
    /// This is called by `WalReader::into_writer` and should not be
    /// used directly. It consumes the reader, reopens the file for
    /// appending, and spawns the background task.
    ///
    /// If only archived files exist (no active `wal.log`), a new one
    /// is created continuing from the reader's next sequence number.
    pub(super) async fn from_reader(
        reader: super::WalReader,
        cfg: WalWriterConfig,
    ) -> Result<Self> {
        let has_active = reader.files.iter().any(WalFileInfo::is_active);

        let (file, path, file_size, next_seq, first_seq) = if has_active {
            // Close read-only handle
            drop(reader.file);

            // Reopen with append mode
            let file = OpenOptions::new()
                .read(true)
                .append(true)
                .open(&reader.path)
                .await?;

            (
                file,
                reader.path,
                reader.file_size,
                reader.next_seq,
                reader.first_seq,
            )
        } else {
            // Only archives exist - create new wal.log
            let path = reader.dir.join("wal.log");
            let first_seq = reader.next_seq;

            let (file, file_size) =
                WalTask::create_new_file(&path, first_seq).await?;

            // Reopen in append mode
            drop(file);
            let file = OpenOptions::new()
                .read(true)
                .append(true)
                .open(&path)
                .await?;

            (file, path, file_size, first_seq, first_seq)
        };

        let (tx, rx) = mpsc::channel(256);

        let task = WalTask {
            dir: reader.dir.clone(),
            cfg: cfg.clone(),
            file,
            path,
            file_size,
            next_seq,
            first_seq_in_file: first_seq,
            rx,
        };

        let task_handle = tokio::spawn(task.run());

        Ok(Self {
            tx,
            task_handle,
            dir: reader.dir,
            cfg,
        })
    }

    /// Append a WAL record and return its sequence number.
    ///
    /// Only for tests; a commit sends all of its records with one
    /// [`send_batch`](Self::send_batch).
    ///
    /// The record is serialized and written to the current WAL file.
    /// If `SyncMode::Immediate`, the write is synced before returning.
    ///
    /// # Rotation
    ///
    /// If appending would exceed `max_file_size`, the current file
    /// is rotated first.
    #[cfg(test)]
    pub(crate) async fn append(&self, rec: &WalRecord) -> Result<WalSequence> {
        self.append_batch(vec![rec.clone()]).await
    }

    /// Append `recs` and return the sequence number of the last one.
    ///
    /// The records are written contiguously, in order: they get consecutive
    /// sequence numbers, go to the same file in one write, and no other
    /// record falls between them. If `SyncMode::Immediate`, the write is
    /// synced before returning.
    ///
    /// Fails with `InvalidOperation` when `recs` is empty, since there is
    /// then no last record.
    ///
    /// # Rotation
    ///
    /// If appending would exceed `max_file_size`, the current file is rotated
    /// first; a batch larger than `max_file_size` is still written whole.
    pub(crate) async fn append_batch(
        &self,
        recs: Vec<WalRecord>,
    ) -> Result<WalSequence> {
        self.send_batch(recs).await?.wait().await
    }

    /// Hands `recs` to the background task as one batch, without waiting
    /// for it to be written, and returns the handle that waits for it.
    ///
    /// The task writes batches in the order their sends complete, so
    /// callers that send one at a time, under a lock, fix the order of
    /// their batches in the log before any of them is written. The batch is
    /// written as [`append_batch`](Self::append_batch) describes, whether
    /// or not the handle is awaited.
    ///
    /// Fails with `InvalidOperation` when `recs` is empty, since there is
    /// then no last record.
    pub(crate) async fn send_batch(
        &self,
        recs: Vec<WalRecord>,
    ) -> Result<PendingAppend> {
        if recs.is_empty() {
            Err(StorageError::InvalidOperation("empty WAL batch".into()))
        } else {
            Ok(())
        }?;

        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WalCommand::AppendBatch { recs, reply: tx })
            .await
            .map_err(|_| StorageError::WalShutdown)?;
        Ok(PendingAppend(rx))
    }

    /// Explicitly flush and sync the WAL to disk.
    ///
    /// Call this after committing a transaction when using
    /// `SyncMode::OnCommit` or `SyncMode::Periodic`.
    ///
    /// # Group Commit
    ///
    /// Concurrent calls to this method are batched: if multiple tasks
    /// call `sync()` while an fsync is in progress, they all share
    /// the result of a single fsync operation.
    pub(crate) async fn sync(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WalCommand::Sync { reply: tx })
            .await
            .map_err(|_| StorageError::WalShutdown)?;
        rx.await.map_err(|_| StorageError::WalShutdown)?
    }

    /// Sync if the current mode requires it at commit time.
    ///
    /// - `Immediate`: No-op (already synced on append)
    /// - `OnCommit`: Performs fsync
    /// - `Periodic`: No-op (background task handles it)
    /// - `Relaxed`: No-op (rely on OS page cache)
    pub(crate) async fn sync_if_needed(&self) -> Result<()> {
        match self.cfg.sync_mode {
            SyncMode::OnCommit => self.sync().await,
            SyncMode::Immediate | SyncMode::Periodic(_) | SyncMode::Relaxed => {
                Ok(())
            }
        }
    }

    /// Force rotation to a new WAL file.
    ///
    /// Useful for checkpointing when you want to start fresh.
    pub(crate) async fn rotate(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WalCommand::Rotate { reply: tx })
            .await
            .map_err(|_| StorageError::WalShutdown)?;
        rx.await.map_err(|_| StorageError::WalShutdown)?
    }

    /// Perform a WAL checkpoint.
    ///
    /// Checkpointing is a two-phase process:
    /// 1. Write a `Checkpoint` record to mark the point where all prior
    ///    operations have been flushed to the main data file
    /// 2. Delete archived WAL files that are entirely before the checkpoint
    ///
    /// `flushed_seq` is the sequence number up to which all data has been
    /// flushed to disk; operations at or before it are safe to discard.
    ///
    /// # Rotation
    ///
    /// After writing the checkpoint, the current WAL file is rotated so
    /// the checkpoint begins a new file. This makes it easier to delete
    /// old files: any archived file whose `last_seq <= flushed_seq` can
    /// be safely removed.
    pub(crate) async fn checkpoint(
        &self,
        flushed_seq: WalSequence,
    ) -> Result<WalSequence> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WalCommand::Checkpoint {
                flushed_seq,
                reply: tx,
            })
            .await
            .map_err(|_| StorageError::WalShutdown)?;
        rx.await.map_err(|_| StorageError::WalShutdown)?
    }

    /// Get the sync mode.
    pub(crate) fn sync_mode(&self) -> SyncMode {
        self.cfg.sync_mode
    }

    /// Get the maximum file size before rotation.
    pub(crate) fn max_file_size(&self) -> u64 {
        self.cfg.max_file_size
    }

    /// Get the directory containing WAL files.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Request graceful shutdown of the WAL writer.
    ///
    /// This syncs all pending writes and signals the background task to exit.
    /// After calling this, all operations will fail with `WalShutdown`.
    ///
    /// This method does NOT wait for the background task to fully exit.
    /// Use [`shutdown`] if you need to wait for complete termination.
    ///
    /// [`shutdown`]: Self::shutdown
    pub(crate) async fn request_shutdown(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WalCommand::Shutdown { reply: tx })
            .await
            .map_err(|_| StorageError::WalShutdown)?;
        rx.await.map_err(|_| StorageError::WalShutdown)?
    }

    /// Gracefully shut down the WAL writer and wait for completion.
    ///
    /// This syncs all pending writes and waits for the background task to
    /// fully exit. After shutdown, all operations will fail with `WalShutdown`.
    ///
    /// Call this before dropping the writer to ensure clean termination.
    /// If not called, the background task will be aborted on drop.
    pub(crate) async fn shutdown(self) -> Result<()> {
        self.request_shutdown().await?;
        // Wait for task to fully exit
        let _ = self.task_handle.await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rumps_types::{global, key};
    use tempfile::TempDir;

    use super::*;
    use crate::transaction::TransactionId;
    use crate::wal::WalReader;

    /// Helper: open reader and convert to writer.
    async fn open_writer(dir: &Path, cfg: WalWriterConfig) -> WalWriter {
        let mut reader = WalReader::open(dir).await.expect("open reader");
        // Drain any existing records
        while reader.next().await.expect("next").is_some() {}
        reader.into_writer(cfg).await.expect("into_writer")
    }

    async fn temp_writer(cfg: WalWriterConfig) -> (WalWriter, TempDir) {
        let dir = TempDir::new().expect("temp dir");
        let writer = open_writer(dir.path(), cfg).await;
        (writer, dir)
    }

    #[tokio::test]
    async fn creates_wal_file() {
        let (_writer, dir) = temp_writer(WalWriterConfig::default()).await;

        let wal_path = dir.path().join("wal.log");
        assert!(wal_path.exists());
    }

    #[tokio::test]
    async fn append_returns_incrementing_seqs() {
        let (writer, _dir) = temp_writer(WalWriterConfig::default()).await;

        let rec1 = WalRecord::TxnBegin {
            txn_id: TransactionId::from(1),
        };
        let rec2 = WalRecord::TxnCommit {
            txn_id: TransactionId::from(1),
        };

        let seq1 = writer.append(&rec1).await.expect("append");
        let seq2 = writer.append(&rec2).await.expect("append");

        assert_eq!(seq1, WalSequence::ZERO);
        assert_eq!(seq2, WalSequence::from(1));
    }

    /// A transaction's records: begin, two sets and commit.
    fn txn_recs(id: u64) -> Vec<WalRecord> {
        let txn_id = TransactionId::from(id);
        vec![
            WalRecord::TxnBegin { txn_id },
            WalRecord::Set {
                txn_id,
                name: global!("X"),
                key: key![id as i64, "a"],
                value: "value".into(),
            },
            WalRecord::Set {
                txn_id,
                name: global!("X"),
                key: key![id as i64, "b"],
                value: (id as i64).into(),
            },
            WalRecord::TxnCommit { txn_id },
        ]
    }

    #[tokio::test]
    async fn append_batch_returns_last_seq() {
        let (writer, _dir) = temp_writer(WalWriterConfig::default()).await;

        let first = writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append");
        let last = writer.append_batch(txn_recs(2)).await.expect("batch");
        let next = writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(3),
            })
            .await
            .expect("append");

        assert_eq!(first, WalSequence::ZERO);
        assert_eq!(last, WalSequence::from(4));
        assert_eq!(next, WalSequence::from(5));
    }

    #[tokio::test]
    async fn append_batch_rejects_empty() {
        let (writer, _dir) = temp_writer(WalWriterConfig::default()).await;

        let res = writer.append_batch(Vec::new()).await;
        assert!(matches!(res, Err(StorageError::InvalidOperation(_))));

        // An empty batch consumes no sequence number
        let seq = writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append");
        assert_eq!(seq, WalSequence::ZERO);
    }

    #[tokio::test]
    async fn concurrent_batches_are_contiguous() {
        let dir = TempDir::new().expect("temp dir");
        let writer = open_writer(dir.path(), WalWriterConfig::default()).await;

        let lasts: Vec<WalSequence> = futures::future::try_join_all(
            (0..10).map(|i| writer.append_batch(txn_recs(i))),
        )
        .await
        .expect("all batches succeed");
        writer.shutdown().await.expect("shutdown");

        let mut reader = WalReader::open(dir.path()).await.expect("open");
        let mut entries = Vec::new();
        while let Some(e) = reader.next().await.expect("next") {
            entries.push(e);
        }
        assert_eq!(entries.len(), 40);

        // Each batch occupies exactly the `4` sequences ending at its last,
        // in the order it was given
        lasts.iter().zip(0..10).for_each(|(last, i)| {
            let first = last.saturating_sub(3);
            let recs: Vec<WalRecord> = entries
                .iter()
                .filter(|e| e.seq >= first && e.seq <= *last)
                .map(|e| e.record.clone())
                .collect();
            assert_eq!(recs, txn_recs(i), "batch {i} ending at {last}");
        });
    }

    #[tokio::test]
    async fn append_batch_rotates_before_writing() {
        let cfg = WalWriterConfig {
            sync_mode: SyncMode::OnCommit,
            max_file_size: 100,
        };
        let (writer, dir) = temp_writer(cfg).await;

        let rec = WalRecord::Set {
            txn_id: TransactionId::from(1),
            name: global!("TEST"),
            key: key!["abc"],
            value: "value".into(),
        };

        // Fits in the first file
        writer.append(&rec).await.expect("append");
        // Overflows it, so the whole batch goes to the next file
        let last = writer
            .append_batch(vec![rec.clone(), rec.clone(), rec])
            .await
            .expect("batch");
        writer.sync().await.expect("sync");
        assert_eq!(last, WalSequence::from(3));

        let archives: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains('-'))
            .collect();
        assert_eq!(archives, ["wal.0000000000000000-0000000000000000.log"]);

        let hdr = FileHeader::read(&dir.path().join("wal.log"))
            .await
            .expect("header");
        assert_eq!(hdr.first_seq, WalSequence::from(1));
    }

    #[tokio::test]
    async fn sync_mode_immediate_syncs() {
        let cfg = WalWriterConfig {
            sync_mode: SyncMode::Immediate,
            ..Default::default()
        };
        let (writer, _dir) = temp_writer(cfg).await;

        let rec = WalRecord::TxnBegin {
            txn_id: TransactionId::from(1),
        };
        // Should not panic; sync happens internally
        writer.append(&rec).await.expect("append");
    }

    #[tokio::test]
    async fn reopen_continues_seq() {
        let dir = TempDir::new().expect("temp dir");

        // Write some records
        let seq_after_first = {
            let writer =
                open_writer(dir.path(), WalWriterConfig::default()).await;
            writer
                .append(&WalRecord::TxnBegin {
                    txn_id: TransactionId::from(1),
                })
                .await
                .expect("append");
            let seq = writer
                .append(&WalRecord::TxnCommit {
                    txn_id: TransactionId::from(1),
                })
                .await
                .expect("append");
            writer.sync().await.expect("sync");
            seq
        };

        // Reopen and verify seq continues
        {
            let writer =
                open_writer(dir.path(), WalWriterConfig::default()).await;

            let seq = writer
                .append(&WalRecord::TxnBegin {
                    txn_id: TransactionId::from(2),
                })
                .await
                .expect("append");
            // seq_after_first was 1, so next should be 2
            assert_eq!(seq, seq_after_first.next());
        }
    }

    #[tokio::test]
    async fn rotation_on_size_limit() {
        let cfg = WalWriterConfig {
            sync_mode: SyncMode::OnCommit,
            max_file_size: 100, // Very small to trigger rotation
        };
        let (writer, dir) = temp_writer(cfg).await;

        // Append records until rotation
        let rec = WalRecord::Set {
            txn_id: TransactionId::from(1),
            name: global!("TEST"),
            key: key!["abc"],
            value: "value".into(),
        };

        // Each record is ~50+ bytes, so 2-3 should trigger rotation
        writer.append(&rec).await.expect("append 1");
        writer.append(&rec).await.expect("append 2");
        writer.append(&rec).await.expect("append 3");
        writer.sync().await.expect("sync");

        // Check that archive file was created
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains('-'))
            .collect();

        assert!(!entries.is_empty(), "Expected archived WAL file");
    }

    #[tokio::test]
    async fn explicit_rotate() {
        let (writer, dir) = temp_writer(WalWriterConfig::default()).await;

        let seq = writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append");
        writer.rotate().await.expect("rotate");

        // Check archive exists
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains('-'))
            .collect();

        assert_eq!(entries.len(), 1);

        // Next append should continue from seq + 1
        let next = writer
            .append(&WalRecord::TxnCommit {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append");
        assert_eq!(next, seq.next());
    }

    #[tokio::test]
    async fn all_record_types() {
        let (writer, _dir) = temp_writer(WalWriterConfig::default()).await;

        let recs = [
            WalRecord::TxnBegin {
                txn_id: TransactionId::from(1),
            },
            WalRecord::Set {
                txn_id: TransactionId::from(1),
                name: global!("X"),
                key: key![1],
                value: 42i64.into(),
            },
            WalRecord::Kill {
                txn_id: TransactionId::from(1),
                name: global!("X"),
                key: key![2],
            },
            WalRecord::TxnCommit {
                txn_id: TransactionId::from(1),
            },
            WalRecord::Checkpoint {
                seq: WalSequence::from(100),
            },
        ];

        let seqs: Vec<WalSequence> = futures::future::try_join_all(
            recs.iter().map(|rec| writer.append(rec)),
        )
        .await
        .expect("all appends succeed");

        seqs.iter()
            .enumerate()
            .for_each(|(i, seq)| assert_eq!(*seq, WalSequence::from(i as u64)));

        writer.sync().await.expect("sync");
    }

    #[tokio::test]
    async fn concurrent_appends() {
        use std::sync::Arc;

        let (writer, _dir) = temp_writer(WalWriterConfig::default()).await;
        let writer = Arc::new(writer);

        let handles: Vec<_> = (0..10)
            .map(|i| {
                let w = Arc::clone(&writer);
                tokio::spawn(async move {
                    let rec = WalRecord::TxnBegin {
                        txn_id: TransactionId::from(i),
                    };
                    w.append(&rec).await.expect("append")
                })
            })
            .collect();

        let seqs: Vec<WalSequence> = futures::future::join_all(handles)
            .await
            .into_iter()
            .map(|r| r.expect("join"))
            .collect();

        // All seqs should be unique and in range [0, 10)
        let mut sorted = seqs.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 10);
        assert_eq!(*sorted.first().unwrap(), WalSequence::ZERO);
        assert_eq!(*sorted.last().unwrap(), WalSequence::from(9));
    }

    #[tokio::test]
    async fn concurrent_syncs_batch() {
        use std::sync::Arc;

        let (writer, _dir) = temp_writer(WalWriterConfig::default()).await;
        let writer = Arc::new(writer);

        // Append some records first
        (0..5).for_each(|_| {});
        futures::future::try_join_all((0..5).map(|i| {
            let w = Arc::clone(&writer);
            async move {
                w.append(&WalRecord::TxnBegin {
                    txn_id: TransactionId::from(i),
                })
                .await
            }
        }))
        .await
        .expect("appends");

        // Now spawn many concurrent syncs - they should all complete
        let handles: Vec<_> = (0..20)
            .map(|_| {
                let w = Arc::clone(&writer);
                tokio::spawn(async move { w.sync().await })
            })
            .collect();

        let results: Vec<Result<()>> = futures::future::join_all(handles)
            .await
            .into_iter()
            .map(|r| r.expect("join"))
            .collect();

        // All syncs should succeed
        assert!(results.iter().all(|r| r.is_ok()));
    }

    #[tokio::test]
    async fn checkpoint_writes_record_and_rotates() {
        let (writer, dir) = temp_writer(WalWriterConfig::default()).await;

        // Write some records
        writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append"); // seq 0
        writer
            .append(&WalRecord::TxnCommit {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append"); // seq 1

        // Checkpoint at seq 1 (covering the commit)
        let cp_seq = writer
            .checkpoint(WalSequence::from(1))
            .await
            .expect("checkpoint");
        assert_eq!(cp_seq, WalSequence::from(2)); // Checkpoint record is seq 2

        // Verify rotation happened (archived file should exist)
        let archives: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains('-'))
            .collect();
        assert_eq!(archives.len(), 1);
    }

    #[tokio::test]
    async fn checkpoint_deletes_old_archives() {
        let (writer, dir) = temp_writer(WalWriterConfig::default()).await;

        // Create first batch of records and rotate
        writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append"); // seq 0
        writer
            .append(&WalRecord::TxnCommit {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append"); // seq 1
        writer.rotate().await.expect("rotate");
        // Archive 1: seqs 0-1

        // Create second batch and rotate
        writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(2),
            })
            .await
            .expect("append"); // seq 2
        writer
            .append(&WalRecord::TxnCommit {
                txn_id: TransactionId::from(2),
            })
            .await
            .expect("append"); // seq 3
        writer.rotate().await.expect("rotate");
        // Archive 2: seqs 2-3

        // Create third batch
        writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(3),
            })
            .await
            .expect("append"); // seq 4
        writer
            .append(&WalRecord::TxnCommit {
                txn_id: TransactionId::from(3),
            })
            .await
            .expect("append"); // seq 5

        // Should have 2 archives before checkpoint
        let archives_before: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains('-'))
            .collect();
        assert_eq!(archives_before.len(), 2);

        // Checkpoint at seq 3 (should delete first archive with seqs 0-1)
        writer
            .checkpoint(WalSequence::from(3))
            .await
            .expect("checkpoint");

        // Now: archive with seqs 0-1 should be deleted
        //      archive with seqs 2-3 should be deleted (last_seq 3 <= 3)
        //      archive with checkpoint record should exist
        let archives_after: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains('-'))
            .collect();
        // Only the newly rotated archive (from checkpoint) should remain
        assert_eq!(archives_after.len(), 1);

        // Verify the remaining archive contains the checkpoint
        let remaining = archives_after.first().unwrap();
        let name = remaining.file_name().to_string_lossy().to_string();
        // The checkpoint record is at seq 6, so archive should end there
        assert!(
            name.contains("-0000000000000006"),
            "Expected archive to end at seq 6, got: {name}"
        );
    }

    #[tokio::test]
    async fn checkpoint_keeps_newer_archives() {
        let (writer, dir) = temp_writer(WalWriterConfig::default()).await;

        // Create records and rotate multiple times
        writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(1),
            })
            .await
            .expect("append"); // seq 0
        writer.rotate().await.expect("rotate");
        // Archive 1: seq 0

        writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(2),
            })
            .await
            .expect("append"); // seq 1
        writer.rotate().await.expect("rotate");
        // Archive 2: seq 1

        writer
            .append(&WalRecord::TxnBegin {
                txn_id: TransactionId::from(3),
            })
            .await
            .expect("append"); // seq 2

        // Checkpoint at seq 0 (only delete first archive)
        writer
            .checkpoint(WalSequence::ZERO)
            .await
            .expect("checkpoint");

        // Count archives (should be 2: seq 1 archive + checkpoint archive)
        let archives: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains('-'))
            .collect();
        assert_eq!(archives.len(), 2);
    }

    #[tokio::test]
    async fn checkpoint_recovery_integration() {
        use crate::wal::{WalOp, recover_from_dir};

        let dir = TempDir::new().expect("temp dir");

        // First session: write and checkpoint
        {
            let writer =
                open_writer(dir.path(), WalWriterConfig::default()).await;

            // Transaction 1
            writer
                .append(&WalRecord::TxnBegin {
                    txn_id: TransactionId::from(1),
                })
                .await
                .expect("append"); // seq 0
            writer
                .append(&WalRecord::Set {
                    txn_id: TransactionId::from(1),
                    name: global!("OLD"),
                    key: key![1],
                    value: 1i64.into(),
                })
                .await
                .expect("append"); // seq 1
            writer
                .append(&WalRecord::TxnCommit {
                    txn_id: TransactionId::from(1),
                })
                .await
                .expect("append"); // seq 2

            // Checkpoint at seq 2
            writer
                .checkpoint(WalSequence::from(2))
                .await
                .expect("checkpoint"); // seq 3

            // Transaction 2 (after checkpoint)
            writer
                .append(&WalRecord::TxnBegin {
                    txn_id: TransactionId::from(2),
                })
                .await
                .expect("append"); // seq 4
            writer
                .append(&WalRecord::Set {
                    txn_id: TransactionId::from(2),
                    name: global!("NEW"),
                    key: key![2],
                    value: 2i64.into(),
                })
                .await
                .expect("append"); // seq 5
            writer
                .append(&WalRecord::TxnCommit {
                    txn_id: TransactionId::from(2),
                })
                .await
                .expect("append"); // seq 6

            writer.sync().await.expect("sync");
        }

        // Multi-file recovery reads both the archived file (containing the
        // checkpoint and txn1) and the active wal.log (containing txn2).
        let (result, _) = recover_from_dir(dir.path()).await.expect("recover");

        // Should see txn2's operation (txn1 is filtered by the checkpoint)
        assert_eq!(result.committed_ops.len(), 1);

        let op = result.committed_ops.first().unwrap();
        assert_eq!(op.txn_id, TransactionId::from(2));
        assert!(
            matches!(op.op, WalOp::Set { ref name, .. } if name == &global!("NEW"))
        );

        // Checkpoint is found in the archived file
        assert_eq!(result.last_checkpoint_seq, Some(WalSequence::from(2)));
    }

    #[tokio::test]
    async fn checkpoint_in_same_file() {
        // Test checkpoint record visible when not followed by rotation
        use crate::wal::recover_from_dir;

        let dir = TempDir::new().expect("temp dir");

        {
            let writer =
                open_writer(dir.path(), WalWriterConfig::default()).await;

            // Transaction 1 (before checkpoint seq)
            writer
                .append(&WalRecord::TxnBegin {
                    txn_id: TransactionId::from(1),
                })
                .await
                .expect("append"); // seq 0
            writer
                .append(&WalRecord::TxnCommit {
                    txn_id: TransactionId::from(1),
                })
                .await
                .expect("append"); // seq 1

            // Manually write checkpoint without using the checkpoint() method
            // (which rotates). This tests the recovery checkpoint filtering.
            writer
                .append(&WalRecord::Checkpoint {
                    seq: WalSequence::from(1),
                })
                .await
                .expect("append"); // seq 2

            // Transaction 2 (after checkpoint seq)
            writer
                .append(&WalRecord::TxnBegin {
                    txn_id: TransactionId::from(2),
                })
                .await
                .expect("append"); // seq 3
            writer
                .append(&WalRecord::TxnCommit {
                    txn_id: TransactionId::from(2),
                })
                .await
                .expect("append"); // seq 4

            writer.sync().await.expect("sync");
        }

        let (result, _) = recover_from_dir(dir.path()).await.expect("recover");

        // Checkpoint seq=1 filters out txn1's ops (but txn1 had no Set ops)
        // Both txns have no Set ops, so committed_ops should be empty
        assert!(result.committed_ops.is_empty());
        assert_eq!(result.last_checkpoint_seq, Some(WalSequence::from(1)));
    }
}
