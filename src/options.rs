//! Database configuration.

use crate::compaction::CompactionOptions;
use crate::error::{Error, Result};
use crate::sstable::TableOptions;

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
    /// Target false-positive probability of the Bloom filter written into new
    /// SSTables; `None` writes no filter. Default: `Some(0.01)`. Must lie in
    /// `1e-9..=0.5`. Tables already on disk keep whatever they were built with.
    pub bloom_false_positive_rate: Option<f64>,
    /// Target data block size of new SSTables, which sets how sparse their index
    /// is. Default: 4096. Must lie in `64..=64 MiB`.
    pub table_block_bytes: usize,
    /// Flush and compact on two background threads instead of on the calling
    /// thread. Failures are then reported by
    /// [`StrataKV::background_error`](crate::StrataKV::background_error) rather
    /// than by the write that triggered the work. Default: `false`.
    pub background_work: bool,
    /// Most immutable MemTables that may wait to be flushed. A writer that finds
    /// this many flushes one itself first. Memory use is up to about this plus
    /// two times `memtable_flush_bytes`. Default: 2. At least 1.
    pub max_immutable_memtables: usize,
    /// Compact automatically after each flush, until the
    /// selection policy finds nothing more to do. Default: `false`; call
    /// [`StrataKV::compact`](crate::StrataKV::compact) to compact explicitly.
    pub auto_compaction: bool,
    /// Table selection policy used by automatic and explicit compaction.
    pub compaction: CompactionOptions,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            sync_policy: SyncPolicy::Always,
            create_if_missing: true,
            memtable_flush_bytes: 4 * 1024 * 1024,
            bloom_false_positive_rate: TableOptions::default().bloom_false_positive_rate,
            table_block_bytes: TableOptions::default().block_bytes,
            background_work: false,
            max_immutable_memtables: 2,
            auto_compaction: false,
            compaction: CompactionOptions::default(),
        }
    }
}

impl Options {
    pub(crate) fn table_options(&self) -> TableOptions {
        TableOptions {
            block_bytes: self.table_block_bytes,
            bloom_false_positive_rate: self.bloom_false_positive_rate,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.compaction.validate().map_err(Error::InvalidConfig)?;
        if self.max_immutable_memtables == 0 {
            return Err(Error::InvalidConfig(
                "max_immutable_memtables must be at least 1".into(),
            ));
        }
        self.table_options()
            .validate()
            .map_err(Error::InvalidConfig)?;
        if self.memtable_flush_bytes == 0 {
            return Err(Error::InvalidConfig(
                "memtable_flush_bytes must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}
