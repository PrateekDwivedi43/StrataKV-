//! Immutable Sorted String Tables.
//!
//! # File format, version 2
//!
//! Version 2 adds an optional Bloom filter block and widens the footer. The
//! writer always produces version 2; the reader also accepts version 1, which is
//! identical except that it has no filter block and a 36-byte footer.
//!
//! All integers are little-endian and written field by field; no in-memory
//! layout is ever persisted. Every region ends in, or is covered by, a CRC32C, so
//! flipping any single byte of a table is detected.
//!
//! ```text
//! +--------+-------------+--------------+------------+-------------+--------+
//! | Header | Data blocks | Filter block | Meta block | Index block | Footer |
//! | 12 B   | 1 or more   | optional     |            |             | 48 B   |
//! +--------+-------------+--------------+------------+-------------+--------+
//! ```
//!
//! **Header (12 bytes)**
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | magic | 4 | `STKT` |
//! | version | 2 | `2` (or `1`) |
//! | reserved | 2 | `0` |
//! | crc32c | 4 | CRC32C of the 8 bytes above |
//!
//! **Data block** (closed at the first key boundary at or after the target size,
//! 4 KiB by default; see [`TableOptions::block_bytes`])
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | entry_count | 4 | number of entries, at least 1 |
//! | entries | var | `entry_count` entries, see below |
//! | crc32c | 4 | CRC32C of `entry_count` and `entries` |
//!
//! **Entry**
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | key_len | 4 | user key length |
//! | sequence | 8 | sequence number of this version |
//! | kind | 1 | `1` = Put, `2` = Delete (tombstone) |
//! | value_len | 4 | value length; `0` for Delete |
//! | key | key_len | user key bytes |
//! | value | value_len | value bytes |
//!
//! Entries are sorted by user key ascending (bytewise), then sequence
//! **descending**, with no two entries sharing `(key, sequence)`. All versions of
//! one user key live in the same block, so a point lookup reads exactly one block.
//!
//! **Filter block** (version 2, optional): one serialized [`BloomFilter`] holding
//! every distinct user key in the table, **including keys whose versions are
//! tombstones**, since a tombstone must be found in order to hide older tables.
//! Its layout is documented in `bloom.rs`.
//!
//! **Meta block**
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | entry_count | 8 | total entries (versions) in the table |
//! | min_sequence | 8 | smallest sequence in the table |
//! | max_sequence | 8 | largest sequence in the table |
//! | min_key_len, min_key | 4 + var | smallest user key |
//! | max_key_len, max_key | 4 + var | largest user key |
//! | crc32c | 4 | CRC32C of all preceding meta bytes |
//!
//! **Index block** (one entry per data block, in file order)
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | block_count | 4 | number of data blocks |
//! | per block: key_len, first_key | 4 + var | first user key in the block |
//! | per block: offset | 8 | file offset of the block |
//! | per block: length | 4 | block length in bytes, including its CRC |
//! | crc32c | 4 | CRC32C of all preceding index bytes |
//!
//! # Sparse index
//!
//! The index holds one entry per data block, not per key: the block's first key
//! and its position. It is loaded when the table is opened and searched by binary
//! search to select the single block that can hold a key. Larger blocks mean a
//! smaller index and more bytes read and decoded per lookup. The memory it and the
//! filter occupy is reported by [`SsTable::memory`].
//!
//! **Footer, version 2 (48 bytes)**
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | filter_offset | 8 | offset of the filter block (equals meta_offset if none) |
//! | filter_len | 4 | length of the filter block; `0` if none |
//! | meta_offset | 8 | offset of the meta block |
//! | meta_len | 4 | length of the meta block |
//! | index_offset | 8 | offset of the index block |
//! | index_len | 4 | length of the index block |
//! | version | 2 | `2` |
//! | reserved | 2 | `0` |
//! | magic | 4 | `STKF` |
//! | crc32c | 4 | CRC32C of the 44 bytes above |
//!
//! The version 1 footer (36 bytes) omits the two filter fields. In both versions
//! the last 12 bytes are version, reserved, magic and checksum.
//!
//! The regions are contiguous: header, data blocks, filter, meta, index, footer. The
//! reader checks that the offsets and lengths account for every byte of the file.
//!
//! # Immutability and publication
//!
//! A table is built in `NNNNNN.sst.tmp`, fsynced, then renamed to `NNNNNN.sst`
//! and the directory is fsynced. A `.tmp` file is never read as a table, and a
//! completed `.sst` is never modified. The database additionally refuses to use
//! any `.sst` that the manifest does not list.

mod bloom;
mod builder;
mod reader;

use std::path::{Path, PathBuf};

pub(crate) use bloom::hash_key;
pub use bloom::{BloomFilter, FilterDecodeError, MAX_FALSE_POSITIVE_RATE, MIN_FALSE_POSITIVE_RATE};
pub use builder::SsTableBuilder;
pub use reader::{SsTable, SsTableIter};

pub(crate) const HEADER_MAGIC: &[u8; 4] = b"STKT";
pub(crate) const FOOTER_MAGIC: &[u8; 4] = b"STKF";
/// Version without a filter block; still readable.
pub(crate) const FORMAT_V1: u16 = 1;
/// Version written by this build.
pub(crate) const FORMAT_V2: u16 = 2;
pub(crate) const HEADER_LEN: usize = 12;
pub(crate) const FOOTER_V1_LEN: usize = 36;
pub(crate) const FOOTER_V2_LEN: usize = 48;

/// Default target size of a data block.
pub const DEFAULT_BLOCK_BYTES: usize = 4096;
/// Smallest configurable target block size.
pub const MIN_BLOCK_BYTES: usize = 64;
/// Largest configurable target block size.
pub const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
/// Default false-positive probability of a table's Bloom filter.
pub const DEFAULT_FALSE_POSITIVE_RATE: f64 = 0.01;
/// Bytes of fixed fields in one encoded entry.
pub(crate) const ENTRY_FIXED_LEN: usize = 4 + 8 + 1 + 4;

pub(crate) const KIND_PUT: u8 = 1;
pub(crate) const KIND_DELETE: u8 = 2;

/// File name of table `number`: `000007.sst`.
pub fn sst_file_name(number: u64) -> String {
    format!("{number:06}.sst")
}

/// Path of table `number` inside `dir`.
pub fn sst_path(dir: &Path, number: u64) -> PathBuf {
    dir.join(sst_file_name(number))
}

/// How new tables are built. Does not affect tables already on disk.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableOptions {
    /// A data block is closed at the next key boundary once it reaches this
    /// many bytes. This sets the granularity of the sparse index.
    pub block_bytes: usize,
    /// Target false-positive probability of the Bloom filter; `None` writes no
    /// filter.
    pub bloom_false_positive_rate: Option<f64>,
}

impl Default for TableOptions {
    fn default() -> Self {
        Self {
            block_bytes: DEFAULT_BLOCK_BYTES,
            bloom_false_positive_rate: Some(DEFAULT_FALSE_POSITIVE_RATE),
        }
    }
}

impl TableOptions {
    pub(crate) fn validate(&self) -> std::result::Result<(), String> {
        if !(MIN_BLOCK_BYTES..=MAX_BLOCK_BYTES).contains(&self.block_bytes) {
            return Err(format!(
                "table block size {} is outside {MIN_BLOCK_BYTES}..={MAX_BLOCK_BYTES}",
                self.block_bytes
            ));
        }
        if let Some(rate) = self.bloom_false_positive_rate {
            if !(MIN_FALSE_POSITIVE_RATE..=MAX_FALSE_POSITIVE_RATE).contains(&rate) {
                return Err(format!(
                    "false positive rate {rate} is outside \
                     {MIN_FALSE_POSITIVE_RATE}..={MAX_FALSE_POSITIVE_RATE}"
                ));
            }
        }
        Ok(())
    }
}

/// Heap memory an open table keeps for locating keys.
///
/// Excluded, as they do not grow with the number of blocks or keys: the table
/// struct itself, its path, the smallest and largest key, and the file handle.
/// Allocator overhead is not counted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TableMemory {
    /// One fixed-size entry plus the first key's bytes, for every data block.
    pub index_bytes: usize,
    /// The Bloom filter's bit array; `0` without a filter.
    pub filter_bytes: usize,
}

impl TableMemory {
    pub fn total(&self) -> usize {
        self.index_bytes + self.filter_bytes
    }
}

/// Summary of a finished table, read from its meta block and footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableProperties {
    pub file_size: u64,
    pub entry_count: u64,
    pub min_sequence: u64,
    pub max_sequence: u64,
    pub min_key: Vec<u8>,
    pub max_key: Vec<u8>,
}

pub(crate) fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}
