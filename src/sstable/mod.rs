//! Immutable Sorted String Tables.
//!
//! # File format, version 1
//!
//! All integers are little-endian and written field by field; no in-memory
//! layout is ever persisted. Every region ends in, or is covered by, a CRC32C, so
//! flipping any single byte of a table is detected.
//!
//! ```text
//! +--------+--------------+-----------+-------+--------+--------+
//! | Header | Data block 0 |    ...    | Data  |  Meta  | Index  | Footer
//! | 12 B   |              |           | block |  block | block  | 36 B
//! +--------+--------------+-----------+-------+--------+--------+
//! ```
//!
//! **Header (12 bytes)**
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | magic | 4 | `STKT` |
//! | version | 2 | `1` |
//! | reserved | 2 | `0` |
//! | crc32c | 4 | CRC32C of the 8 bytes above |
//!
//! **Data block** (target size 4 KiB; larger only if a single key's versions
//! need more)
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
//! The whole index is kept in memory when a table is opened; it is the sparse
//! index (one key per block) used to find the block for a lookup by binary search.
//!
//! **Footer (36 bytes)**
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | meta_offset | 8 | offset of the meta block |
//! | meta_len | 4 | length of the meta block |
//! | index_offset | 8 | offset of the index block |
//! | index_len | 4 | length of the index block |
//! | version | 2 | `1` |
//! | reserved | 2 | `0` |
//! | magic | 4 | `STKF` |
//! | crc32c | 4 | CRC32C of the 32 bytes above |
//!
//! The regions are contiguous: header, data blocks, meta, index, footer. The
//! reader checks that the offsets and lengths account for every byte of the file.
//!
//! # Immutability and publication
//!
//! A table is built in `NNNNNN.sst.tmp`, fsynced, then renamed to `NNNNNN.sst`
//! and the directory is fsynced. A `.tmp` file is never read as a table, and a
//! completed `.sst` is never modified. The database additionally refuses to use
//! any `.sst` that the manifest does not list.

mod builder;
mod reader;

use std::path::{Path, PathBuf};

pub use builder::SsTableBuilder;
pub use reader::{SsTable, SsTableIter};

pub(crate) const HEADER_MAGIC: &[u8; 4] = b"STKT";
pub(crate) const FOOTER_MAGIC: &[u8; 4] = b"STKF";
pub(crate) const FORMAT_VERSION: u16 = 1;
pub(crate) const HEADER_LEN: usize = 12;
pub(crate) const FOOTER_LEN: usize = 36;
/// A data block is closed at the next key boundary once it reaches this size.
pub(crate) const TARGET_BLOCK_SIZE: usize = 4096;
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
