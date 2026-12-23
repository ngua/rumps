//! Persistent storage for B-tree nodes.
//!
//! [`Disk`] owns everything a disk-backed database keeps on disk: the data
//! file of fixed-size pages, the page allocator and its bitmap pages, the
//! superblock, the metadata page, the global registry chain and the
//! write-ahead log. An in-memory database has no `Disk`; `BTree` and
//! `Database` hold an `Option<Arc<Disk>>` that is `None` for it.
//!
//! The other types here are the on-disk page formats `Disk` reads and
//! writes (`Superblock`, `IndirectPage`, `MetadataPage`, `GlobalRegistry`)
//! and the configuration it is created with (`StorageConfig`).

mod config;
mod disk;
mod indirect;
mod metadata;
mod registry;
mod superblock;

pub(crate) use config::SafeReconfiguration;
pub use config::{StorageConfig, StorageMetadata};
pub(crate) use disk::{Disk, Opened};
pub(crate) use indirect::IndirectPage;
pub(crate) use metadata::MetadataPage;
pub(crate) use registry::GlobalRegistry;
pub(crate) use superblock::Superblock;
