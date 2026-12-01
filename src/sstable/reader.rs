//! SSTable reader.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{
    BloomFilter, TableMemory, TableProperties, ENTRY_FIXED_LEN, FOOTER_MAGIC, FOOTER_V1_LEN,
    FOOTER_V2_LEN, FORMAT_V1, FORMAT_V2, HEADER_LEN, HEADER_MAGIC, KIND_DELETE, KIND_PUT,
};
use crate::error::{Error, Result};
use crate::memtable::{Entry, Lookup, MemTableEntry};
use crate::metrics::{ReadCounters, ReadMetrics};
use crate::record::{MAX_KEY_LEN, MAX_VALUE_LEN};

struct IndexEntry {
    first_key: Vec<u8>,
    offset: u64,
    len: u32,
}

/// An open, immutable SSTable.
///
/// Opening validates the header, footer, filter, meta block and index block and
/// keeps the filter and the sparse index (one key per data block) in memory. Data
/// blocks are read on demand and their checksums are verified every time. On
/// Unix, concurrent lookups read the file in parallel (positional reads); other
/// platforms serialize reads of one table.
pub struct SsTable {
    path: PathBuf,
    file: TableFile,
    index: Vec<IndexEntry>,
    props: TableProperties,
    filter: Option<BloomFilter>,
    version: u16,
    counters: Arc<ReadCounters>,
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

/// A file read at explicit offsets by any number of threads.
#[cfg(unix)]
struct TableFile(File);

#[cfg(unix)]
impl TableFile {
    fn new(file: File) -> Self {
        Self(file)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.0, buf, offset)
    }
}

/// Without positional reads, one cursor shared behind a lock.
#[cfg(not(unix))]
struct TableFile(std::sync::Mutex<File>);

#[cfg(not(unix))]
impl TableFile {
    fn new(file: File) -> Self {
        Self(std::sync::Mutex::new(file))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        // A panic while holding the lock leaves nothing inconsistent: every read
        // seeks first.
        let mut file = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
}

/// One entry, borrowing from the block that holds it.
struct EntryRef<'a> {
    key: &'a [u8],
    sequence: u64,
    /// `None` for a tombstone.
    value: Option<&'a [u8]>,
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
        Self::open_with_counters(path, Arc::default())
    }

    /// Open a table whose lookups are counted in `counters`.
    pub(crate) fn open_with_counters(path: &Path, counters: Arc<ReadCounters>) -> Result<Self> {
        let file = File::open(path).map_err(Error::io("opening SSTable"))?;
        let file_len = file
            .metadata()
            .map_err(Error::io("reading SSTable length"))?
            .len();
        let file = TableFile::new(file);
        let corrupt = |offset: u64, detail: &str| Error::corruption(path, offset, detail);

        if file_len < (HEADER_LEN + FOOTER_V1_LEN) as u64 {
            return Err(corrupt(0, "file is too short to be an SSTable"));
        }

        // Header.
        let header = read_exact_at(&file, path, 0, HEADER_LEN)?;
        if &header[..4] != HEADER_MAGIC {
            return Err(corrupt(0, "bad header magic"));
        }
        if checksum_of(&header[..HEADER_LEN - 4]) != le_u32(&header[HEADER_LEN - 4..]) {
            return Err(corrupt(0, "header checksum mismatch"));
        }
        let version = u16::from_le_bytes([header[4], header[5]]);
        let footer_len = match version {
            FORMAT_V1 => FOOTER_V1_LEN,
            FORMAT_V2 => FOOTER_V2_LEN,
            other => return Err(corrupt(4, &format!("unsupported SSTable version {other}"))),
        };
        if file_len < (HEADER_LEN + footer_len) as u64 {
            return Err(corrupt(0, "file is too short to be an SSTable"));
        }

        // Footer.
        let footer_start = file_len - footer_len as u64;
        let footer = read_exact_at(&file, path, footer_start, footer_len)?;
        if &footer[footer_len - 8..footer_len - 4] != FOOTER_MAGIC {
            return Err(corrupt(footer_start, "bad footer magic"));
        }
        if checksum_of(&footer[..footer_len - 4]) != le_u32(&footer[footer_len - 4..]) {
            return Err(corrupt(footer_start, "footer checksum mismatch"));
        }
        let mut cur = Cursor::new(&footer);
        let truncated = || corrupt(footer_start, "truncated footer");
        let filter_region = if version == FORMAT_V2 {
            let offset = cur.u64().ok_or_else(truncated)?;
            let len = cur.u32().ok_or_else(truncated)?;
            Some((offset, u64::from(len)))
        } else {
            None
        };
        let meta_offset = cur.u64().ok_or_else(truncated)?;
        let meta_len = u64::from(cur.u32().ok_or_else(truncated)?);
        let index_offset = cur.u64().ok_or_else(truncated)?;
        let index_len = u64::from(cur.u32().ok_or_else(truncated)?);
        if cur.u16().ok_or_else(truncated)? != version {
            return Err(corrupt(footer_start, "footer version mismatch"));
        }
        // Data blocks end where the filter starts, or where the meta block does.
        let data_end = filter_region.map_or(meta_offset, |(offset, _)| offset);
        if data_end < HEADER_LEN as u64
            || filter_region
                .is_some_and(|(offset, len)| offset.checked_add(len) != Some(meta_offset))
            || meta_offset.checked_add(meta_len) != Some(index_offset)
            || index_offset.checked_add(index_len) != Some(footer_start)
        {
            return Err(corrupt(footer_start, "footer regions are inconsistent"));
        }

        // Meta block.
        let meta = read_exact_at(&file, path, meta_offset, meta_len as usize)?;
        let props = parse_meta(&meta, file_len)
            .map_err(|detail| Error::corruption(path, meta_offset, detail))?;

        // Index block.
        let raw_index = read_exact_at(&file, path, index_offset, index_len as usize)?;
        let mut index = parse_index(&raw_index, data_end)
            .map_err(|detail| Error::corruption(path, index_offset, detail))?;
        if index.first().map(|e| e.first_key.as_slice()) != Some(props.min_key.as_slice()) {
            return Err(corrupt(
                index_offset,
                "index does not start at the minimum key",
            ));
        }

        index.shrink_to_fit();

        // Filter block.
        let filter = match filter_region {
            Some((offset, len)) if len > 0 => {
                let raw = read_exact_at(&file, path, offset, len as usize)?;
                let filter = BloomFilter::decode(&raw)
                    .map_err(|err| Error::corruption(path, offset, err.to_string()))?;
                if filter.key_count() == 0 || filter.key_count() > props.entry_count {
                    return Err(Error::corruption(
                        path,
                        offset,
                        "filter key count does not fit the table",
                    ));
                }
                Some(filter)
            }
            _ => None,
        };

        Ok(Self {
            path: path.to_path_buf(),
            file,
            index,
            props,
            filter,
            version,
            counters,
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

    /// Format version of the file.
    pub fn format_version(&self) -> u16 {
        self.version
    }

    /// The table's Bloom filter, if it has one.
    pub fn filter(&self) -> Option<&BloomFilter> {
        self.filter.as_ref()
    }

    /// The sparse index: each block's first key, file offset and length.
    pub fn index_entries(&self) -> impl Iterator<Item = (&[u8], u64, u32)> {
        self.index
            .iter()
            .map(|e| (e.first_key.as_slice(), e.offset, e.len))
    }

    /// Memory held for the sparse index and the filter.
    pub fn memory(&self) -> TableMemory {
        let keys: usize = self.index.iter().map(|e| e.first_key.capacity()).sum();
        TableMemory {
            index_bytes: self.index.capacity() * std::mem::size_of::<IndexEntry>() + keys,
            filter_bytes: self.filter.as_ref().map_or(0, BloomFilter::memory_bytes),
        }
    }

    /// Counters of this table's counter set: its own when opened directly, the
    /// whole database's when opened by a database.
    pub fn metrics(&self) -> ReadMetrics {
        self.counters.snapshot()
    }

    /// Newest version of `key` with sequence `<= read_sequence`.
    ///
    /// `Lookup::Deleted` means the table holds a tombstone that shadows older
    /// tables; `Lookup::NotFound` means this table says nothing about the key.
    ///
    /// Checks, in order of cost: the table's key range, the Bloom filter, then
    /// the sparse index and one data block.
    pub fn get(&self, key: &[u8], read_sequence: u64) -> Result<Lookup> {
        let counters = &*self.counters;
        counters.table_lookups.increment();
        if key < self.props.min_key.as_slice() || key > self.props.max_key.as_slice() {
            counters.range_rejections.increment();
            return Ok(Lookup::NotFound);
        }
        if let Some(filter) = &self.filter {
            counters.filter_checks.increment();
            if !filter.may_contain(key) {
                counters.filter_negatives.increment();
                return Ok(Lookup::NotFound);
            }
            counters.filter_positives.increment();
        }

        counters.index_lookups.increment();
        // Last block whose first key is <= key. All versions of a key share a
        // block, so no other block can hold it.
        let after = self
            .index
            .partition_point(|entry| entry.first_key.as_slice() <= key);
        let Some(block) = after.checked_sub(1) else {
            return Ok(Lookup::NotFound);
        };

        counters.block_reads.increment();
        counters
            .block_bytes_read
            .add(u64::from(self.index[block].len));
        // The block is scanned in place: only the value returned is copied out.
        // The whole block is validated before the result is used.
        let raw = self.read_raw(block)?;
        let mut key_present = false;
        let mut found = None;
        self.scan_block(block, &raw, |entry| {
            if found.is_none() && entry.key == key {
                key_present = true;
                if entry.sequence <= read_sequence {
                    found = Some(match entry.value {
                        Some(value) => Lookup::Found(value.to_vec()),
                        None => Lookup::Deleted,
                    });
                }
            }
        })?;
        if let Some(found) = found {
            return Ok(found);
        }
        if self.filter.is_some() && !key_present {
            counters.filter_false_positives.increment();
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

    fn read_raw(&self, block: usize) -> Result<Vec<u8>> {
        let index = &self.index[block];
        read_exact_at(&self.file, &self.path, index.offset, index.len as usize)
    }

    /// A block as owned entries, for iteration.
    fn read_block(&self, block: usize) -> Result<Vec<MemTableEntry>> {
        let raw = self.read_raw(block)?;
        let mut entries = Vec::new();
        self.scan_block(block, &raw, |entry| {
            entries.push(MemTableEntry {
                key: entry.key.to_vec(),
                sequence: entry.sequence,
                entry: match entry.value {
                    Some(value) => Entry::Put(value.to_vec()),
                    None => Entry::Delete,
                },
            });
        })?;
        Ok(entries)
    }

    /// Verify the checksum and structure of a block, passing each entry to
    /// `visit` in order. Whatever was visited must be discarded if this returns
    /// an error.
    fn scan_block<'a>(
        &self,
        block: usize,
        raw: &'a [u8],
        mut visit: impl FnMut(EntryRef<'a>),
    ) -> Result<()> {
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

        let mut previous: Option<(&[u8], u64)> = None;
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
                .ok_or_else(|| corrupt("truncated entry key"))?;
            let value = cur
                .take(value_len)
                .ok_or_else(|| corrupt("truncated entry value"))?;
            let value = match kind {
                KIND_PUT => Some(value),
                KIND_DELETE if value_len == 0 => None,
                _ => return Err(corrupt("invalid entry kind")),
            };
            if sequence < self.props.min_sequence || sequence > self.props.max_sequence {
                return Err(corrupt("entry sequence outside the table's range"));
            }
            match previous {
                None => {
                    if key != self.index[block].first_key.as_slice() {
                        return Err(corrupt("block does not start at its indexed key"));
                    }
                }
                Some((last_key, last_sequence)) => {
                    let ordered = key > last_key || (key == last_key && sequence < last_sequence);
                    if !ordered {
                        return Err(corrupt("entries are out of order"));
                    }
                }
            }
            previous = Some((key, sequence));
            visit(EntryRef {
                key,
                sequence,
                value,
            });
        }
        if cur.remaining() != 0 {
            return Err(corrupt("unexpected bytes after the last entry"));
        }
        Ok(())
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

fn read_exact_at(file: &TableFile, path: &Path, offset: u64, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    file.read_at(offset, &mut buf).map_err(|err| {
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

    /// A lookup validates the whole block, not only the part it needed: damage
    /// after the wanted key, hidden behind a correct checksum, is still reported.
    #[test]
    fn structural_damage_later_in_a_block_fails_the_lookup_of_an_earlier_key() {
        let dir = tempfile::tempdir().unwrap();
        let rows = vec![
            put("a", 1, "1111"),
            put("m", 2, "2222"),
            put("z", 3, "3333"),
        ];
        let path = build(dir.path(), 1, &rows);
        let table = SsTable::open(&path).unwrap();
        let (_, offset, len) = table.index_entries().next().unwrap();
        let (start, end) = (offset as usize, offset as usize + len as usize);
        let original = fs::read(&path).unwrap();
        // The last entry's key, found from the back of the block.
        let z = start
            + original[start..end]
                .iter()
                .rposition(|&b| b == b'z')
                .unwrap();

        // Its key becomes "b" (out of order); its kind byte, 5 bytes before the
        // key, becomes invalid.
        for (what, at, byte) in [("order", z, b'b'), ("kind", z - 5, 9)] {
            let mut damaged = original.clone();
            damaged[at] = byte;
            let crc = crc32c::crc32c(&damaged[start..end - 4]);
            damaged[end - 4..end].copy_from_slice(&crc.to_le_bytes());
            fs::write(&path, damaged).unwrap();
            let table = SsTable::open(&path).unwrap();
            let err = table.get(b"a", u64::MAX).expect_err(what);
            assert!(err.is_corruption(), "{what}: {err}");
            assert!(!err.to_string().contains("checksum"), "{what}: {err}");
        }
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
