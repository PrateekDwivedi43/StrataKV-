//! The database: WAL + MemTable, with recovery on open.
//!
//! # Durability guarantees (Phase 1)
//!
//! * `put`/`delete` return `Ok` only after the WAL record was written, and, under
//!   [`SyncPolicy::Always`] (the default), after `fdatasync` succeeded. That `Ok`
//!   is the commit point: after a crash the operation is recovered. If the call
//!   returns an error the operation may or may not be recovered after a restart
//!   (e.g. the write reached disk but the sync reported failure) and the handle
//!   rejects further writes until reopened.
//! * Under [`SyncPolicy::Never`] an `Ok` only means the OS accepted the bytes:
//!   the write survives a process crash but may be lost in an OS crash or power
//!   failure. [`StrataKV::flush`] and [`StrataKV::close`] force a sync.
//! * All data lives in the WAL and the MemTable. There are no SSTables yet, so
//!   the whole WAL is replayed on every open and memory use is bounded by
//!   [`Options::max_memtable_bytes`].
//! * Creating the WAL file is made durable with a directory sync on Unix only.
//!
//! # Recovery policy
//!
//! On open every `NNNNNN.wal` file is replayed in numeric order. An incomplete
//! final record (or zero-filled tail) of the **last** WAL is a torn write that was
//! never acknowledged under `Always`; it is truncated away. Any other defect,
//! including an incomplete record in an earlier file, a failed checksum anywhere,
//! or a non-increasing sequence number, aborts the open with
//! [`Error::Corruption`]. Nothing is skipped silently.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use crate::error::{Error, Result};
use crate::fsutil::{parent_dir, sync_dir};
use crate::memtable::{estimated_entry_size, BTreeMemTable, Lookup, MemTable, MemTableEntry};
use crate::options::Options;
use crate::record::Record;
use crate::wal::{list_wal_files, replay, truncate_to, wal_path, WalTail, WalWriter};

const LOCK_FILE: &str = "LOCK";

/// What recovery found when the database was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryInfo {
    /// WAL files replayed.
    pub wal_files: usize,
    /// Records applied to the MemTable.
    pub records_replayed: u64,
    /// Bytes cut from the end of the last WAL (0 if it ended cleanly).
    pub torn_tail_bytes_discarded: u64,
    /// Highest sequence number recovered, if any.
    pub last_sequence: Option<u64>,
}

struct WriteState {
    wal: WalWriter<File>,
    next_sequence: u64,
}

/// An open StrataKV database. Thread-safe: share it behind an `Arc`.
pub struct StrataKV {
    writer: Mutex<WriteState>,
    memtable: RwLock<Box<dyn MemTable>>,
    max_memtable_bytes: usize,
    recovery: RecoveryInfo,
    dir: PathBuf,
    // Held for its lifetime: dropping the handle releases the directory lock.
    _lock: File,
}

impl StrataKV {
    /// Open (or create) the database in `path`, recovering from its WAL.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let dir = path.as_ref().to_path_buf();

        if dir.exists() {
            if !dir.is_dir() {
                return Err(Error::InvalidConfig(format!(
                    "{} exists but is not a directory",
                    dir.display()
                )));
            }
        } else if options.create_if_missing {
            fs::create_dir_all(&dir).map_err(Error::io("creating database directory"))?;
            sync_dir(parent_dir(&dir)).map_err(Error::io("syncing parent directory"))?;
        } else {
            return Err(Error::InvalidConfig(format!(
                "database directory {} does not exist and create_if_missing is false",
                dir.display()
            )));
        }

        let lock = acquire_lock(&dir)?;

        let mut memtable: Box<dyn MemTable> = Box::new(BTreeMemTable::new());
        let wal_files = list_wal_files(&dir)?;
        let mut last_sequence: Option<u64> = None;
        let mut records_replayed = 0u64;
        let mut torn_bytes = 0u64;

        for (index, (_, wal_file)) in wal_files.iter().enumerate() {
            let is_last = index + 1 == wal_files.len();
            let outcome = replay(wal_file, last_sequence, is_last)?;
            for record in &outcome.records {
                apply(memtable.as_mut(), record);
            }
            records_replayed += outcome.records.len() as u64;
            if outcome.last_sequence.is_some() {
                last_sequence = outcome.last_sequence;
            }
            if let WalTail::Torn { discarded_bytes } = outcome.tail {
                truncate_to(wal_file, outcome.valid_len)?;
                torn_bytes = discarded_bytes;
            }
        }

        let wal = match wal_files.last() {
            Some((_, wal_file)) => WalWriter::open_append(wal_file, options.sync_policy)?,
            None => WalWriter::create(&wal_path(&dir, 1), options.sync_policy)?,
        };

        let next_sequence = match last_sequence {
            Some(last) => last.checked_add(1).ok_or(Error::SequenceExhausted)?,
            None => 1,
        };

        Ok(Self {
            writer: Mutex::new(WriteState { wal, next_sequence }),
            memtable: RwLock::new(memtable),
            max_memtable_bytes: options.max_memtable_bytes,
            recovery: RecoveryInfo {
                wal_files: wal_files.len(),
                records_replayed,
                torn_tail_bytes_discarded: torn_bytes,
                last_sequence,
            },
            dir,
            _lock: lock,
        })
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
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let memtable = self.memtable.read().map_err(|_| Error::LockPoisoned)?;
        Ok(match memtable.get(key, u64::MAX) {
            Lookup::Found(value) => Some(value),
            Lookup::Deleted | Lookup::NotFound => None,
        })
    }

    /// Force every write acknowledged so far to stable storage, whatever the
    /// [`SyncPolicy`](crate::SyncPolicy).
    ///
    /// Without SSTables there is nothing to flush *from* the MemTable: data
    /// already lives durably in the WAL, and the MemTable is rebuilt from it on
    /// open. So `flush` is exactly "sync the WAL". It does not shrink the WAL or
    /// the MemTable and does not create any table files.
    pub fn flush(&self) -> Result<()> {
        let mut state = self.writer.lock().map_err(|_| Error::LockPoisoned)?;
        state.wal.sync()
    }

    /// Sync the WAL and close the database, releasing the directory lock.
    /// Dropping the handle also releases the lock but does not sync, so call
    /// `close` when using [`SyncPolicy::Never`](crate::SyncPolicy::Never).
    pub fn close(self) -> Result<()> {
        self.flush()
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

    /// Approximate MemTable memory use in bytes.
    pub fn approximate_memory_usage(&self) -> Result<usize> {
        let memtable = self.memtable.read().map_err(|_| Error::LockPoisoned)?;
        Ok(memtable.approximate_memory_usage())
    }

    /// Ordered copy of every stored version (key ascending, sequence descending).
    pub fn snapshot(&self) -> Result<Vec<MemTableEntry>> {
        let memtable = self.memtable.read().map_err(|_| Error::LockPoisoned)?;
        Ok(memtable.snapshot())
    }

    /// The database directory.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    fn write(&self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        // One writer at a time: sequence assignment, WAL append and MemTable
        // insert happen under this lock, so WAL order equals sequence order.
        let mut state = self.writer.lock().map_err(|_| Error::LockPoisoned)?;

        let sequence = state.next_sequence;
        if sequence == u64::MAX {
            return Err(Error::SequenceExhausted);
        }

        let value_len = value.map_or(0, <[u8]>::len);
        {
            let memtable = self.memtable.read().map_err(|_| Error::LockPoisoned)?;
            let projected = memtable
                .approximate_memory_usage()
                .saturating_add(estimated_entry_size(key.len(), value_len));
            if projected > self.max_memtable_bytes {
                return Err(Error::MemTableFull {
                    limit: self.max_memtable_bytes,
                });
            }
        }

        let record = match value {
            Some(value) => Record::put(sequence, key, value),
            None => Record::delete(sequence, key),
        };

        // Commit point: once this returns Ok the write is durable per policy.
        state.wal.append(&record)?;
        state.next_sequence = sequence + 1;

        let mut memtable = self.memtable.write().map_err(|_| Error::LockPoisoned)?;
        apply(memtable.as_mut(), &record);
        Ok(())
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
