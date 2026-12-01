//! Read-path counters and write-side byte accounting.
//!
//! Every value counts something the engine itself did; nothing is estimated. In
//! particular [`ReadMetrics::block_reads`] counts read **requests the engine made
//! to the operating system** for data blocks. The OS page cache may satisfy any
//! of them without touching a disk, so it is not a count of physical I/O, which
//! the engine cannot observe.

use std::sync::atomic::{AtomicU64, Ordering};

/// A point-in-time copy of the counters.
///
/// Counters only increase. Use [`since`](Self::since) to measure an interval.
/// Under concurrent reads the fields are sampled one by one, so a snapshot taken
/// mid-operation may be slightly inconsistent between fields.
///
/// When no operation failed or is in flight:
/// `filter_checks == filter_positives + filter_negatives`, and
/// `table_lookups == range_rejections + filter_negatives + index_lookups`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReadMetrics {
    /// Calls to `StrataKV::get`.
    pub gets: u64,
    /// Times a point lookup consulted an SSTable.
    pub table_lookups: u64,
    /// Lookups ended because the key was outside the table's key range.
    pub range_rejections: u64,
    /// Bloom filter queries.
    pub filter_checks: u64,
    /// Queries answered "possibly present".
    pub filter_positives: u64,
    /// Queries answered "definitely absent": the table was skipped.
    pub filter_negatives: u64,
    /// Positives after which the table turned out not to hold the key.
    pub filter_false_positives: u64,
    /// Binary searches of a table's block index.
    pub index_lookups: u64,
    /// Data block read requests issued for point lookups.
    pub block_reads: u64,
    /// Bytes requested by those reads.
    pub block_bytes_read: u64,
}

impl ReadMetrics {
    /// Table lookups that finished without searching the index or reading a block.
    pub fn lookups_avoided(&self) -> u64 {
        self.range_rejections + self.filter_negatives
    }

    /// Fraction of filter queries for absent keys that answered "possibly
    /// present": `false_positives / (false_positives + negatives)`. `None` if no
    /// absent key has been checked.
    pub fn observed_false_positive_rate(&self) -> Option<f64> {
        let absent = self.filter_false_positives + self.filter_negatives;
        (absent > 0).then(|| self.filter_false_positives as f64 / absent as f64)
    }

    /// The activity between `earlier` and `self`.
    pub fn since(&self, earlier: &Self) -> Self {
        let sub = u64::saturating_sub;
        Self {
            gets: sub(self.gets, earlier.gets),
            table_lookups: sub(self.table_lookups, earlier.table_lookups),
            range_rejections: sub(self.range_rejections, earlier.range_rejections),
            filter_checks: sub(self.filter_checks, earlier.filter_checks),
            filter_positives: sub(self.filter_positives, earlier.filter_positives),
            filter_negatives: sub(self.filter_negatives, earlier.filter_negatives),
            filter_false_positives: sub(
                self.filter_false_positives,
                earlier.filter_false_positives,
            ),
            index_lookups: sub(self.index_lookups, earlier.index_lookups),
            block_reads: sub(self.block_reads, earlier.block_reads),
            block_bytes_read: sub(self.block_bytes_read, earlier.block_bytes_read),
        }
    }
}

/// Bytes the engine handed to the operating system for storage since the handle
/// was opened. Counted by the engine, not measured at the device: filesystem
/// journaling and device-level amplification are not included.
///
/// Not included either: the rewrite of the WAL and manifest during `open`, and
/// data written by operations that failed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StorageMetrics {
    /// Key and value bytes of accepted writes.
    pub user_bytes: u64,
    /// WAL record bytes appended.
    pub wal_bytes: u64,
    /// Memtable flushes completed.
    pub flushes: u64,
    /// Bytes of SSTables written by flushes.
    pub flush_bytes: u64,
    /// Compactions completed.
    pub compactions: u64,
    /// Bytes of the tables consumed by compactions.
    pub compaction_input_bytes: u64,
    /// Bytes of SSTables written by compactions.
    pub compaction_output_bytes: u64,
    /// Total wall-clock time of completed compactions, in microseconds.
    pub compaction_micros: u64,
    /// Longest single compaction, in microseconds. Writers wait that long.
    pub longest_compaction_micros: u64,
    /// Largest output of a single compaction: the most additional table space
    /// any of them needed while its inputs still existed.
    pub largest_compaction_output_bytes: u64,
    /// Manifest bytes written by flushes and compactions.
    pub manifest_bytes: u64,
}

impl StorageMetrics {
    /// Everything written: WAL, flushes, compactions and manifests.
    pub fn bytes_written(&self) -> u64 {
        self.wal_bytes + self.flush_bytes + self.compaction_output_bytes + self.manifest_bytes
    }

    /// `bytes_written / user_bytes`; `None` before any user data.
    pub fn write_amplification(&self) -> Option<f64> {
        (self.user_bytes > 0).then(|| self.bytes_written() as f64 / self.user_bytes as f64)
    }
}

/// Live counters, shared by a database and its tables.
#[derive(Debug, Default)]
pub(crate) struct ReadCounters {
    pub(crate) gets: Counter,
    pub(crate) table_lookups: Counter,
    pub(crate) range_rejections: Counter,
    pub(crate) filter_checks: Counter,
    pub(crate) filter_positives: Counter,
    pub(crate) filter_negatives: Counter,
    pub(crate) filter_false_positives: Counter,
    pub(crate) index_lookups: Counter,
    pub(crate) block_reads: Counter,
    pub(crate) block_bytes_read: Counter,
}

/// A statistics counter. Relaxed ordering: it publishes no other data.
#[derive(Debug, Default)]
pub(crate) struct Counter(AtomicU64);

impl Counter {
    pub(crate) fn increment(&self) {
        self.add(1);
    }

    pub(crate) fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

impl ReadCounters {
    pub(crate) fn snapshot(&self) -> ReadMetrics {
        ReadMetrics {
            gets: self.gets.get(),
            table_lookups: self.table_lookups.get(),
            range_rejections: self.range_rejections.get(),
            filter_checks: self.filter_checks.get(),
            filter_positives: self.filter_positives.get(),
            filter_negatives: self.filter_negatives.get(),
            filter_false_positives: self.filter_false_positives.get(),
            index_lookups: self.index_lookups.get(),
            block_reads: self.block_reads.get(),
            block_bytes_read: self.block_bytes_read.get(),
        }
    }
}
