//! SSTable reader.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{
    TableProperties, ENTRY_FIXED_LEN, FOOTER_LEN, FOOTER_MAGIC, FORMAT_VERSION, HEADER_LEN,
    HEADER_MAGIC, KIND_DELETE, KIND_PUT,
};
use crate::error::{Error, Result};
use crate::memtable::{Entry, Lookup, MemTableEntry};
use crate::record::{MAX_KEY_LEN, MAX_VALUE_LEN};

struct IndexEntry {
    first_key: Vec<u8>,
    offset: u64,
    len: u32,
}

/// An open, immutable SSTable.
///
/// Opening validates the header, footer, meta block and index block and keeps the
/// index (one key per data block) in memory. Data blocks are read on demand and
/// their checksums are verified every time. The file handle sits behind a mutex,
/// so concurrent lookups on the same table serialize their disk reads.
pub struct SsTable {
    path: PathBuf,
    file: Mutex<File>,
    index: Vec<IndexEntry>,
    props: TableProperties,
}

impl std::fmt::Debug for SsTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SsTable")
            .field("path", &self.path)
            .field("blocks", &self.index.len())
            .field("props", &self.props)
            .finish()
    }
}

/// Bounds-checked little-endian reader over a byte slice.
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Option<u64> {
        self.take(8)
            .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
}

impl SsTable {
    /// Open and validate the table at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).map_err(Error::io("opening SSTable"))?;
        let file_len = file
            .metadata()
            .map_err(Error::io("reading SSTable length"))?
            .len();
        let corrupt = |offset: u64, detail: &str| Error::corruption(path, offset, detail);

        if file_len < (HEADER_LEN + FOOTER_LEN) as u64 {
            return Err(corrupt(0, "file is too short to be an SSTable"));
        }

        // Header.
        let header = read_exact_at(&mut file, path, 0, HEADER_LEN)?;
        if &header[..4] != HEADER_MAGIC {
            return Err(corrupt(0, "bad header magic"));
        }
        if checksum_of(&header[..HEADER_LEN - 4]) != le_u32(&header[HEADER_LEN - 4..]) {
            return Err(corrupt(0, "header checksum mismatch"));
        }
        let version = u16::from_le_bytes([header[4], header[5]]);
        if version != FORMAT_VERSION {
            return Err(corrupt(
                4,
                &format!("unsupported SSTable version {version}"),
            ));
        }

        // Footer.
        let footer_start = file_len - FOOTER_LEN as u64;
        let footer = read_exact_at(&mut file, path, footer_start, FOOTER_LEN)?;
        if &footer[28..32] != FOOTER_MAGIC {
            return Err(corrupt(footer_start, "bad footer magic"));
        }
        if checksum_of(&footer[..FOOTER_LEN - 4]) != le_u32(&footer[FOOTER_LEN - 4..]) {
            return Err(corrupt(footer_start, "footer checksum mismatch"));
        }
        let mut cur = Cursor::new(&footer);
        let meta_offset = cur.u64().unwrap_or(0);
        let meta_len = u64::from(cur.u32().unwrap_or(0));
        let index_offset = cur.u64().unwrap_or(0);
        let index_len = u64::from(cur.u32().unwrap_or(0));
        let footer_version = cur.u16().unwrap_or(0);
        if footer_version != FORMAT_VERSION {
            return Err(corrupt(footer_start, "footer version mismatch"));
        }
        let meta_end = meta_offset.checked_add(meta_len);
        let index_end = index_offset.checked_add(index_len);
        if meta_offset < HEADER_LEN as u64
            || meta_end != Some(index_offset)
            || index_end != Some(footer_start)
        {
            return Err(corrupt(footer_start, "footer regions are inconsistent"));
        }

        // Meta block.
        let meta = read_exact_at(&mut file, path, meta_offset, meta_len as usize)?;
        let props = parse_meta(&meta, file_len)
            .map_err(|detail| Error::corruption(path, meta_offset, detail))?;

        // Index block.
        let raw_index = read_exact_at(&mut file, path, index_offset, index_len as usize)?;
        let index = parse_index(&raw_index, meta_offset)
            .map_err(|detail| Error::corruption(path, index_offset, detail))?;
        if index.first().map(|e| e.first_key.as_slice()) != Some(props.min_key.as_slice()) {
            return Err(corrupt(
                index_offset,
                "index does not start at the minimum key",
            ));
        }

        Ok(Self {
            path: path.to_path_buf(),
            file: Mutex::new(file),
            index,
            props,
        })
    }

    /// Path of the table file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Meta-block summary of the table.
    pub fn properties(&self) -> &TableProperties {
        &self.props
    }

    /// Number of data blocks.
    pub fn block_count(&self) -> usize {
        self.index.len()
    }

    /// Newest version of `key` with sequence `<= read_sequence`.
    ///
    /// `Lookup::Deleted` means the table holds a tombstone that shadows older
    /// tables; `Lookup::NotFound` means this table says nothing about the key.
    pub fn get(&self, key: &[u8], read_sequence: u64) -> Result<Lookup> {
        if key < self.props.min_key.as_slice() || key > self.props.max_key.as_slice() {
            return Ok(Lookup::NotFound);
        }
        // Last block whose first key is <= key. All versions of a key share a
        // block, so no other block can hold it.
        let after = self
            .index
            .partition_point(|entry| entry.first_key.as_slice() <= key);
        let Some(block) = after.checked_sub(1) else {
            return Ok(Lookup::NotFound);
        };

        for entry in self.read_block(block)? {
            match entry.key.as_slice().cmp(key) {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Greater => break,
                std::cmp::Ordering::Equal => {
                    if entry.sequence <= read_sequence {
                        return Ok(match entry.entry {
                            Entry::Put(value) => Lookup::Found(value),
                            Entry::Delete => Lookup::Deleted,
                        });
                    }
                }
            }
        }
        Ok(Lookup::NotFound)
    }

    /// Iterate every entry in file order (key ascending, sequence descending).
    /// Each block is checksum-verified as it is reached; an error ends iteration.
    pub fn iter(&self) -> SsTableIter<'_> {
        SsTableIter {
            table: self,
            next_block: 0,
            current: Vec::new().into_iter(),
            failed: false,
        }
    }

    fn read_block(&self, block: usize) -> Result<Vec<MemTableEntry>> {
        let index = &self.index[block];
        let raw = {
            let mut file = self.file.lock().map_err(|_| Error::LockPoisoned)?;
            read_exact_at(&mut file, &self.path, index.offset, index.len as usize)?
        };
        self.decode_block(block, &raw)
    }

    fn decode_block(&self, block: usize, raw: &[u8]) -> Result<Vec<MemTableEntry>> {
        let offset = self.index[block].offset;
        let corrupt = |detail: &str| Error::corruption(&self.path, offset, detail);

        if raw.len() < 8 {
            return Err(corrupt("data block is too short"));
        }
        let (body, crc_bytes) = raw.split_at(raw.len() - 4);
        if checksum_of(body) != le_u32(crc_bytes) {
            return Err(corrupt("data block checksum mismatch"));
        }
        let mut cur = Cursor::new(body);
        let count = cur.u32().ok_or_else(|| corrupt("truncated block"))?;
        if count == 0 {
            return Err(corrupt("data block has no entries"));
        }

        let mut entries: Vec<MemTableEntry> = Vec::new();
        for _ in 0..count {
            if cur.remaining() < ENTRY_FIXED_LEN {
                return Err(corrupt("truncated entry header"));
            }
            let key_len = cur.u32().unwrap_or(0) as usize;
            let sequence = cur.u64().unwrap_or(0);
            let kind = cur.u8().unwrap_or(0);
            let value_len = cur.u32().unwrap_or(0) as usize;
            if key_len > MAX_KEY_LEN || value_len > MAX_VALUE_LEN {
                return Err(corrupt("entry length out of range"));
            }
            let key = cur
                .take(key_len)
                .ok_or_else(|| corrupt("truncated entry key"))?
                .to_vec();
            let value = cur
                .take(value_len)
                .ok_or_else(|| corrupt("truncated entry value"))?;
            let entry = match kind {
                KIND_PUT => Entry::Put(value.to_vec()),
                KIND_DELETE if value_len == 0 => Entry::Delete,
                _ => return Err(corrupt("invalid entry kind")),
            };
            if sequence < self.props.min_sequence || sequence > self.props.max_sequence {
                return Err(corrupt("entry sequence outside the table's range"));
            }
            if let Some(prev) = entries.last() {
                let ordered = key > prev.key || (key == prev.key && sequence < prev.sequence);
                if !ordered {
                    return Err(corrupt("entries are out of order"));
                }
            }
            entries.push(MemTableEntry {
                key,
                sequence,
                entry,
            });
        }
        if cur.remaining() != 0 {
            return Err(corrupt("unexpected bytes after the last entry"));
        }
        if entries[0].key != self.index[block].first_key {
            return Err(corrupt("block does not start at its indexed key"));
        }
        Ok(entries)
    }
}

/// Sequential iterator over a table. See [`SsTable::iter`].
pub struct SsTableIter<'a> {
    table: &'a SsTable,
    next_block: usize,
    current: std::vec::IntoIter<MemTableEntry>,
    failed: bool,
}

impl Iterator for SsTableIter<'_> {
    type Item = Result<MemTableEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            if let Some(entry) = self.current.next() {
                return Some(Ok(entry));
            }
            if self.next_block >= self.table.index.len() {
                return None;
            }
            match self.table.read_block(self.next_block) {
                Ok(entries) => {
                    self.next_block += 1;
                    self.current = entries.into_iter();
                }
                Err(err) => {
                    self.failed = true;
                    return Some(Err(err));
                }
            }
        }
    }
}

fn checksum_of(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
}

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_exact_at(file: &mut File, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))
        .map_err(Error::io("seeking in SSTable"))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::corruption(path, offset, "file ends before the expected region")
        } else {
            Error::Io {
                context: "reading SSTable",
                source: err,
            }
        }
    })?;
    Ok(buf)
}

fn parse_meta(meta: &[u8], file_len: u64) -> std::result::Result<TableProperties, &'static str> {
    if meta.len() < 4 {
        return Err("meta block is too short");
    }
    let (body, crc_bytes) = meta.split_at(meta.len() - 4);
    if checksum_of(body) != le_u32(crc_bytes) {
        return Err("meta block checksum mismatch");
    }
    let mut cur = Cursor::new(body);
    let entry_count = cur.u64().ok_or("truncated meta block")?;
    let min_sequence = cur.u64().ok_or("truncated meta block")?;
    let max_sequence = cur.u64().ok_or("truncated meta block")?;
    let min_len = cur.u32().ok_or("truncated meta block")? as usize;
    let min_key = cur.take(min_len).ok_or("truncated meta block")?.to_vec();
    let max_len = cur.u32().ok_or("truncated meta block")? as usize;
    let max_key = cur.take(max_len).ok_or("truncated meta block")?.to_vec();
    if cur.remaining() != 0 {
        return Err("unexpected bytes in meta block");
    }
    if entry_count == 0 || min_sequence > max_sequence || min_key > max_key {
        return Err("meta block values are inconsistent");
    }
    Ok(TableProperties {
        file_size: file_len,
        entry_count,
        min_sequence,
        max_sequence,
        min_key,
        max_key,
    })
}

fn parse_index(raw: &[u8], data_end: u64) -> std::result::Result<Vec<IndexEntry>, &'static str> {
    if raw.len() < 8 {
        return Err("index block is too short");
    }
    let (body, crc_bytes) = raw.split_at(raw.len() - 4);
    if checksum_of(body) != le_u32(crc_bytes) {
        return Err("index block checksum mismatch");
    }
    let mut cur = Cursor::new(body);
    let count = cur.u32().ok_or("truncated index block")? as usize;
    if count == 0 {
        return Err("index has no blocks");
    }
    let mut index: Vec<IndexEntry> = Vec::new();
    let mut expected_offset = HEADER_LEN as u64;
    for _ in 0..count {
        let key_len = cur.u32().ok_or("truncated index entry")? as usize;
        if key_len > MAX_KEY_LEN {
            return Err("index key length out of range");
        }
        let first_key = cur.take(key_len).ok_or("truncated index entry")?.to_vec();
        let offset = cur.u64().ok_or("truncated index entry")?;
        let len = cur.u32().ok_or("truncated index entry")?;
        if offset != expected_offset || len < 8 {
            return Err("data blocks are not contiguous");
        }
        expected_offset = expected_offset
            .checked_add(u64::from(len))
            .ok_or("data block length overflows")?;
        if let Some(prev) = index.last() {
            if first_key <= prev.first_key {
                return Err("index keys are not strictly increasing");
            }
        }
        index.push(IndexEntry {
            first_key,
            offset,
            len,
        });
    }
    if cur.remaining() != 0 {
        return Err("unexpected bytes in index block");
    }
    if expected_offset != data_end {
        return Err("data blocks do not fill the data region");
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::super::{sst_path, SsTableBuilder};
    use super::*;
    use std::fs;

    type Row = (Vec<u8>, u64, Entry);

    fn put(key: &str, seq: u64, value: &str) -> Row {
        (
            key.as_bytes().to_vec(),
            seq,
            Entry::Put(value.as_bytes().to_vec()),
        )
    }

    fn tombstone(key: &str, seq: u64) -> Row {
        (key.as_bytes().to_vec(), seq, Entry::Delete)
    }

    fn build(dir: &Path, number: u64, rows: &[Row]) -> PathBuf {
        let path = sst_path(dir, number);
        let mut builder = SsTableBuilder::create(&path).unwrap();
        for (key, seq, entry) in rows {
            builder.add(key, *seq, entry).unwrap();
        }
        builder.finish().unwrap();
        path
    }

    fn collect(table: &SsTable) -> Vec<Row> {
        table
            .iter()
            .map(|e| {
                let e = e.unwrap();
                (e.key, e.sequence, e.entry)
            })
            .collect()
    }

    fn many_rows(n: usize) -> Vec<Row> {
        (0..n)
            .map(|i| put(&format!("key{i:05}"), (i + 1) as u64, &format!("value-{i}")))
            .collect()
    }

    #[test]
    fn round_trips_in_order_across_many_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let rows = many_rows(1000);
        let path = build(dir.path(), 1, &rows);
        let table = SsTable::open(&path).unwrap();

        assert!(table.block_count() > 5, "expected several blocks");
        assert_eq!(collect(&table), rows);
        let props = table.properties();
        assert_eq!(props.entry_count, 1000);
        assert_eq!(props.min_sequence, 1);
        assert_eq!(props.max_sequence, 1000);
        assert_eq!(props.min_key, b"key00000");
        assert_eq!(props.max_key, b"key00999");
        assert_eq!(props.file_size, fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn point_lookups_find_every_key_and_reject_missing_ones() {
        let dir = tempfile::tempdir().unwrap();
        let rows = many_rows(500);
        let table = SsTable::open(&build(dir.path(), 1, &rows)).unwrap();

        for (key, _, entry) in &rows {
            let Entry::Put(value) = entry else { panic!() };
            assert_eq!(
                table.get(key, u64::MAX).unwrap(),
                Lookup::Found(value.clone())
            );
        }
        for missing in ["a", "key", "key00000x", "key00250-", "key99999", "zzz", ""] {
            assert_eq!(
                table.get(missing.as_bytes(), u64::MAX).unwrap(),
                Lookup::NotFound,
                "{missing:?}"
            );
        }
    }

    #[test]
    fn duplicate_keys_keep_every_version_and_respect_read_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let rows = vec![
            put("a", 9, "a-new"),
            put("a", 5, "a-mid"),
            tombstone("a", 3),
            put("a", 1, "a-old"),
            put("b", 4, "b"),
        ];
        let table = SsTable::open(&build(dir.path(), 1, &rows)).unwrap();

        assert_eq!(collect(&table), rows);
        let get = |seq| table.get(b"a", seq).unwrap();
        assert_eq!(get(u64::MAX), Lookup::Found(b"a-new".to_vec()));
        assert_eq!(get(9), Lookup::Found(b"a-new".to_vec()));
        assert_eq!(get(8), Lookup::Found(b"a-mid".to_vec()));
        assert_eq!(get(4), Lookup::Deleted);
        assert_eq!(get(2), Lookup::Found(b"a-old".to_vec()));
        assert_eq!(get(0), Lookup::NotFound);
    }

    #[test]
    fn all_versions_of_one_key_stay_in_one_block_even_when_large() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(1500);
        let mut rows: Vec<Row> = vec![put("a", 100, "first")];
        for seq in (1..=10).rev() {
            rows.push(put("m", seq, &big));
        }
        rows.push(put("z", 200, "last"));
        let table = SsTable::open(&build(dir.path(), 1, &rows)).unwrap();

        assert!(table.block_count() >= 2);
        assert_eq!(collect(&table), rows);
        assert_eq!(table.get(b"m", 5).unwrap(), Lookup::Found(big.into_bytes()));
        assert_eq!(table.get(b"m", 0).unwrap(), Lookup::NotFound);
        assert_eq!(
            table.get(b"z", u64::MAX).unwrap(),
            Lookup::Found(b"last".to_vec())
        );
    }

    #[test]
    fn empty_key_empty_value_and_tombstones_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let rows = vec![put("", 1, "empty-key"), put("e", 2, ""), tombstone("t", 3)];
        let table = SsTable::open(&build(dir.path(), 1, &rows)).unwrap();
        assert_eq!(collect(&table), rows);
        assert_eq!(
            table.get(b"", u64::MAX).unwrap(),
            Lookup::Found(b"empty-key".to_vec())
        );
        assert_eq!(
            table.get(b"e", u64::MAX).unwrap(),
            Lookup::Found(Vec::new())
        );
        assert_eq!(table.get(b"t", u64::MAX).unwrap(), Lookup::Deleted);
    }

    #[test]
    fn builder_rejects_out_of_order_duplicate_and_empty_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = sst_path(dir.path(), 1);
        let mut builder = SsTableBuilder::create(&path).unwrap();
        builder.add(b"b", 5, &Entry::Delete).unwrap();
        for (key, seq) in [(&b"a"[..], 9u64), (b"b", 5), (b"b", 6)] {
            let err = builder.add(key, seq, &Entry::Delete).unwrap_err();
            assert!(matches!(err, Error::InvalidArgument(_)), "{key:?}/{seq}");
        }
        builder.add(b"b", 4, &Entry::Delete).unwrap();
        drop(builder);

        let empty = SsTableBuilder::create(&sst_path(dir.path(), 2)).unwrap();
        assert!(matches!(empty.finish(), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn table_is_only_visible_after_finish_and_unfinished_builds_vanish() {
        let dir = tempfile::tempdir().unwrap();
        let path = sst_path(dir.path(), 1);
        let tmp = crate::fsutil::tmp_path(&path);

        let mut builder = SsTableBuilder::create(&path).unwrap();
        builder.add(b"k", 1, &Entry::Put(b"v".to_vec())).unwrap();
        assert!(tmp.exists());
        assert!(!path.exists(), "unfinished table must not be published");
        drop(builder);
        assert!(!tmp.exists());
        assert!(!path.exists());

        let mut builder = SsTableBuilder::create(&path).unwrap();
        builder.add(b"k", 1, &Entry::Put(b"v".to_vec())).unwrap();
        builder.finish().unwrap();
        assert!(path.exists());
        assert!(!tmp.exists());
    }

    #[test]
    fn flipping_any_single_byte_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let rows = vec![
            put("apple", 3, "red"),
            put("apple", 1, "green"),
            tombstone("banana", 2),
            put("cherry", 4, ""),
        ];
        let path = build(dir.path(), 1, &rows);
        let original = fs::read(&path).unwrap();

        for index in 0..original.len() {
            let mut damaged = original.clone();
            damaged[index] ^= 0x01;
            let bad = dir.path().join("bad.sst");
            fs::write(&bad, &damaged).unwrap();

            let detected = match SsTable::open(&bad) {
                Err(err) => err.is_corruption(),
                Ok(table) => table.iter().any(|e| e.is_err()),
            };
            assert!(detected, "flip at byte {index} went unnoticed");
        }
    }

    #[test]
    fn every_truncation_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = build(dir.path(), 1, &many_rows(30));
        let original = fs::read(&path).unwrap();
        for len in 0..original.len() {
            let bad = dir.path().join("short.sst");
            fs::write(&bad, &original[..len]).unwrap();
            assert!(SsTable::open(&bad).is_err(), "length {len} was accepted");
        }
    }

    #[test]
    fn corrupt_data_block_is_reported_on_get_not_hidden_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = build(dir.path(), 1, &many_rows(300));
        let mut data = fs::read(&path).unwrap();
        data[HEADER_LEN + 20] ^= 0xFF;
        fs::write(&path, &data).unwrap();

        let table = SsTable::open(&path).expect("index and footer are intact");
        let err = table.get(b"key00000", u64::MAX).unwrap_err();
        assert!(err.is_corruption(), "{err}");
        assert!(table.iter().any(|e| e.is_err()));
    }

    #[test]
    fn wrong_magic_and_short_files_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = build(dir.path(), 1, &many_rows(5));
        let original = fs::read(&path).unwrap();

        let mut bad = original.clone();
        bad[0] = b'X';
        fs::write(&path, &bad).unwrap();
        assert!(SsTable::open(&path).unwrap_err().is_corruption());

        fs::write(&path, b"short").unwrap();
        assert!(SsTable::open(&path).unwrap_err().is_corruption());
    }
}
