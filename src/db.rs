//! The database: WAL + MemTable + SSTables, with crash recovery.
//!
//! The recovery invariants, the tests that check them, and the filesystem
//! assumptions behind them are listed in `docs/recovery.md`.
//!
//! # Durability guarantees
//!
//! * `put`/`delete` return `Ok` only after the WAL record was written, and, under
//!   [`SyncPolicy::Always`] (the default), after `fdatasync` succeeded. That `Ok`
//!   is the commit point: after a crash the operation is recovered. If the call
//!   returns an error the operation may or may not be recovered after a restart
//!   (e.g. the write reached disk but the sync reported failure) and the handle
//!   rejects further writes until reopened. [`Error::FlushFailed`] is the
//!   exception: it means the write **was** committed and only the automatic flush
//!   that followed failed.
//! * Under [`SyncPolicy::Never`] an `Ok` only means the OS accepted the bytes:
//!   the write survives a process crash but may be lost in an OS crash or power
//!   failure. [`StrataKV::flush`] and [`StrataKV::close`] force a sync.
//! * SSTables and the manifest are **always** fsynced, whatever the policy.
//! * Creating, renaming and removing files is made durable with a directory sync
//!   on Unix only.
//!
//! # Sequence numbers
//!
//! Every write gets the next integer, assigned under the writer lock and stored
//! in its WAL record. The history on disk is gapless: tables cover increasing,
//! non-overlapping ranges ending at or before the manifest's `last_sequence`, and
//! WAL records continue from there one by one. Recovery rejects any gap, repeat or
//! reordering in the WAL. A number is only ever reused if the write that was
//! given it did not survive (and so, under `Always`, was never acknowledged).
//!
//! # Write path and flush
//!
//! A write takes the writer lock, appends to the WAL, applies the record to the
//! active MemTable, and, if the MemTable has reached
//! [`Options::memtable_flush_bytes`], flushes it before releasing the lock:
//!
//! 1. Snapshot the MemTable (it cannot change: writers hold the lock).
//! 2. Write the snapshot to `NNNNNN.sst.tmp`, fsync, rename to `NNNNNN.sst`,
//!    fsync the directory. Re-open and validate the published table.
//! 3. Create the next WAL segment (fsynced, directory fsynced).
//! 4. Atomically replace `MANIFEST`, listing the new table and the new segment.
//!    **This is the commit point of the flush.**
//! 5. Switch appends to the new segment; under the state write lock, add the table
//!    to the read path and swap in an empty MemTable.
//! 6. Delete older WAL segments (best effort; recovery repeats it).
//!
//! Writers wait during a flush; readers continue and see either the MemTable or
//! the finished table.
//!
//! # Read path
//!
//! Active MemTable first, then tables from newest to oldest. The first version
//! found wins, and a tombstone ends the search. Tombstones are written to tables
//! like any other version and are never discarded.
//!
//! # Recovery
//!
//! Recovery has two stages, so that an open that fails validation destroys
//! nothing.
//!
//! **Inspect (reads only).** Load the manifest (a directory without one is adopted
//! only if it has no tables). Open every listed table and compare it with its
//! manifest record. Every listed WAL segment must exist; an unlisted segment must
//! be older than the listed ones (already flushed) or empty (left by an
//! interrupted flush). Replay the listed segments in order. An incomplete final
//! record, or zero-filled tail, of the **last** segment is a torn write. Any
//! other defect aborts with [`Error::Corruption`].
//!
//! **Commit.** Remove `*.tmp` files. Rewrite each live segment's valid prefix
//! into a fresh file (write, fsync, rename, directory fsync): bytes that are only
//! in the page cache, for instance after a failed fsync, become durable before
//! new writes are acknowledged on top of them, and the torn tail is dropped.
//! Publish the manifest again, so that the version just read is durable. Only
//! then delete unlisted tables and obsolete segments.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::error::{Error, Result};
use crate::fsutil::{self, list_numbered_files, parent_dir};
use crate::manifest::{Manifest, TableRecord};
use crate::memtable::{BTreeMemTable, Lookup, MemTable, MemTableEntry};
use crate::options::{Options, SyncPolicy};
use crate::record::Record;
use crate::sstable::{sst_path, SsTable, SsTableBuilder, TableProperties};
use crate::wal::{list_wal_files, replay, wal_path, WalTail, WalWriter};

const LOCK_FILE: &str = "LOCK";

/// What recovery found when the database was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryInfo {
    /// Active WAL segments replayed.
    pub wal_files: usize,
    /// Records applied to the MemTable.
    pub records_replayed: u64,
    /// Bytes cut from the end of the last WAL (0 if it ended cleanly).
    pub torn_tail_bytes_discarded: u64,
    /// Highest sequence number recovered (tables and WAL), if any.
    pub last_sequence: Option<u64>,
    /// SSTables opened from the manifest.
    pub tables_loaded: usize,
    /// Unlisted WAL segments (already flushed, or empty) that were deleted.
    pub obsolete_wal_files_removed: usize,
    /// Unreferenced table files and `*.tmp` files deleted.
    pub orphan_files_removed: usize,
}

#[derive(Clone)]
struct LiveTable {
    number: u64,
    table: Arc<SsTable>,
}

struct WriteState {
    wal: WalWriter<File>,
    next_sequence: u64,
    next_file_number: u64,
    /// Set when disk state became uncertain; only a reopen can resolve it.
    poisoned: bool,
}

struct ReadState {
    active: Box<dyn MemTable>,
    /// Newest first.
    tables: Vec<LiveTable>,
}

/// An open StrataKV database. Thread-safe: share it behind an `Arc`.
pub struct StrataKV {
    /// Lock order: `writer` before `state`.
    writer: Mutex<WriteState>,
    state: RwLock<ReadState>,
    flush_bytes: usize,
    sync_policy: SyncPolicy,
    recovery: RecoveryInfo,
    dir: PathBuf,
    // Held for its lifetime: dropping the handle releases the directory lock.
    _lock: File,
}

impl StrataKV {
    /// Open (or create) the database in `path`, recovering from disk.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let dir = path.as_ref().to_path_buf();
        prepare_directory(&dir, options.create_if_missing)?;
        let lock = acquire_lock(&dir)?;

        let recovered = inspect(&dir)?;
        let committed = commit_recovery(&dir, &recovered, options.sync_policy)?;

        let last_sequence = recovered.last_sequence;
        let next_sequence = last_sequence
            .checked_add(1)
            .ok_or(Error::SequenceExhausted)?;
        let db = Self {
            writer: Mutex::new(WriteState {
                wal: committed.wal,
                next_sequence,
                next_file_number: committed.next_file_number,
                poisoned: false,
            }),
            recovery: RecoveryInfo {
                wal_files: recovered.segments.len(),
                records_replayed: recovered.records_replayed,
                torn_tail_bytes_discarded: recovered.torn_bytes,
                last_sequence: (last_sequence > 0).then_some(last_sequence),
                tables_loaded: recovered.tables.len(),
                obsolete_wal_files_removed: recovered.stale_wals.len(),
                orphan_files_removed: committed.tmp_files_removed + recovered.orphan_tables.len(),
            },
            state: RwLock::new(ReadState {
                active: recovered.memtable,
                tables: recovered.tables,
            }),
            flush_bytes: options.memtable_flush_bytes,
            sync_policy: options.sync_policy,
            dir,
            _lock: lock,
        };

        // A WAL replayed into a MemTable that is already over the threshold
        // (for example after the threshold was lowered) is flushed right away.
        {
            let mut state = db.writer.lock().map_err(|_| Error::LockPoisoned)?;
            if db.active_usage()? >= db.flush_bytes {
                db.flush_locked(&mut state)?;
            }
        }
        Ok(db)
    }

    /// Store `value` under `key`. Empty keys and values are allowed.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.write(key, Some(value))
    }

    /// Delete `key` by writing a tombstone. Deleting a missing key succeeds.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        self.write(key, None)
    }

    /// Latest value of `key`, or `None` if it was never written or was deleted.
    ///
    /// Searches the active MemTable, then SSTables newest to oldest; the first
    /// version found wins and a tombstone stops the search.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // The MemTable lookup and the table list are captured under one lock
        // acquisition, so they form a consistent view even if a flush completes
        // right afterwards.
        let tables = {
            let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
            match state.active.get(key, u64::MAX) {
                Lookup::Found(value) => return Ok(Some(value)),
                Lookup::Deleted => return Ok(None),
                Lookup::NotFound => {}
            }
            state.tables.clone()
        };
        for live in &tables {
            match live.table.get(key, u64::MAX)? {
                Lookup::Found(value) => return Ok(Some(value)),
                Lookup::Deleted => return Ok(None),
                Lookup::NotFound => {}
            }
        }
        Ok(None)
    }

    /// Write the active MemTable to a new SSTable and retire the WAL it covered.
    ///
    /// After `Ok`, everything written so far lives in a durable, fsynced table
    /// that the manifest references, and the old WAL files are gone (or will be
    /// removed on the next open). If the MemTable is empty there is nothing to
    /// write and this only syncs the WAL.
    pub fn flush(&self) -> Result<()> {
        let mut state = self.writer.lock().map_err(|_| Error::LockPoisoned)?;
        if state.poisoned {
            return Err(Error::WalPoisoned);
        }
        if self.active_is_empty()? {
            state.wal.sync()
        } else {
            self.flush_locked(&mut state)
        }
    }

    /// Sync the WAL and close the database, releasing the directory lock.
    ///
    /// `close` does **not** flush the MemTable to a table; the WAL already makes
    /// it recoverable. Dropping the handle also releases the lock but does not
    /// sync, so call `close` when using [`SyncPolicy::Never`].
    pub fn close(self) -> Result<()> {
        let mut state = self.writer.lock().map_err(|_| Error::LockPoisoned)?;
        if state.poisoned {
            return Err(Error::WalPoisoned);
        }
        state.wal.sync()
    }

    /// What recovery did when this handle was opened.
    pub fn recovery_info(&self) -> RecoveryInfo {
        self.recovery
    }

    /// Sequence number of the most recent write, or `None` for an empty database.
    pub fn last_sequence(&self) -> Result<Option<u64>> {
        let state = self.writer.lock().map_err(|_| Error::LockPoisoned)?;
        Ok(state.next_sequence.checked_sub(1).filter(|&s| s > 0))
    }

    /// Number of live SSTables.
    pub fn table_count(&self) -> Result<usize> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state.tables.len())
    }

    /// Approximate memory use of the active MemTable in bytes.
    pub fn approximate_memory_usage(&self) -> Result<usize> {
        self.active_usage()
    }

    /// Ordered copy of every version in the **active MemTable** (key ascending,
    /// sequence descending). Data already flushed to tables is not included.
    pub fn snapshot(&self) -> Result<Vec<MemTableEntry>> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state.active.snapshot())
    }

    /// The database directory.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    fn active_usage(&self) -> Result<usize> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state.active.approximate_memory_usage())
    }

    fn active_is_empty(&self) -> Result<bool> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state.active.is_empty())
    }

    fn write(&self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        // One writer at a time: sequence assignment, WAL append, MemTable insert
        // and any flush happen under this lock, so WAL order equals sequence
        // order and no write can fall between a flush snapshot and the swap.
        let mut state = self.writer.lock().map_err(|_| Error::LockPoisoned)?;
        if state.poisoned {
            return Err(Error::WalPoisoned);
        }

        let sequence = state.next_sequence;
        if sequence == u64::MAX {
            return Err(Error::SequenceExhausted);
        }
        let record = match value {
            Some(value) => Record::put(sequence, key, value),
            None => Record::delete(sequence, key),
        };

        // Commit point: once this returns Ok the write is durable per policy.
        state.wal.append(&record)?;
        state.next_sequence = sequence + 1;
        if let Err(err) = fsutil::crash_point("wal:appended") {
            // Logged but not applied: memory no longer matches the log.
            state.poisoned = true;
            return Err(err);
        }

        let usage = {
            let mut read_state = self.state.write().map_err(|_| Error::LockPoisoned)?;
            apply(read_state.active.as_mut(), &record);
            read_state.active.approximate_memory_usage()
        };

        if usage >= self.flush_bytes {
            self.flush_locked(&mut state)
                .map_err(|err| Error::FlushFailed(Box::new(err)))?;
        }
        Ok(())
    }

    /// Flush the active MemTable. The caller holds the writer lock.
    fn flush_locked(&self, state: &mut WriteState) -> Result<()> {
        // A flush installs a new WAL writer, so it must also refuse when the
        // current writer failed: otherwise it would silently lift the poisoning.
        if state.poisoned || state.wal.is_poisoned() {
            return Err(Error::WalPoisoned);
        }
        let (snapshot, current_tables) = {
            let read_state = self.state.read().map_err(|_| Error::LockPoisoned)?;
            if read_state.active.is_empty() {
                return Ok(());
            }
            (read_state.active.snapshot(), read_state.tables.clone())
        };
        // The MemTable is non-empty, so at least one sequence has been assigned.
        let last_sequence = state.next_sequence - 1;

        let table_number = state.next_file_number;
        let new_wal_number = table_number + 1;
        state.next_file_number += 2;
        let table_path = sst_path(&self.dir, table_number);
        let new_wal_path = wal_path(&self.dir, new_wal_number);

        // Steps 2 and 3. Nothing here is referenced by the manifest yet, so on
        // failure the files are orphans and can simply be deleted.
        let built = (|| -> Result<(SsTable, WalWriter<File>)> {
            let mut builder = SsTableBuilder::create(&table_path)?;
            for entry in &snapshot {
                builder.add(&entry.key, entry.sequence, &entry.entry)?;
            }
            builder.finish()?;
            fsutil::crash_point("sst:finalized")?;
            let table = SsTable::open(&table_path)?;
            let wal = WalWriter::create(&new_wal_path, self.sync_policy)?;
            Ok((table, wal))
        })();
        let (table, new_wal) = match built {
            Ok(parts) => parts,
            Err(err) => {
                let _ = fsutil::remove_file(&table_path);
                let _ = fsutil::remove_file(&new_wal_path);
                return Err(err);
            }
        };

        // Step 4: publish. Oldest first in the manifest.
        let mut records: Vec<TableRecord> = current_tables
            .iter()
            .rev()
            .map(|live| table_record(live.number, live.table.properties()))
            .collect();
        records.push(table_record(table_number, table.properties()));
        let manifest = Manifest {
            next_file_number: state.next_file_number,
            last_sequence,
            wal_segments: vec![new_wal_number],
            tables: records,
        };
        // Until the new view is fully installed, a failure leaves disk and memory
        // possibly disagreeing: the manifest may already ignore the old segment,
        // so appending to it would lose data. Poison first, clear on success.
        state.poisoned = true;
        manifest.store(&self.dir)?;
        fsutil::crash_point("manifest:published")?;

        // Step 5.
        state.wal = new_wal;
        {
            let mut read_state = self.state.write().map_err(|_| Error::LockPoisoned)?;
            read_state.tables.insert(
                0,
                LiveTable {
                    number: table_number,
                    table: Arc::new(table),
                },
            );
            read_state.active = Box::new(BTreeMemTable::new());
        }
        state.poisoned = false;

        // Step 6: best effort. If it fails, recovery deletes them on next open.
        fsutil::crash_point("wal:before-retire")?;
        self.retire_wals_before(new_wal_number);
        Ok(())
    }

    fn retire_wals_before(&self, number: u64) {
        let Ok(files) = list_wal_files(&self.dir) else {
            return;
        };
        for (n, file) in files {
            if n < number {
                let _ = fsutil::remove_file(&file);
            }
        }
        let _ = fsutil::sync_dir(&self.dir);
    }
}

/// Create the database directory if allowed, and make its name durable.
fn prepare_directory(dir: &Path, create_if_missing: bool) -> Result<()> {
    if dir.exists() && !dir.is_dir() {
        return Err(Error::InvalidConfig(format!(
            "{} exists but is not a directory",
            dir.display()
        )));
    }
    if !dir.exists() && !create_if_missing {
        return Err(Error::InvalidConfig(format!(
            "database directory {} does not exist and create_if_missing is false",
            dir.display()
        )));
    }
    // Deepest first.
    let missing: Vec<&Path> = dir
        .ancestors()
        .take_while(|p| !p.as_os_str().is_empty() && !p.exists())
        .collect();
    if missing.is_empty() {
        // An earlier open may have crashed between creating the directory and
        // syncing its parent, so do it every time.
        fsutil::sync_dir(parent_dir(dir)).map_err(Error::io("syncing parent directory"))?;
    } else {
        fsutil::create_dir_all(dir).map_err(Error::io("creating database directory"))?;
        for created in missing.iter().rev() {
            fsutil::sync_dir(parent_dir(created)).map_err(Error::io("syncing parent directory"))?;
        }
    }
    Ok(())
}

/// A live WAL segment and how much of it is valid.
struct Segment {
    number: u64,
    path: PathBuf,
    valid_len: u64,
}

/// Everything recovery learned without changing any file.
struct Recovered {
    manifest: Manifest,
    /// Newest first.
    tables: Vec<LiveTable>,
    memtable: Box<dyn MemTable>,
    segments: Vec<Segment>,
    orphan_tables: Vec<PathBuf>,
    stale_wals: Vec<PathBuf>,
    next_file_number: u64,
    last_sequence: u64,
    records_replayed: u64,
    torn_bytes: u64,
}

/// Recovery stage 1: read and validate. Must not modify anything.
fn inspect(dir: &Path) -> Result<Recovered> {
    let wal_files = list_wal_files(dir)?;
    let sst_files = list_numbered_files(dir, "sst")?;

    // Never reuse a number that is already on disk.
    let highest_on_disk = wal_files.iter().chain(&sst_files).map(|(n, _)| *n).max();
    let after_disk = highest_on_disk.map_or(1, |n| n.saturating_add(1));

    let manifest = match Manifest::load(dir)? {
        Some(manifest) => manifest,
        None => {
            if !sst_files.is_empty() {
                return Err(Error::corruption(
                    Manifest::path(dir),
                    0,
                    "MANIFEST is missing but table files exist",
                ));
            }
            // A new database, or one that crashed before its first manifest.
            let mut manifest = Manifest::empty(after_disk);
            manifest.wal_segments = wal_files.iter().map(|(n, _)| *n).collect();
            manifest
        }
    };
    let next_file_number = manifest.next_file_number.max(after_disk);

    // Tables.
    let mut tables = Vec::new();
    for record in &manifest.tables {
        let path = sst_path(dir, record.number);
        if !path.exists() {
            return Err(Error::corruption(
                path,
                0,
                "table listed in the manifest is missing",
            ));
        }
        let table = SsTable::open(&path)?;
        if table_record(record.number, table.properties()) != *record {
            return Err(Error::corruption(
                path,
                0,
                "table does not match its manifest record",
            ));
        }
        tables.push(LiveTable {
            number: record.number,
            table: Arc::new(table),
        });
    }
    tables.reverse();

    let listed: HashSet<u64> = manifest.tables.iter().map(|t| t.number).collect();
    let orphan_tables = sst_files
        .into_iter()
        .filter(|(number, _)| !listed.contains(number))
        .map(|(_, path)| path)
        .collect();

    // WAL segments: every listed one must exist.
    let mut on_disk: BTreeMap<u64, PathBuf> = wal_files.into_iter().collect();
    let mut listed_wals = Vec::new();
    for &number in &manifest.wal_segments {
        let path = on_disk.remove(&number).ok_or_else(|| {
            Error::corruption(wal_path(dir, number), 0, "active WAL segment is missing")
        })?;
        listed_wals.push((number, path));
    }
    // Whatever is left is unlisted.
    let oldest_listed = manifest.wal_segments.first().copied();
    let mut stale_wals = Vec::new();
    for (number, path) in on_disk {
        let already_flushed = oldest_listed.is_some_and(|oldest| number < oldest);
        if !already_flushed {
            let len = fs::metadata(&path)
                .map_err(Error::io("reading WAL length"))?
                .len();
            if len != 0 {
                return Err(Error::corruption(
                    path,
                    0,
                    "WAL segment holds data but the manifest does not list it",
                ));
            }
        }
        stale_wals.push(path);
    }

    // Replay.
    let mut memtable: Box<dyn MemTable> = Box::new(BTreeMemTable::new());
    let mut last_sequence = manifest.last_sequence;
    let mut records_replayed = 0u64;
    let mut torn_bytes = 0u64;
    let segment_count = listed_wals.len();
    let mut segments = Vec::new();
    for (index, (number, path)) in listed_wals.into_iter().enumerate() {
        let is_last = index + 1 == segment_count;
        let outcome = replay(&path, Some(last_sequence), is_last)?;
        let mut offset = 0u64;
        for record in &outcome.records {
            if Some(record.sequence) != last_sequence.checked_add(1) {
                return Err(Error::corruption(
                    path,
                    offset,
                    format!(
                        "sequence gap: {} follows {last_sequence}; records are missing",
                        record.sequence
                    ),
                ));
            }
            last_sequence = record.sequence;
            offset += record.encode()?.len() as u64;
            apply(memtable.as_mut(), record);
        }
        records_replayed += outcome.records.len() as u64;
        if let WalTail::Torn { discarded_bytes } = outcome.tail {
            torn_bytes = discarded_bytes;
        }
        segments.push(Segment {
            number,
            path,
            valid_len: outcome.valid_len,
        });
    }

    Ok(Recovered {
        manifest,
        tables,
        memtable,
        segments,
        orphan_tables,
        stale_wals,
        next_file_number,
        last_sequence,
        records_replayed,
        torn_bytes,
    })
}

/// What recovery stage 2 produced.
struct Committed {
    wal: WalWriter<File>,
    next_file_number: u64,
    tmp_files_removed: usize,
}

/// Recovery stage 2: make the recovered state durable, then clean up. Safe to
/// interrupt at any point and repeat.
fn commit_recovery(dir: &Path, recovered: &Recovered, policy: SyncPolicy) -> Result<Committed> {
    let tmp_files_removed = fsutil::remove_tmp_files(dir)?;

    // Rewrite instead of truncating or re-syncing in place: after a failed fsync
    // the cached bytes may never be written back, and another fsync on the same
    // file would report success without persisting them.
    for segment in &recovered.segments {
        let mut bytes = fs::read(&segment.path).map_err(Error::io("reading WAL"))?;
        bytes.truncate(segment.valid_len as usize);
        fsutil::atomic_write(&segment.path, &bytes)?;
    }

    let mut next_file_number = recovered.next_file_number;
    let mut wal_segments: Vec<u64> = recovered.segments.iter().map(|s| s.number).collect();
    let active = match wal_segments.last() {
        Some(&number) => number,
        None => {
            let number = next_file_number;
            next_file_number += 1;
            WalWriter::create(&wal_path(dir, number), policy)?;
            wal_segments.push(number);
            number
        }
    };

    let manifest = Manifest {
        next_file_number,
        wal_segments,
        ..recovered.manifest.clone()
    };
    manifest.store(dir)?;

    // Only now is it safe to delete what the manifest does not name.
    for path in recovered.orphan_tables.iter().chain(&recovered.stale_wals) {
        fsutil::remove_file(path).map_err(Error::io("removing unreferenced file"))?;
    }
    if !recovered.orphan_tables.is_empty() || !recovered.stale_wals.is_empty() {
        fsutil::sync_dir(dir).map_err(Error::io("syncing database directory"))?;
    }

    Ok(Committed {
        wal: WalWriter::open_append(&wal_path(dir, active), policy)?,
        next_file_number,
        tmp_files_removed,
    })
}

fn table_record(number: u64, props: &TableProperties) -> TableRecord {
    TableRecord {
        number,
        level: 0,
        file_size: props.file_size,
        entry_count: props.entry_count,
        min_sequence: props.min_sequence,
        max_sequence: props.max_sequence,
        min_key: props.min_key.clone(),
        max_key: props.max_key.clone(),
    }
}

fn apply(memtable: &mut dyn MemTable, record: &Record) {
    // `decode` guarantees Put carries a value and Delete does not.
    match record.value.as_deref() {
        Some(value) => memtable.put(record.sequence, &record.key, value),
        None => memtable.delete(record.sequence, &record.key),
    }
}

fn acquire_lock(dir: &Path) -> Result<File> {
    // The lock file carries no data, so it is outside the durability protocol.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK_FILE))
        .map_err(Error::io("opening lock file"))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(Error::Locked(dir.to_path_buf())),
        Err(TryLockError::Error(source)) => Err(Error::Io {
            context: "locking database directory",
            source,
        }),
    }
}
