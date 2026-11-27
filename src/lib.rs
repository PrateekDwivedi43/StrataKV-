//! Strata KV: an educational persistent key-value storage engine.
//!
//! Writes go to a write-ahead log and a BTreeMap MemTable; a full MemTable is
//! flushed to an immutable, checksummed SSTable published through an atomically
//! replaced manifest. [`StrataKV`] ties these together with crash recovery.
//! Compaction and background work come in later phases.

pub mod db;
pub mod error;
pub mod manifest;
pub mod memtable;
pub mod options;
pub mod record;
pub mod sstable;
pub mod wal;

mod fault;
mod fsutil;

#[cfg(all(test, unix))]
mod recovery_tests;

pub use db::{RecoveryInfo, StrataKV};
pub use error::{Error, Result};
pub use options::{Options, SyncPolicy};
