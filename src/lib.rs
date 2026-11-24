//! Strata KV: an educational persistent key-value storage engine.
//!
//! Phase 1 provides a write-ahead log, a BTreeMap MemTable, and the
//! [`StrataKV`] database that ties them together with crash recovery. SSTables,
//! compaction and background work come in later phases.

pub mod db;
pub mod error;
pub mod memtable;
pub mod options;
pub mod record;
pub mod wal;

mod fsutil;

pub use db::{RecoveryInfo, StrataKV};
pub use error::{Error, Result};
pub use options::{Options, SyncPolicy};
