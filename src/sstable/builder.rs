//! SSTable writer.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use super::{
    hash_key, put_u16, put_u32, put_u64, BloomFilter, TableOptions, TableProperties, FOOTER_MAGIC,
    FORMAT_V2, HEADER_LEN, HEADER_MAGIC, KIND_DELETE, KIND_PUT,
};
use crate::error::{Error, Result};
use crate::fsutil::{self, parent_dir, sync_dir, tmp_path};
use crate::memtable::Entry;
use crate::record::{MAX_KEY_LEN, MAX_VALUE_LEN};

struct IndexEntry {
    first_key: Vec<u8>,
    offset: u64,
    len: u32,
}

/// Builds one SSTable. Entries must be added in `(key ascending, sequence
/// descending)` order. The table only becomes visible under its final name when
/// [`finish`](Self::finish) succeeds; dropping an unfinished builder deletes the
/// temporary file.
pub struct SsTableBuilder {
    final_path: PathBuf,
    tmp_path: PathBuf,
    writer: Option<BufWriter<File>>,
    offset: u64,
    block: Vec<u8>,
    block_entries: u32,
    block_first_key: Vec<u8>,
    index: Vec<IndexEntry>,
    last: Option<(Vec<u8>, u64)>,
    entry_count: u64,
    min_sequence: u64,
    max_sequence: u64,
    min_key: Vec<u8>,
    published: bool,
    options: TableOptions,
    /// Hash of every distinct key, kept until the key count is known and the
    /// filter can be sized exactly. Empty when no filter is requested.
    key_hashes: Vec<u64>,
}

impl SsTableBuilder {
    /// Start building a table with default [`TableOptions`].
    pub fn create(final_path: &Path) -> Result<Self> {
        Self::create_with(final_path, TableOptions::default())
    }

    /// Start building the table that will be published at `final_path`. Fails if
    /// the temporary file already exists.
    pub fn create_with(final_path: &Path, options: TableOptions) -> Result<Self> {
        options.validate().map_err(Error::InvalidArgument)?;
        let tmp = tmp_path(final_path);
        let mut file_options = OpenOptions::new();
        file_options.write(true).create_new(true);
        let file = fsutil::create_file(&tmp, &file_options)
            .map_err(Error::io("creating SSTable temporary file"))?;
        let mut builder = Self {
            final_path: final_path.to_path_buf(),
            tmp_path: tmp,
            writer: Some(BufWriter::new(file)),
            offset: 0,
            block: Vec::new(),
            block_entries: 0,
            block_first_key: Vec::new(),
            index: Vec::new(),
            last: None,
            entry_count: 0,
            min_sequence: u64::MAX,
            max_sequence: 0,
            min_key: Vec::new(),
            published: false,
            options,
            key_hashes: Vec::new(),
        };

        let mut header = Vec::with_capacity(HEADER_LEN);
        header.extend_from_slice(HEADER_MAGIC);
        put_u16(&mut header, FORMAT_V2);
        put_u16(&mut header, 0);
        let crc = crc32c::crc32c(&header);
        put_u32(&mut header, crc);
        builder.write_raw(&header)?;
        Ok(builder)
    }

    /// Append one version of a key.
    pub fn add(&mut self, key: &[u8], sequence: u64, entry: &Entry) -> Result<()> {
        let (kind, value): (u8, &[u8]) = match entry {
            Entry::Put(value) => (KIND_PUT, value),
            Entry::Delete => (KIND_DELETE, &[]),
        };
        if key.len() > MAX_KEY_LEN || value.len() > MAX_VALUE_LEN {
            return Err(Error::InvalidArgument(
                "key or value exceeds the maximum size".into(),
            ));
        }
        if let Some((last_key, last_sequence)) = &self.last {
            let ordered = key > last_key.as_slice()
                || (key == last_key.as_slice() && sequence < *last_sequence);
            if !ordered {
                return Err(Error::InvalidArgument(
                    "SSTable entries must be strictly ordered by key ascending, sequence descending"
                        .into(),
                ));
            }
        }

        let new_key = self.last.as_ref().is_none_or(|(k, _)| k != key);
        if new_key && self.block.len() >= self.options.block_bytes {
            self.finish_block()?;
        }
        // Once per distinct key, whatever the kind of its versions.
        if new_key && self.options.bloom_false_positive_rate.is_some() {
            self.key_hashes.push(hash_key(key));
        }

        if self.block_entries == 0 {
            self.block_first_key = key.to_vec();
        }
        // key_len and value_len are bounded by the checks above, so they fit u32.
        put_u32(&mut self.block, key.len() as u32);
        put_u64(&mut self.block, sequence);
        self.block.push(kind);
        put_u32(&mut self.block, value.len() as u32);
        self.block.extend_from_slice(key);
        self.block.extend_from_slice(value);
        self.block_entries += 1;

        if self.entry_count == 0 {
            self.min_key = key.to_vec();
        }
        self.entry_count += 1;
        self.min_sequence = self.min_sequence.min(sequence);
        self.max_sequence = self.max_sequence.max(sequence);
        match &mut self.last {
            Some((last_key, last_sequence)) => {
                if last_key.as_slice() != key {
                    last_key.clear();
                    last_key.extend_from_slice(key);
                }
                *last_sequence = sequence;
            }
            None => self.last = Some((key.to_vec(), sequence)),
        }
        Ok(())
    }

    /// Number of entries added so far.
    pub fn entry_count(&self) -> u64 {
        self.entry_count
    }

    /// Complete the table: write meta, index and footer, fsync the file, rename it
    /// into place and fsync the directory. Always fsyncs, regardless of the WAL's
    /// sync policy, because the manifest will rely on the table being intact.
    pub fn finish(mut self) -> Result<TableProperties> {
        if self.entry_count == 0 {
            return Err(Error::InvalidArgument(
                "cannot finish an SSTable with no entries".into(),
            ));
        }
        self.finish_block()?;

        let max_key = self
            .last
            .as_ref()
            .map(|(k, _)| k.clone())
            .unwrap_or_default();

        // The key count is exact here, so the filter is sized for it.
        let filter_offset = self.offset;
        let mut filter_len = 0u32;
        if let Some(rate) = self.options.bloom_false_positive_rate {
            let mut filter = BloomFilter::new(self.key_hashes.len() as u64, rate)?;
            for &hash in &self.key_hashes {
                filter.insert_hash(hash);
            }
            let encoded = filter.encode();
            filter_len = u32::try_from(encoded.len()).map_err(|_| {
                Error::InvalidArgument("Bloom filter is too large for the table format".into())
            })?;
            self.write_raw(&encoded)?;
        }

        let meta_offset = self.offset;
        let mut meta = Vec::new();
        put_u64(&mut meta, self.entry_count);
        put_u64(&mut meta, self.min_sequence);
        put_u64(&mut meta, self.max_sequence);
        put_u32(&mut meta, self.min_key.len() as u32);
        meta.extend_from_slice(&self.min_key);
        put_u32(&mut meta, max_key.len() as u32);
        meta.extend_from_slice(&max_key);
        let crc = crc32c::crc32c(&meta);
        put_u32(&mut meta, crc);
        self.write_raw(&meta)?;

        let index_offset = self.offset;
        let mut index = Vec::new();
        put_u32(&mut index, self.index.len() as u32);
        for entry in &self.index {
            put_u32(&mut index, entry.first_key.len() as u32);
            index.extend_from_slice(&entry.first_key);
            put_u64(&mut index, entry.offset);
            put_u32(&mut index, entry.len);
        }
        let crc = crc32c::crc32c(&index);
        put_u32(&mut index, crc);
        self.write_raw(&index)?;

        let mut footer = Vec::new();
        put_u64(&mut footer, filter_offset);
        put_u32(&mut footer, filter_len);
        put_u64(&mut footer, meta_offset);
        put_u32(&mut footer, meta.len() as u32);
        put_u64(&mut footer, index_offset);
        put_u32(&mut footer, index.len() as u32);
        put_u16(&mut footer, FORMAT_V2);
        put_u16(&mut footer, 0);
        footer.extend_from_slice(FOOTER_MAGIC);
        let crc = crc32c::crc32c(&footer);
        put_u32(&mut footer, crc);
        self.write_raw(&footer)?;

        let mut writer = self
            .writer
            .take()
            .ok_or_else(|| Error::InvalidArgument("SSTable builder already finished".into()))?;
        writer.flush().map_err(Error::io("flushing SSTable"))?;
        fsutil::sync_all(writer.get_ref(), "sst").map_err(Error::io("syncing SSTable"))?;
        drop(writer);

        fsutil::rename(&self.tmp_path, &self.final_path)
            .map_err(Error::io("publishing SSTable"))?;
        self.published = true;
        sync_dir(parent_dir(&self.final_path)).map_err(Error::io("syncing SSTable directory"))?;

        Ok(TableProperties {
            file_size: self.offset,
            entry_count: self.entry_count,
            min_sequence: self.min_sequence,
            max_sequence: self.max_sequence,
            min_key: self.min_key.clone(),
            max_key,
        })
    }

    fn finish_block(&mut self) -> Result<()> {
        if self.block_entries == 0 {
            return Ok(());
        }
        let mut out = Vec::with_capacity(self.block.len() + 8);
        put_u32(&mut out, self.block_entries);
        out.extend_from_slice(&self.block);
        let crc = crc32c::crc32c(&out);
        put_u32(&mut out, crc);

        self.index.push(IndexEntry {
            first_key: std::mem::take(&mut self.block_first_key),
            offset: self.offset,
            len: out.len() as u32,
        });
        self.write_raw(&out)?;
        self.block.clear();
        self.block_entries = 0;
        Ok(())
    }

    fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| Error::InvalidArgument("SSTable builder already finished".into()))?;
        fsutil::write_all(writer, "sst", bytes).map_err(Error::io("writing SSTable"))?;
        self.offset += bytes.len() as u64;
        Ok(())
    }
}

impl Drop for SsTableBuilder {
    fn drop(&mut self) {
        if !self.published {
            self.writer = None;
            // Best effort: a leftover .tmp is also removed at database open.
            let _ = fsutil::remove_file(&self.tmp_path);
        }
    }
}
