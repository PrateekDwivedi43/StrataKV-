//! Strata KV: an educational persistent key-value storage engine.
//!
//! Writes go to a write-ahead log and a BTreeMap MemTable; a full MemTable is
//! flushed to an immutable, checksummed SSTable published through an atomically
//! replaced manifest. Compaction merges tables to discard superseded data.
//! [`StrataKV`] ties these together with crash recovery, and may be shared by
//! many threads, optionally flushing and compacting in the background.

#![forbid(unsafe_code)]

pub mod compaction;
pub mod db;
pub mod error;
pub mod manifest;
pub mod memtable;
pub mod metrics;
pub mod options;
pub mod record;
pub mod sstable;
pub mod wal;

mod fault;
mod fsutil;

#[cfg(all(test, unix))]
mod recovery_tests;

pub use compaction::{CompactionOptions, CompactionReport};
pub use db::{RecoveryInfo, StrataKV};
pub use error::{Error, Result};
pub use metrics::{ReadMetrics, StorageMetrics};
pub use options::{Options, SyncPolicy};
