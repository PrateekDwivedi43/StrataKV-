//! Database configuration.

use crate::error::{Error, Result};

/// When a write is forced to stable storage.
///
/// A write is *acknowledged* (the call returns `Ok`) according to this policy.
/// Neither policy buffers in user space: every record is handed to the operating
/// system with a single `write` before the call returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncPolicy {
    /// `put`/`delete` return `Ok` only after the record was written **and**
    /// `fdatasync` succeeded. An acknowledged write survives process crashes,
    /// operating-system crashes and power loss (assuming honest hardware).
    #[default]
    Always,
    /// `put`/`delete` return `Ok` once the OS accepted the write. An acknowledged
    /// write survives a crash of the process but **not** necessarily an OS crash or
    /// power loss; recent writes may vanish, and WAL replay stops at a clean
    /// record boundary. Call [`StrataKV::flush`](crate::StrataKV::flush) or
    /// [`StrataKV::close`](crate::StrataKV::close) to force a sync.
    Never,
}

/// Options for [`StrataKV::open`](crate::StrataKV::open).
#[derive(Debug, Clone)]
pub struct Options {
    /// Durability policy for acknowledged writes. Default: [`SyncPolicy::Always`].
    pub sync_policy: SyncPolicy,
    /// Create the database directory if it does not exist. Default: `true`.
    pub create_if_missing: bool,
    /// When the active MemTable's approximate memory use reaches this many bytes
    /// after a write, it is flushed to a new SSTable. Default: 4 MiB. Must be
    /// non-zero. A single entry larger than the threshold is still accepted; it is
    /// simply flushed right after it is written.
    pub memtable_flush_bytes: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            sync_policy: SyncPolicy::Always,
            create_if_missing: true,
            memtable_flush_bytes: 4 * 1024 * 1024,
        }
    }
}

impl Options {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.memtable_flush_bytes == 0 {
            return Err(Error::InvalidConfig(
                "memtable_flush_bytes must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}
