//! The manifest: which files make up the database right now.
//!
//! One small file, `MANIFEST`, is the only authority on which tables are live and
//! which WAL segments recovery must replay. A file on disk that it does not name
//! is not part of the database.
//!
//! # Update protocol
//!
//! Every change writes a complete new manifest to `MANIFEST.tmp`, fsyncs it,
//! renames it over `MANIFEST`, and fsyncs the directory. Files a manifest names
//! are made durable **before** it is published, and files it no longer names are
//! deleted **after**. A crash therefore leaves either the old or the new view,
//! each complete.
//!
//! This relies on: `rename` atomically replacing a file within one directory;
//! `fsync` on a file persisting its data and length; `fsync` on a directory
//! persisting its entries; and the storage hardware honoring flushes. These hold
//! for local Linux filesystems such as ext4 and XFS. They are **not** verified
//! for network or 9p filesystems (including `/mnt/*` under WSL), and on
//! non-Unix platforms the directory fsync is not performed.
//!
//! If publishing fails, which version is on disk is unknown; the database stops
//! accepting writes until it is reopened.
//!
//! # Format, version 2 (little-endian)
//!
//! This version number is the **database format version**. Version 2 implies WAL
//! record format 2 and SSTable format 1 or 2.
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | magic | 4 | `STKM` |
//! | format_version | 4 | `2` |
//! | next_file_number | 8 | next unused number for `.wal` / `.sst` files |
//! | last_sequence | 8 | highest sequence number contained in the listed tables |
//! | wal_count | 4 | number of active WAL segments |
//! | per segment: number | 8 | `NNNNNN.wal`, ascending = replay order |
//! | table_count | 4 | number of tables |
//! | per table: id | 8 | table number, unique; tables are listed oldest data first |
//! | per table: level | 4 | always `0` (no compaction yet) |
//! | per table: name_len, name | 2 + var | file name; must be `NNNNNN.sst` for the id |
//! | per table: file_size | 8 | checked against the file on open |
//! | per table: entry_count | 8 | versions stored |
//! | per table: min_sequence, max_sequence | 8 + 8 | sequence range |
//! | per table: min_key_len, min_key | 4 + var | smallest user key |
//! | per table: max_key_len, max_key | 4 + var | largest user key |
//! | crc32c | 4 | CRC32C of everything before it |
//!
//! Version 1 (an unreleased development format) is rejected.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::fsutil::atomic_write;
use crate::record::MAX_KEY_LEN;
use crate::sstable::sst_file_name;

const MAGIC: &[u8; 4] = b"STKM";
/// Database format version written by this build.
pub const FORMAT_VERSION: u32 = 2;
const FILE_NAME: &str = "MANIFEST";
/// Largest acceptable file number. Real databases stay far below it; the margin
/// guarantees that allocating further numbers cannot overflow.
pub(crate) const MAX_FILE_NUMBER: u64 = u64::MAX / 2;

/// A table listed in the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRecord {
    pub number: u64,
    pub level: u32,
    pub file_size: u64,
    pub entry_count: u64,
    pub min_sequence: u64,
    pub max_sequence: u64,
    pub min_key: Vec<u8>,
    pub max_key: Vec<u8>,
}

impl TableRecord {
    /// File name of the table, derived from its number.
    pub fn file_name(&self) -> String {
        sst_file_name(self.number)
    }
}

/// Decoded manifest contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub next_file_number: u64,
    pub last_sequence: u64,
    /// Active WAL segments, ascending (replay order).
    pub wal_segments: Vec<u64>,
    /// Ordered oldest data first: sequence ranges are disjoint and increasing.
    /// File numbers need not be: a compaction output has a new number but takes
    /// the place of the older tables it replaced.
    pub tables: Vec<TableRecord>,
}

impl Manifest {
    /// Manifest of a database with no tables and no WAL segments.
    pub fn empty(next_file_number: u64) -> Self {
        Self {
            next_file_number,
            last_sequence: 0,
            wal_segments: Vec::new(),
            tables: Vec::new(),
        }
    }

    pub fn path(dir: &Path) -> PathBuf {
        dir.join(FILE_NAME)
    }

    /// Serialize to the on-disk format.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&self.next_file_number.to_le_bytes());
        out.extend_from_slice(&self.last_sequence.to_le_bytes());
        out.extend_from_slice(&(self.wal_segments.len() as u32).to_le_bytes());
        for number in &self.wal_segments {
            out.extend_from_slice(&number.to_le_bytes());
        }
        out.extend_from_slice(&(self.tables.len() as u32).to_le_bytes());
        for table in &self.tables {
            out.extend_from_slice(&table.number.to_le_bytes());
            out.extend_from_slice(&table.level.to_le_bytes());
            let name = table.file_name();
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&table.file_size.to_le_bytes());
            out.extend_from_slice(&table.entry_count.to_le_bytes());
            out.extend_from_slice(&table.min_sequence.to_le_bytes());
            out.extend_from_slice(&table.max_sequence.to_le_bytes());
            for key in [&table.min_key, &table.max_key] {
                out.extend_from_slice(&(key.len() as u32).to_le_bytes());
                out.extend_from_slice(key);
            }
        }
        let crc = crc32c::crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Parse and validate. `path` is used only for error messages.
    pub fn decode(bytes: &[u8], path: &Path) -> Result<Self> {
        parse(bytes).map_err(|detail| Error::corruption(path, 0, detail))
    }

    /// Read the manifest of `dir`; `None` if the file does not exist.
    pub fn load(dir: &Path) -> Result<Option<Self>> {
        let path = Self::path(dir);
        match fs::read(&path) {
            Ok(bytes) => Self::decode(&bytes, &path).map(Some),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(Error::Io {
                context: "reading manifest",
                source: err,
            }),
        }
    }

    /// Atomically replace the manifest of `dir`. When this returns `Ok` the new
    /// manifest is durable; if it returns `Err` the old or the new one may be
    /// in place, which is why callers treat a failure here as poisoning.
    pub fn store(&self, dir: &Path) -> Result<()> {
        atomic_write(&Self::path(dir), &self.encode())
    }
}

/// Bounds-checked field reader.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> std::result::Result<&'a [u8], String> {
        if n > self.0.len() {
            return Err("truncated manifest".into());
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> std::result::Result<[u8; N], String> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u16(&mut self) -> std::result::Result<u16, String> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> std::result::Result<u32, String> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> std::result::Result<u64, String> {
        self.array().map(u64::from_le_bytes)
    }

    fn key(&mut self) -> std::result::Result<Vec<u8>, String> {
        let len = self.u32()? as usize;
        if len > MAX_KEY_LEN {
            return Err("key length out of range".into());
        }
        self.take(len).map(<[u8]>::to_vec)
    }
}

fn parse(bytes: &[u8]) -> std::result::Result<Manifest, String> {
    if bytes.len() < 12 {
        return Err("manifest is too short".into());
    }
    let (body, crc_bytes) = bytes.split_at(bytes.len() - 4);
    if crc32c::crc32c(body) != Reader(crc_bytes).u32()? {
        return Err("manifest checksum mismatch".into());
    }
    let mut reader = Reader(body);
    if reader.take(4)? != MAGIC {
        return Err("bad manifest magic".into());
    }
    let version = reader.u32()?;
    if version != FORMAT_VERSION {
        return Err(format!("unsupported database format version {version}"));
    }
    let next_file_number = reader.u64()?;
    if next_file_number > MAX_FILE_NUMBER {
        return Err("file counter is out of range".into());
    }
    let last_sequence = reader.u64()?;

    let mut wal_segments: Vec<u64> = Vec::new();
    for _ in 0..reader.u32()? {
        let number = reader.u64()?;
        if number >= next_file_number {
            return Err("WAL segment is ahead of the file counter".into());
        }
        if wal_segments.last().is_some_and(|&prev| prev >= number) {
            return Err("WAL segments are not in ascending order".into());
        }
        wal_segments.push(number);
    }

    let mut tables: Vec<TableRecord> = Vec::new();
    for _ in 0..reader.u32()? {
        let number = reader.u64()?;
        let level = reader.u32()?;
        let name_len = usize::from(reader.u16()?);
        let name = reader.take(name_len)?;
        if name != sst_file_name(number).as_bytes() {
            return Err("table file name does not match its number".into());
        }
        let record = TableRecord {
            number,
            level,
            file_size: reader.u64()?,
            entry_count: reader.u64()?,
            min_sequence: reader.u64()?,
            max_sequence: reader.u64()?,
            min_key: reader.key()?,
            max_key: reader.key()?,
        };
        if record.level != 0 {
            return Err(format!("unsupported table level {level}"));
        }
        if record.number >= next_file_number
            || record.entry_count == 0
            || record.min_sequence > record.max_sequence
            || record.min_key > record.max_key
        {
            return Err("table record is inconsistent".into());
        }
        if tables.iter().any(|t| t.number == record.number) {
            return Err("a table is listed twice".into());
        }
        // The read path stops at the first table that knows a key, which is only
        // correct if newer tables hold strictly newer sequences.
        if tables
            .last()
            .is_some_and(|prev| prev.max_sequence >= record.min_sequence)
        {
            return Err("table sequence ranges overlap or are out of order".into());
        }
        if record.max_sequence > last_sequence {
            return Err("last_sequence is behind a listed table".into());
        }
        tables.push(record);
    }
    if !reader.0.is_empty() {
        return Err("unexpected bytes after the table list".into());
    }
    Ok(Manifest {
        next_file_number,
        last_sequence,
        wal_segments,
        tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(number: u64, min_sequence: u64, max_sequence: u64) -> TableRecord {
        TableRecord {
            number,
            level: 0,
            file_size: 4096,
            entry_count: 3,
            min_sequence,
            max_sequence,
            min_key: b"a".to_vec(),
            max_key: b"m".to_vec(),
        }
    }

    fn sample() -> Manifest {
        Manifest {
            next_file_number: 9,
            last_sequence: 120,
            wal_segments: vec![6, 8],
            tables: vec![table(2, 1, 50), table(5, 51, 120)],
        }
    }

    fn decode(manifest: &Manifest) -> Result<Manifest> {
        Manifest::decode(&manifest.encode(), Path::new("m"))
    }

    #[test]
    fn round_trips_through_bytes_and_disk() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = sample();
        assert_eq!(decode(&manifest).unwrap(), manifest);

        assert_eq!(Manifest::load(dir.path()).unwrap(), None);
        manifest.store(dir.path()).unwrap();
        assert_eq!(Manifest::load(dir.path()).unwrap(), Some(manifest.clone()));

        let mut newer = manifest;
        newer.last_sequence = 200;
        newer.store(dir.path()).unwrap();
        assert_eq!(
            Manifest::load(dir.path()).unwrap().unwrap().last_sequence,
            200
        );
        assert!(!crate::fsutil::tmp_path(&Manifest::path(dir.path())).exists());
    }

    #[test]
    fn empty_manifest_round_trips() {
        let manifest = Manifest::empty(3);
        assert_eq!(decode(&manifest).unwrap(), manifest);
    }

    #[test]
    fn any_flipped_byte_or_truncation_is_rejected() {
        let bytes = sample().encode();
        for index in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[index] ^= 0x01;
            assert!(
                Manifest::decode(&damaged, Path::new("m")).is_err(),
                "flip {index}"
            );
        }
        for len in 0..bytes.len() {
            assert!(
                Manifest::decode(&bytes[..len], Path::new("m")).is_err(),
                "len {len}"
            );
        }
    }

    #[test]
    fn inconsistent_contents_are_rejected_even_with_a_valid_checksum() {
        type Damage = fn(&mut Manifest);
        let cases: [(&str, Damage); 10] = [
            ("table order", |m| m.tables.reverse()),
            ("duplicate table", |m| {
                m.tables[1].number = m.tables[0].number
            }),
            ("table beyond counter", |m| m.next_file_number = 5),
            ("sequence range", |m| m.tables[0].min_sequence = 99),
            ("overlap", |m| m.tables[1].min_sequence = 50),
            ("stale last_sequence", |m| m.last_sequence = 119),
            ("WAL order", |m| m.wal_segments.reverse()),
            ("WAL beyond counter", |m| m.wal_segments.push(9)),
            ("level", |m| m.tables[0].level = 1),
            ("key range", |m| m.tables[0].min_key = b"z".to_vec()),
        ];
        for (name, damage) in cases {
            let mut manifest = sample();
            damage(&mut manifest);
            assert!(decode(&manifest).is_err(), "{name} was accepted");
        }
    }

    #[test]
    fn table_numbers_need_not_follow_age() {
        // As after compacting the older of two tables.
        let mut manifest = sample();
        manifest.tables[0].number = 7;
        assert_eq!(decode(&manifest).unwrap(), manifest);
    }

    #[test]
    fn wrong_file_name_and_old_version_are_rejected() {
        let reseal = |bytes: &mut Vec<u8>| {
            let body = bytes.len() - 4;
            let crc = crc32c::crc32c(&bytes[..body]);
            bytes[body..].copy_from_slice(&crc.to_le_bytes());
        };

        let mut bytes = sample().encode();
        let at = bytes.windows(10).position(|w| w == b"000002.sst").unwrap();
        bytes[at + 5] = b'3';
        reseal(&mut bytes);
        assert!(Manifest::decode(&bytes, Path::new("m")).is_err());

        let mut bytes = sample().encode();
        bytes[4] = 1;
        reseal(&mut bytes);
        let err = Manifest::decode(&bytes, Path::new("m")).unwrap_err();
        assert!(err.to_string().contains("version 1"), "{err}");
    }
}
