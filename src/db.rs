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
//! in its WAL record. Tables cover increasing, non-overlapping ranges ending at or
//! before the manifest's `last_sequence` (with gaps where compaction discarded
//! versions), and WAL records continue from `last_sequence` one by one. Recovery
//! rejects any gap, repeat or reordering in the WAL. A number is only ever reused if the write that was
//! given it did not survive (and so, under `Always`, was never acknowledged).
//!
//! # Concurrency
//!
//! The guarantees and the locking scheme are described in `docs/concurrency.md`.
//! In short:
//!
//! * Any number of threads may read and write one handle.
//! * Writes are serialized. Their WAL order, sequence order and the order in
//!   which they become visible are identical.
//! * A write is visible to every read that starts after it returned; a read
//!   running at the same time sees the state either before or after it. Readers
//!   never see a write that is not yet in the WAL, or a partly installed flush
//!   or compaction.
//! * Reads do not wait for disk writes. Writes do not wait for tables to be
//!   written, except for the backpressure below.
//!
//! # Write path and flush
//!
//! A write takes the writer lock, appends to the WAL and applies the record to
//! the active MemTable. If that fills the MemTable
//! ([`Options::memtable_flush_bytes`]) it **rotates**, still under the lock:
//! a new WAL segment is created and listed in the manifest, and the full MemTable
//! becomes immutable. The lock is then released and the immutable MemTable is
//! **flushed**, by this thread or, with [`Options::background_work`], by a
//! background thread:
//!
//! 1. Write it to `NNNNNN.sst.tmp`, fsync, rename to `NNNNNN.sst`, fsync the
//!    directory. Re-open and validate the published table.
//! 2. Atomically replace `MANIFEST`, adding the table and dropping the WAL
//!    segments it covers. **This is the commit point of the flush.**
//! 3. In one step, readers stop using the MemTable and start using the table.
//! 4. Delete the covered WAL segments (best effort; recovery repeats it).
//!
//! At most [`Options::max_immutable_memtables`] may wait. A writer that finds
//! the queue full flushes the oldest itself before rotating, so memory is bounded
//! and writers slow to the speed of flushing.
//!
//! # Read path
//!
//! Active MemTable, immutable MemTables newest first, then tables newest first. A
//! table is skipped without reading it when the key is outside its key range or
//! its Bloom filter says the key is absent; otherwise its sparse index selects
//! one data block (see [`StrataKV::metrics`]). The first version found wins, and
//! a tombstone ends the search. Only compaction may discard tombstones (below).
//!
//! # Compaction
//!
//! [`StrataKV::compact`] merges one policy-selected run of neighbouring tables,
//! [`StrataKV::compact_all`] merges every table, and
//! [`Options::auto_compaction`] does the former after each flush (on the flushing
//! thread, or on a second background thread). One compaction runs at a time, and
//! reads, writes and flushes continue during it.
//!
//! 1. Merge the inputs, keeping the newest version of each key; write one new
//!    table (fsync, rename, directory fsync).
//! 2. Re-open it and read every block back, checking the entry count and that its
//!    filter accepts every key.
//! 3. Atomically publish a manifest listing the output in the inputs' place.
//!    **Commit point.**
//! 4. Switch readers to the new list. Each input file is deleted once the last
//!    reader holding it has finished.
//!
//! A failure or crash before step 3 leaves the inputs authoritative; the output
//! is an orphan that is removed. After step 3 the inputs are unreferenced and
//! recovery removes any that remain. A tombstone is discarded only when the run
//! includes the oldest table, so that no older value of its key exists anywhere.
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
//! **Commit.** Remove the engine's own leftover temporary files. Rewrite each live segment's valid prefix
//! into a fresh file (write, fsync, rename, directory fsync): bytes that are only
//! in the page cache, for instance after a failed fsync, become durable before
//! new writes are acknowledged on top of them, and the torn tail is dropped.
//! Publish the manifest again, so that the version just read is durable. Only
//! then delete unlisted tables and obsolete segments.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::compaction::{self, CompactionOptions, CompactionReport, MergeStats};

use crate::error::{Error, Result};
use crate::fault;
use crate::fsutil::{self, list_numbered_files, parent_dir};
use crate::manifest::{Manifest, TableRecord, MAX_FILE_NUMBER};
use crate::memtable::{BTreeMemTable, Lookup, MemTable, MemTableEntry};
use crate::metrics::{ReadCounters, ReadMetrics, StorageMetrics};
use crate::options::{Options, SyncPolicy};
use crate::record::Record;
use crate::sstable::{
    sst_path, SsTable, SsTableBuilder, TableMemory, TableOptions, TableProperties,
};
use crate::wal::{list_wal_files, replay, wal_path, WalTail, WalWriter};

const LOCK_FILE: &str = "LOCK";

/// What recovery found when the database was opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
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
    /// Unreferenced table files and leftover temporary files deleted.
    pub orphan_files_removed: usize,
}

/// A table in use. Readers share it through an `Arc`.
struct LiveTable {
    number: u64,
    table: SsTable,
    /// Set once a durable manifest no longer names this table.
    obsolete: AtomicBool,
}

impl LiveTable {
    fn new(number: u64, table: SsTable) -> Arc<Self> {
        Arc::new(Self {
            number,
            table,
            obsolete: AtomicBool::new(false),
        })
    }
}

impl Drop for LiveTable {
    /// Retire the file once nothing can read it any more.
    fn drop(&mut self) {
        if self.obsolete.load(Ordering::Acquire) {
            // Best effort: recovery removes unreferenced tables.
            let _ = fsutil::remove_file(self.table.path());
        }
    }
}

/// An immutable MemTable waiting to be flushed. Its data is also in the WAL.
struct Frozen {
    table: Box<dyn MemTable>,
    /// Sequence of its newest write.
    max_sequence: u64,
    /// Highest WAL segment holding any of its writes.
    covers_wal: u64,
    /// Table number reserved when it was frozen; `0` once taken.
    reserved_table: AtomicU64,
}

/// Everything older than the active MemTable. A `Version` is never modified: a
/// change builds a new one and swaps the `Arc`, so a reader that cloned it keeps
/// a complete, consistent view for as long as it likes.
#[derive(Clone, Default)]
struct Version {
    /// Newest first.
    frozen: Vec<Arc<Frozen>>,
    /// Newest first. Changed only while the manifest lock is held.
    tables: Vec<Arc<LiveTable>>,
}

/// Owned by whoever is writing.
struct WriteState {
    wal: WalWriter<File>,
    /// Number of the segment `wal` appends to.
    wal_number: u64,
    next_sequence: u64,
}

struct ReadState {
    active: Box<dyn MemTable>,
    version: Arc<Version>,
}

/// Requests to, and progress of, the background workers.
#[derive(Default)]
struct Signals {
    flush_requested: bool,
    flush_running: bool,
    compaction_requested: bool,
    compaction_running: bool,
    flush_error: Option<String>,
    compaction_error: Option<String>,
}

#[derive(Clone, Copy)]
enum Job {
    Flush,
    Compaction,
}

/// State shared between the handle and the background workers.
///
/// Lock order, outermost first: `writer`, then `flush_lock` or `compaction_lock`
/// (never both), then `manifest`, then `state`, then `stats`. `signals` is
/// innermost: no other lock is acquired while it is held.
struct Inner {
    /// Serializes writes and MemTable rotation.
    writer: Mutex<WriteState>,
    /// Held by the one thread flushing.
    flush_lock: Mutex<()>,
    /// Held by the one thread compacting.
    compaction_lock: Mutex<()>,
    /// The manifest on disk. Held while publishing a new one.
    manifest: Mutex<Manifest>,
    /// What readers see. Never held across disk I/O.
    state: RwLock<ReadState>,
    stats: Mutex<StorageMetrics>,
    signals: Mutex<Signals>,
    signal: Condvar,

    next_file_number: AtomicU64,
    /// Set when disk state became uncertain; only a reopen can resolve it.
    poisoned: AtomicBool,
    shutting_down: AtomicBool,
    /// Set after a compaction found corruption, to stop retrying automatically.
    compaction_suspended: AtomicBool,

    flush_bytes: usize,
    max_frozen: usize,
    background: bool,
    sync_policy: SyncPolicy,
    table_options: TableOptions,
    auto_compaction: bool,
    compaction: CompactionOptions,
    counters: Arc<ReadCounters>,
    recovery: RecoveryInfo,
    dir: PathBuf,
    // Held for its lifetime: dropping the handle releases the directory lock.
    _lock: File,
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| Error::LockPoisoned)
}

/// An open StrataKV database. It is `Send + Sync`: share it behind an `Arc`.
///
/// See the [module documentation](self) for the concurrency guarantees.
pub struct StrataKV {
    inner: Arc<Inner>,
    workers: Vec<JoinHandle<()>>,
}

impl StrataKV {
    /// Open (or create) the database in `path`, recovering from disk.
    pub fn open(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        options.validate()?;
        let dir = path.as_ref().to_path_buf();
        prepare_directory(&dir, options.create_if_missing)?;
        let lock_file = acquire_lock(&dir)?;

        let counters = Arc::new(ReadCounters::default());
        let recovered = inspect(&dir, &counters)?;
        let committed = commit_recovery(&dir, &recovered, options.sync_policy)?;

        let last_sequence = recovered.last_sequence;
        let next_sequence = last_sequence
            .checked_add(1)
            .ok_or(Error::SequenceExhausted)?;
        let wal_number = committed
            .manifest
            .wal_segments
            .last()
            .copied()
            .unwrap_or_default();
        let inner = Arc::new(Inner {
            writer: Mutex::new(WriteState {
                wal: committed.wal,
                wal_number,
                next_sequence,
            }),
            flush_lock: Mutex::new(()),
            compaction_lock: Mutex::new(()),
            next_file_number: AtomicU64::new(committed.next_file_number),
            manifest: Mutex::new(committed.manifest),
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
                version: Arc::new(Version {
                    frozen: Vec::new(),
                    tables: recovered.tables,
                }),
            }),
            stats: Mutex::new(StorageMetrics::default()),
            signals: Mutex::new(Signals::default()),
            signal: Condvar::new(),
            poisoned: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            compaction_suspended: AtomicBool::new(false),
            flush_bytes: options.memtable_flush_bytes,
            max_frozen: options.max_immutable_memtables,
            background: options.background_work,
            sync_policy: options.sync_policy,
            table_options: options.table_options(),
            auto_compaction: options.auto_compaction,
            compaction: options.compaction,
            counters,
            dir,
            _lock: lock_file,
        });

        // A WAL replayed into a MemTable that is already over the threshold
        // (for example after the threshold was lowered) is flushed right away.
        if inner.active_usage()? >= inner.flush_bytes {
            inner.rotate(&mut *lock(&inner.writer)?)?;
            inner.flush_up_to(u64::MAX)?;
        }

        let mut db = Self {
            inner,
            workers: Vec::new(),
        };
        if db.inner.background {
            // If the second spawn fails, dropping `db` stops the first.
            db.spawn_worker("strata-flush", Job::Flush)?;
            db.spawn_worker("strata-compaction", Job::Compaction)?;
        }
        Ok(db)
    }

    fn spawn_worker(&mut self, name: &str, job: Job) -> Result<()> {
        let inner = Arc::clone(&self.inner);
        let simulator = fault::inherit();
        let worker = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                fault::adopt(simulator);
                inner.work(job);
            })
            .map_err(Error::io("starting a background thread"))?;
        self.workers.push(worker);
        Ok(())
    }

    /// Stop the workers and wait for them.
    fn shut_down(&mut self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        // Taking the lock orders this after any worker's check of the flag, so
        // none can miss the notification.
        drop(self.inner.signals.lock());
        self.inner.signal.notify_all();
        for worker in self.workers.drain(..) {
            // A worker that panicked has poisoned its locks; nothing to add.
            let _ = worker.join();
        }
    }

    /// Store `value` under `key`. Empty keys and values are allowed.
    pub fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        self.inner.write(key, Some(value))
    }

    /// Delete `key` by writing a tombstone. Deleting a missing key succeeds.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        self.inner.write(key, None)
    }

    /// Latest value of `key`, or `None` if it was never written or was deleted.
    ///
    /// Searches the active MemTable, then immutable MemTables and SSTables from
    /// newest to oldest; the first version found wins and a tombstone stops the
    /// search. Never waits for disk writes, flushes or compactions.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }

    /// Write every MemTable to SSTables and retire the WAL segments they covered.
    ///
    /// After `Ok`, everything written before this call lives in durable, fsynced
    /// tables that the manifest references. If there is nothing to write this
    /// only syncs the WAL. The work is done on the calling thread; concurrent
    /// writes continue while tables are being written.
    pub fn flush(&self) -> Result<()> {
        self.inner.flush()
    }

    /// Merge one run of tables chosen by [`CompactionOptions::pick`], or do
    /// nothing and return `None` if the policy finds none. MemTables are not
    /// involved. Reads and writes continue; only one compaction runs at a time.
    ///
    /// On error no data is lost. If publishing the manifest failed, the handle
    /// rejects further writes until reopened.
    pub fn compact(&self) -> Result<Option<CompactionReport>> {
        let policy = self.inner.compaction;
        self.inner.compact(|sizes| policy.pick(sizes))
    }

    /// Merge **all** tables present when it starts into at most one, discarding
    /// every superseded version and every tombstone among them. Returns `None` if
    /// there are no tables. The cost is proportional to the size of those tables;
    /// MemTables are not flushed.
    pub fn compact_all(&self) -> Result<Option<CompactionReport>> {
        self.inner
            .compact(|sizes| (!sizes.is_empty()).then_some(0..sizes.len()))
    }

    /// Block until the background workers have no requested or running work.
    /// Returns at once without [`Options::background_work`]. Check
    /// [`background_error`](Self::background_error) afterwards.
    pub fn wait_for_background(&self) -> Result<()> {
        let mut signals = lock(&self.inner.signals)?;
        while !self.workers.is_empty()
            && (signals.flush_requested
                || signals.flush_running
                || signals.compaction_requested
                || signals.compaction_running)
        {
            signals = self
                .inner
                .signal
                .wait(signals)
                .map_err(|_| Error::LockPoisoned)?;
        }
        Ok(())
    }

    /// Why the most recent background flush or compaction failed; cleared once an
    /// operation of that kind succeeds on any thread. Failed background work loses
    /// no data.
    pub fn background_error(&self) -> Result<Option<String>> {
        let signals = lock(&self.inner.signals)?;
        Ok(signals
            .flush_error
            .clone()
            .or_else(|| signals.compaction_error.clone()))
    }

    /// File sizes of the live tables, oldest first.
    pub fn table_sizes(&self) -> Result<Vec<u64>> {
        Ok(self
            .inner
            .version()?
            .tables
            .iter()
            .rev()
            .map(|live| live.table.properties().file_size)
            .collect())
    }

    /// Bytes written since this handle was opened.
    pub fn storage_metrics(&self) -> Result<StorageMetrics> {
        Ok(*lock(&self.inner.stats)?)
    }

    /// Stop background work, sync the WAL and close the database, releasing the
    /// directory lock.
    ///
    /// A flush or compaction in progress is finished or abandoned first; pending
    /// ones are not started. `close` does **not** flush MemTables to tables; the
    /// WAL already makes them recoverable. Dropping the handle does the same
    /// without the sync, so call `close` when using [`SyncPolicy::Never`].
    ///
    /// Taking `self` means no other operation can be running: with an
    /// `Arc<StrataKV>`, unwrap the last reference first.
    pub fn close(mut self) -> Result<()> {
        self.shut_down();
        let mut writer = lock(&self.inner.writer)?;
        if self.inner.is_poisoned() {
            return Err(Error::WalPoisoned);
        }
        writer.wal.sync()
    }

    /// What recovery did when this handle was opened.
    pub fn recovery_info(&self) -> RecoveryInfo {
        self.inner.recovery
    }

    /// Sequence number of the most recent write, or `None` for an empty database.
    /// Waits for a write in progress.
    pub fn last_sequence(&self) -> Result<Option<u64>> {
        let writer = lock(&self.inner.writer)?;
        Ok(writer.next_sequence.checked_sub(1).filter(|&s| s > 0))
    }

    /// Number of live SSTables.
    pub fn table_count(&self) -> Result<usize> {
        Ok(self.inner.version()?.tables.len())
    }

    /// Number of immutable MemTables waiting to be flushed.
    pub fn immutable_count(&self) -> Result<usize> {
        Ok(self.inner.version()?.frozen.len())
    }

    /// Read-path counters accumulated since this handle was opened.
    pub fn metrics(&self) -> ReadMetrics {
        self.inner.counters.snapshot()
    }

    /// Memory held by the sparse indexes and Bloom filters of all live tables.
    pub fn table_memory(&self) -> Result<TableMemory> {
        let mut total = TableMemory::default();
        for live in &self.inner.version()?.tables {
            let memory = live.table.memory();
            total.index_bytes += memory.index_bytes;
            total.filter_bytes += memory.filter_bytes;
        }
        Ok(total)
    }

    /// Approximate memory use of the active MemTable in bytes.
    pub fn approximate_memory_usage(&self) -> Result<usize> {
        self.inner.active_usage()
    }

    /// Ordered copy of every version in the **active MemTable** (key ascending,
    /// sequence descending). Immutable MemTables and tables are not included.
    pub fn snapshot(&self) -> Result<Vec<MemTableEntry>> {
        let state = self.inner.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state.active.snapshot())
    }

    /// The database directory.
    pub fn path(&self) -> &Path {
        &self.inner.dir
    }
}

impl Drop for StrataKV {
    fn drop(&mut self) {
        self.shut_down();
    }
}

impl Inner {
    fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::SeqCst)
    }

    fn poison(&self) {
        self.poisoned.store(true, Ordering::SeqCst);
    }

    fn ensure_usable(&self) -> Result<()> {
        if self.is_poisoned() {
            return Err(Error::WalPoisoned);
        }
        Ok(())
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    fn version(&self) -> Result<Arc<Version>> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(Arc::clone(&state.version))
    }

    fn active_usage(&self) -> Result<usize> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state.active.approximate_memory_usage())
    }

    fn active_is_empty(&self) -> Result<bool> {
        let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
        Ok(state.active.is_empty())
    }

    /// Publish a new view to readers in one step.
    fn update(&self, change: impl FnOnce(&mut Box<dyn MemTable>, &mut Version)) -> Result<()> {
        let previous = {
            let mut state = self.state.write().map_err(|_| Error::LockPoisoned)?;
            let mut next = Version::clone(&state.version);
            change(&mut state.active, &mut next);
            std::mem::replace(&mut state.version, Arc::new(next))
        };
        // Released outside the lock: this may free MemTables or delete files.
        drop(previous);
        Ok(())
    }

    /// Replace the manifest on disk and in memory. The caller holds its lock.
    ///
    /// Every manifest this writes lists the segment currently being appended to
    /// (rotation, which changes that segment, holds the writer lock), so writes
    /// running concurrently are safe whichever version survives a failure.
    fn publish(
        &self,
        current: &mut Manifest,
        mut next: Manifest,
        point: &'static str,
    ) -> Result<()> {
        next.next_file_number = self.next_file_number.load(Ordering::SeqCst);
        if let Err(err) = next
            .store(&self.dir)
            .and_then(|()| fsutil::crash_point(point))
        {
            // Which version is on disk is unknown. Publish nothing more.
            self.poison();
            return Err(err);
        }
        lock(&self.stats)?.manifest_bytes += next.encode().len() as u64;
        *current = next;
        Ok(())
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.counters.gets.increment();
        // The active MemTable lookup and the version are captured under one lock
        // acquisition, so together they are a consistent view of the database.
        let version = {
            let state = self.state.read().map_err(|_| Error::LockPoisoned)?;
            match state.active.get(key, u64::MAX) {
                Lookup::Found(value) => return Ok(Some(value)),
                Lookup::Deleted => return Ok(None),
                Lookup::NotFound => {}
            }
            Arc::clone(&state.version)
        };
        for frozen in &version.frozen {
            match frozen.table.get(key, u64::MAX) {
                Lookup::Found(value) => return Ok(Some(value)),
                Lookup::Deleted => return Ok(None),
                Lookup::NotFound => {}
            }
        }
        for live in &version.tables {
            match live.table.get(key, u64::MAX)? {
                Lookup::Found(value) => return Ok(Some(value)),
                Lookup::Deleted => return Ok(None),
                Lookup::NotFound => {}
            }
        }
        Ok(None)
    }

    fn write(&self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        // One writer at a time: sequence assignment, WAL append and MemTable
        // insert happen under this lock, so WAL order, sequence order and the
        // order in which writes become visible are the same.
        let mut writer = lock(&self.writer)?;
        self.ensure_usable()?;

        let sequence = writer.next_sequence;
        if sequence == u64::MAX {
            return Err(Error::SequenceExhausted);
        }
        let record = match value {
            Some(value) => Record::put(sequence, key, value),
            None => Record::delete(sequence, key),
        };

        // Commit point: once this returns Ok the write is durable per policy.
        // Until then it is invisible to readers.
        let before = writer.wal.len();
        if let Err(err) = writer.wal.append(&record) {
            if writer.wal.is_poisoned() {
                self.poison();
            }
            return Err(err);
        }
        writer.next_sequence = sequence + 1;
        {
            let mut stats = lock(&self.stats)?;
            stats.wal_bytes += writer.wal.len() - before;
            stats.user_bytes += (key.len() + value.map_or(0, <[u8]>::len)) as u64;
        }
        if let Err(err) = fsutil::crash_point("wal:appended") {
            // Logged but not applied: memory no longer matches the log.
            self.poison();
            return Err(err);
        }

        let usage = {
            let mut state = self.state.write().map_err(|_| Error::LockPoisoned)?;
            apply(state.active.as_mut(), &record);
            state.active.approximate_memory_usage()
        };
        if usage < self.flush_bytes {
            return Ok(());
        }

        self.rotate(&mut writer)
            .map_err(|err| Error::FlushFailed(Box::new(err)))?;
        // Let other writers proceed while the table is written.
        drop(writer);
        if self.background {
            self.request(Job::Flush)
        } else {
            self.flush_up_to(sequence)
                .map_err(|err| Error::FlushFailed(Box::new(err)))?;
            self.compact_after_flush()
        }
    }

    fn flush(&self) -> Result<()> {
        let target = {
            let mut writer = lock(&self.writer)?;
            self.ensure_usable()?;
            if self.active_is_empty()? {
                if self.version()?.frozen.is_empty() {
                    return writer.wal.sync();
                }
            } else {
                self.rotate(&mut writer)?;
            }
            writer.next_sequence - 1
        };
        self.flush_up_to(target)?;
        if self.background {
            if self.auto_compaction {
                self.request(Job::Compaction)?;
            }
            Ok(())
        } else {
            self.compact_after_flush()
        }
    }

    /// Freeze the active MemTable and start a new WAL segment. The caller holds
    /// the writer lock.
    fn rotate(&self, writer: &mut WriteState) -> Result<()> {
        self.ensure_usable()?;
        if self.active_is_empty()? {
            return Ok(());
        }
        // Backpressure: with the queue full, help flush before adding to it.
        // Other writers wait behind the writer lock meanwhile.
        while self.version()?.frozen.len() >= self.max_frozen {
            let _flushing = lock(&self.flush_lock)?;
            if self.version()?.frozen.len() >= self.max_frozen {
                self.flush_oldest()?;
            }
        }
        // Only the last segment may end in a torn record, so this one must be
        // complete on disk before another follows it.
        if self.sync_policy == SyncPolicy::Never {
            if let Err(err) = writer.wal.sync() {
                self.poison();
                return Err(err);
            }
        }

        let table_number = self.next_file_number.fetch_add(2, Ordering::SeqCst);
        let wal_number = table_number + 1;
        let path = wal_path(&self.dir, wal_number);
        let wal = match WalWriter::create(&path, self.sync_policy) {
            Ok(wal) => wal,
            Err(err) => {
                let _ = fsutil::remove_file(&path);
                return Err(err);
            }
        };
        // The segment must be listed before anything is written to it.
        {
            let mut manifest = lock(&self.manifest)?;
            self.ensure_usable()?;
            let mut next = manifest.clone();
            next.wal_segments.push(wal_number);
            self.publish(&mut manifest, next, "wal:rotated")?;
        }

        let max_sequence = writer.next_sequence - 1;
        let covers_wal = writer.wal_number;
        self.update(|active, version| {
            let table = std::mem::replace(active, Box::new(BTreeMemTable::new()));
            version.frozen.insert(
                0,
                Arc::new(Frozen {
                    table,
                    max_sequence,
                    covers_wal,
                    reserved_table: AtomicU64::new(table_number),
                }),
            );
        })?;
        writer.wal = wal;
        writer.wal_number = wal_number;
        Ok(())
    }

    /// Flush every immutable MemTable whose writes are all `<= sequence`.
    fn flush_up_to(&self, sequence: u64) -> Result<()> {
        loop {
            let _flushing = lock(&self.flush_lock)?;
            let due = self
                .version()?
                .frozen
                .last()
                .is_some_and(|oldest| oldest.max_sequence <= sequence);
            if !due {
                return Ok(());
            }
            self.flush_oldest()?;
        }
    }

    /// Write the oldest immutable MemTable to a table. Returns `false` if there
    /// is none. The caller holds `flush_lock`.
    fn flush_oldest(&self) -> Result<bool> {
        let version = self.version()?;
        let Some(frozen) = version.frozen.last().cloned() else {
            return Ok(false);
        };
        drop(version);
        self.ensure_usable()?;

        let mut table_number = frozen.reserved_table.swap(0, Ordering::SeqCst);
        if table_number == 0 {
            table_number = self.next_file_number.fetch_add(1, Ordering::SeqCst);
        }
        let table_path = sst_path(&self.dir, table_number);

        // No lock readers or writers need is held while the table is written.
        let built = (|| -> Result<SsTable> {
            let mut builder = SsTableBuilder::create_with(&table_path, self.table_options)?;
            // Streamed from the MemTable, which stays readable meanwhile.
            frozen
                .table
                .for_each(&mut |key, sequence, entry| builder.add(key, sequence, entry))?;
            builder.finish()?;
            fsutil::crash_point("sst:finalized")?;
            SsTable::open_with_counters(&table_path, Arc::clone(&self.counters))
        })();
        let table = match built {
            Ok(table) => table,
            Err(err) => {
                // Nothing references it.
                let _ = fsutil::remove_file(&table_path);
                return Err(err);
            }
        };

        let record = table_record(table_number, table.properties());
        let file_size = record.file_size;
        {
            let mut manifest = lock(&self.manifest)?;
            if let Err(err) = self.ensure_usable() {
                let _ = fsutil::remove_file(&table_path);
                return Err(err);
            }
            let mut next = manifest.clone();
            next.tables.push(record);
            next.last_sequence = frozen.max_sequence;
            next.wal_segments.retain(|&n| n > frozen.covers_wal);
            // Commit point of the flush.
            self.publish(&mut manifest, next, "manifest:published")?;
            // Readers switch from the MemTable to the table in one step.
            self.update(|_, version| {
                version.frozen.pop();
                version
                    .tables
                    .insert(0, LiveTable::new(table_number, table));
            })?;
        }
        {
            let mut stats = lock(&self.stats)?;
            stats.flushes += 1;
            stats.flush_bytes += file_size;
        }
        // Whoever flushed, an earlier background failure is resolved.
        lock(&self.signals)?.flush_error = None;

        // Best effort: if it fails, recovery deletes them on the next open.
        fsutil::crash_point("wal:before-retire")?;
        self.retire_wals_through(frozen.covers_wal);
        Ok(true)
    }

    fn retire_wals_through(&self, number: u64) {
        let Ok(files) = list_wal_files(&self.dir) else {
            return;
        };
        for (n, file) in files {
            if n <= number {
                let _ = fsutil::remove_file(&file);
            }
        }
        let _ = fsutil::sync_dir(&self.dir);
    }

    /// Run the automatic policy until it finds nothing, if enabled.
    fn compact_after_flush(&self) -> Result<()> {
        let policy = self.compaction;
        // Terminates: every compaction reduces the number of tables.
        while self.auto_compaction
            && !self.compaction_suspended.load(Ordering::SeqCst)
            && !self.is_shutting_down()
        {
            match self.compact(|sizes| policy.pick(sizes)) {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(err) => {
                    if err.is_corruption() {
                        self.compaction_suspended.store(true, Ordering::SeqCst);
                    }
                    return Err(Error::CompactionFailed(Box::new(err)));
                }
            }
        }
        Ok(())
    }

    /// Compact the run `select` returns, given table sizes oldest first.
    fn compact(
        &self,
        select: impl FnOnce(&[u64]) -> Option<Range<usize>>,
    ) -> Result<Option<CompactionReport>> {
        let _compacting = lock(&self.compaction_lock)?;
        self.ensure_usable()?;
        // Choose under the manifest lock. Afterwards flushes may append newer
        // tables, but only this thread removes any, so the run stays intact.
        let (run, inputs, input_bytes) = {
            let manifest = lock(&self.manifest)?;
            let sizes: Vec<u64> = manifest.tables.iter().map(|t| t.file_size).collect();
            let Some(run) = select(&sizes) else {
                return Ok(None);
            };
            // Oldest first, like the manifest.
            let inputs: Vec<Arc<LiveTable>> = self
                .version()?
                .tables
                .iter()
                .rev()
                .skip(run.start)
                .take(run.len())
                .cloned()
                .collect();
            let input_bytes: u64 = sizes[run.clone()].iter().sum();
            (run, inputs, input_bytes)
        };
        let started = Instant::now();
        // With the oldest table among the inputs, nothing older than them exists:
        // newer tables and MemTables only hold newer sequences.
        let drop_tombstones = run.start == 0;

        let number = self.next_file_number.fetch_add(1, Ordering::SeqCst);
        let path = sst_path(&self.dir, number);
        // The merge itself holds no lock that readers or writers need.
        let (output, stats) = match self.write_compaction(&path, &inputs, drop_tombstones) {
            Ok(written) => written,
            Err(err) => {
                // Nothing references the output.
                if path.exists() {
                    let _ = fsutil::remove_file(&path);
                }
                return Err(err);
            }
        };
        let record = output
            .as_ref()
            .map(|table| table_record(number, table.properties()));
        let output_bytes = record.as_ref().map_or(0, |r| r.file_size);
        let output_tables = usize::from(output.is_some());

        let peak_table_bytes = {
            let mut manifest = lock(&self.manifest)?;
            if let Err(err) = self.ensure_usable() {
                if output.is_some() {
                    let _ = fsutil::remove_file(&path);
                }
                return Err(err);
            }
            let in_place = manifest.tables.get(run.clone()).is_some_and(|tables| {
                tables
                    .iter()
                    .map(|t| t.number)
                    .eq(inputs.iter().map(|i| i.number))
            });
            if !in_place {
                return Err(Error::InvalidArgument(
                    "compaction inputs changed while they were being merged".into(),
                ));
            }
            let peak = manifest.tables.iter().map(|t| t.file_size).sum::<u64>() + output_bytes;
            let mut next = manifest.clone();
            next.tables.splice(run.clone(), record);
            // Commit point of the compaction.
            self.publish(&mut manifest, next, "compaction:published")?;
            self.update(|_, version| {
                let tables = &mut version.tables;
                // The read list is newest first.
                let newest_first = tables.len() - run.end..tables.len() - run.start;
                tables.splice(
                    newest_first,
                    output.map(|table| LiveTable::new(number, table)),
                );
            })?;
            peak
        };

        // Retire the inputs. A reader still using one keeps it alive; the last
        // to let go deletes the file.
        fsutil::crash_point("compaction:before-retire")?;
        for input in &inputs {
            input.obsolete.store(true, Ordering::Release);
        }
        drop(inputs);
        let _ = fsutil::sync_dir(&self.dir);

        lock(&self.signals)?.compaction_error = None;

        let duration = started.elapsed();
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        {
            let mut storage = lock(&self.stats)?;
            storage.compactions += 1;
            storage.compaction_input_bytes += input_bytes;
            storage.compaction_output_bytes += output_bytes;
            storage.compaction_micros = storage.compaction_micros.saturating_add(micros);
            storage.longest_compaction_micros = storage.longest_compaction_micros.max(micros);
            storage.largest_compaction_output_bytes =
                storage.largest_compaction_output_bytes.max(output_bytes);
        }

        Ok(Some(CompactionReport {
            input_tables: run.len(),
            output_tables,
            input_bytes,
            output_bytes,
            entries_read: stats.entries_read,
            entries_written: stats.entries_written,
            shadowed_versions_dropped: stats.shadowed_versions_dropped,
            tombstones_dropped: stats.tombstones_dropped,
            tombstones_retained: stats.tombstones_retained,
            peak_table_bytes,
            duration,
        }))
    }

    /// Merge `inputs` into a published, verified table at `path`, or into no table
    /// if nothing survives. Abandons the work if the database is closing.
    fn write_compaction(
        &self,
        path: &Path,
        inputs: &[Arc<LiveTable>],
        drop_tombstones: bool,
    ) -> Result<(Option<SsTable>, MergeStats)> {
        let keep_going = || {
            if self.is_shutting_down() {
                Err(Error::ShuttingDown)
            } else {
                Ok(())
            }
        };
        let tables: Vec<&SsTable> = inputs.iter().map(|live| &live.table).collect();
        // Created on the first surviving entry: an empty table is not valid.
        let mut builder: Option<SsTableBuilder> = None;
        let stats = compaction::merge(&tables, drop_tombstones, |entry| {
            keep_going()?;
            let builder = match &mut builder {
                Some(builder) => builder,
                empty => empty.insert(SsTableBuilder::create_with(path, self.table_options)?),
            };
            builder.add(&entry.key, entry.sequence, &entry.entry)
        })?;
        let Some(builder) = builder else {
            return Ok((None, stats));
        };
        builder.finish()?;
        fsutil::crash_point("compaction:output-finalized")?;

        // The inputs will be deleted, so check the replacement completely first.
        let output = SsTable::open_with_counters(path, Arc::clone(&self.counters))?;
        let mut count = 0u64;
        for entry in output.iter() {
            keep_going()?;
            let entry = entry?;
            if output
                .filter()
                .is_some_and(|filter| !filter.may_contain(&entry.key))
            {
                return Err(Error::corruption(
                    path,
                    0,
                    "new table's filter rejects one of its keys",
                ));
            }
            count += 1;
        }
        if count != stats.entries_written {
            return Err(Error::corruption(
                path,
                0,
                "new table does not hold every merged entry",
            ));
        }
        Ok((Some(output), stats))
    }

    /// Ask a background worker to run.
    fn request(&self, job: Job) -> Result<()> {
        {
            let mut signals = lock(&self.signals)?;
            match job {
                Job::Flush => signals.flush_requested = true,
                Job::Compaction => signals.compaction_requested = true,
            }
        }
        self.signal.notify_all();
        Ok(())
    }

    /// Body of a background worker. Ends at shutdown, or if a lock is poisoned.
    fn work(&self, job: Job) {
        loop {
            {
                let Ok(mut signals) = self.signals.lock() else {
                    return;
                };
                loop {
                    if self.is_shutting_down() {
                        return;
                    }
                    let (requested, running) = match job {
                        Job::Flush => {
                            let s = &mut *signals;
                            (&mut s.flush_requested, &mut s.flush_running)
                        }
                        Job::Compaction => {
                            let s = &mut *signals;
                            (&mut s.compaction_requested, &mut s.compaction_running)
                        }
                    };
                    if *requested {
                        *requested = false;
                        *running = true;
                        break;
                    }
                    let Ok(woken) = self.signal.wait(signals) else {
                        return;
                    };
                    signals = woken;
                }
            }

            // A failure is recorded and retried at the next request, not in a
            // loop: the data stays safe in the WAL and the existing tables.
            let suspended = self.compaction_suspended.load(Ordering::SeqCst);
            let result = match job {
                Job::Flush => self.flush_pending(),
                Job::Compaction => self.compact_after_flush(),
            };
            let error = match result {
                Err(err) if !self.is_shutting_down() => Some(err.to_string()),
                _ => None,
            };
            {
                let Ok(mut signals) = self.signals.lock() else {
                    return;
                };
                match job {
                    Job::Flush => {
                        signals.flush_running = false;
                        signals.flush_error = error;
                    }
                    Job::Compaction => {
                        signals.compaction_running = false;
                        // A suspended run did nothing, so it resolves nothing.
                        if !suspended {
                            signals.compaction_error = error;
                        }
                    }
                }
            }
            self.signal.notify_all();
        }
    }

    /// The flush worker's job: empty the queue.
    fn flush_pending(&self) -> Result<()> {
        while !self.is_shutting_down() {
            let flushed = {
                let _flushing = lock(&self.flush_lock)?;
                self.flush_oldest()?
            };
            if !flushed {
                break;
            }
            if self.auto_compaction {
                self.request(Job::Compaction)?;
            }
        }
        Ok(())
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
    tables: Vec<Arc<LiveTable>>,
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
fn inspect(dir: &Path, counters: &Arc<ReadCounters>) -> Result<Recovered> {
    let wal_files = list_wal_files(dir)?;
    let sst_files = list_numbered_files(dir, "sst")?;

    // Never reuse a number that is already on disk.
    let highest_on_disk = wal_files.iter().chain(&sst_files).map(|(n, _)| *n).max();
    if let Some(number) = highest_on_disk.filter(|&n| n >= MAX_FILE_NUMBER) {
        return Err(Error::corruption(
            dir,
            0,
            format!("a file is numbered {number}, which is out of range"),
        ));
    }
    let after_disk = highest_on_disk.map_or(1, |n| n + 1);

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
        let table = SsTable::open_with_counters(&path, Arc::clone(counters))?;
        if table_record(record.number, table.properties()) != *record {
            return Err(Error::corruption(
                path,
                0,
                "table does not match its manifest record",
            ));
        }
        tables.push(LiveTable::new(record.number, table));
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
    manifest: Manifest,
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
        manifest,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_compacted_table_lives_until_its_last_reader_lets_go() {
        let dir = tempfile::tempdir().unwrap();
        let db = StrataKV::open(dir.path(), Options::default()).unwrap();
        db.put(b"k", b"old").unwrap();
        db.flush().unwrap();
        db.put(b"k", b"new").unwrap();
        db.flush().unwrap();

        // What a reader in the middle of `get` holds.
        let reader = db.inner.state.read().unwrap().version.tables.clone();
        let paths: Vec<PathBuf> = reader
            .iter()
            .map(|t| t.table.path().to_path_buf())
            .collect();
        db.compact_all().unwrap().unwrap();

        assert!(paths.iter().all(|p| p.exists()), "still in use");
        assert_eq!(
            reader[0].table.get(b"k", u64::MAX).unwrap(),
            Lookup::Found(b"new".to_vec())
        );
        assert_eq!(db.get(b"k").unwrap(), Some(b"new".to_vec()));

        let mut reader = reader;
        reader.truncate(1);
        assert!(paths[0].exists() && !paths[1].exists(), "released one");
        drop(reader);
        assert!(paths.iter().all(|p| !p.exists()));
        assert_eq!(db.get(b"k").unwrap(), Some(b"new".to_vec()));
    }

    /// Run `work` on another thread and fail if it does not finish: used to show
    /// that it needs none of the locks the caller is holding.
    fn completes(what: &str, work: impl FnOnce() + Send) {
        std::thread::scope(|scope| {
            let (done, finished) = std::sync::mpsc::channel();
            scope.spawn(move || {
                work();
                let _ = done.send(());
            });
            if finished.recv_timeout(Duration::from_secs(20)).is_err() {
                eprintln!("{what} blocked on a lock it must not need");
                std::process::abort();
            }
        });
    }

    fn background(max_immutable_memtables: usize) -> Options {
        Options {
            memtable_flush_bytes: 1,
            background_work: true,
            max_immutable_memtables,
            ..Options::default()
        }
    }

    fn with_two_tables(options: Options) -> (tempfile::TempDir, StrataKV) {
        let dir = tempfile::tempdir().unwrap();
        let db = StrataKV::open(dir.path(), options).unwrap();
        for key in [b"a", b"b"] {
            db.put(key, b"1").unwrap();
            db.flush().unwrap();
        }
        db.wait_for_background().unwrap();
        (dir, db)
    }

    #[test]
    fn reads_need_neither_the_writer_nor_the_disk_side_locks() {
        let (_dir, db) = with_two_tables(Options::default());
        db.put(b"memory", b"1").unwrap();
        let inner = &db.inner;
        let _writer = inner.writer.lock().unwrap();
        let _flush = inner.flush_lock.lock().unwrap();
        let _compaction = inner.compaction_lock.lock().unwrap();
        let _manifest = inner.manifest.lock().unwrap();
        let _stats = inner.stats.lock().unwrap();
        let _signals = inner.signals.lock().unwrap();
        completes("a read", || {
            for key in [&b"a"[..], b"memory", b"absent"] {
                db.get(key).unwrap();
            }
            db.table_count().unwrap();
            db.table_sizes().unwrap();
            db.metrics();
        });
    }

    #[test]
    fn writes_continue_while_a_flush_is_in_progress() {
        let (_dir, db) = with_two_tables(background(16));
        let flushing = db.inner.flush_lock.lock().unwrap();
        completes("writes during a flush", || {
            for i in 0..10u8 {
                db.put(&[i], b"v").unwrap();
                assert_eq!(db.get(&[i]).unwrap(), Some(b"v".to_vec()));
            }
        });
        assert_eq!(db.immutable_count().unwrap(), 10);
        drop(flushing);
        db.flush().unwrap();
        assert_eq!(db.immutable_count().unwrap(), 0);
    }

    #[test]
    fn writes_and_flushes_continue_while_a_compaction_is_in_progress() {
        let (_dir, db) = with_two_tables(Options::default());
        let _compacting = db.inner.compaction_lock.lock().unwrap();
        completes("a write and a flush during a compaction", || {
            db.put(b"c", b"1").unwrap();
            db.flush().unwrap();
            db.put(b"d", b"1").unwrap();
        });
        assert_eq!(db.table_count().unwrap(), 3);
    }

    #[test]
    fn a_compaction_needs_neither_the_writer_nor_the_flush_lock() {
        let (_dir, db) = with_two_tables(Options::default());
        let _writer = db.inner.writer.lock().unwrap();
        let _flush = db.inner.flush_lock.lock().unwrap();
        completes("a compaction", || {
            db.compact_all().unwrap().unwrap();
        });
        assert_eq!(db.table_count().unwrap(), 1);
    }

    #[test]
    fn a_full_flush_queue_makes_the_writer_wait() {
        let (_dir, db) = with_two_tables(background(1));
        let flushing = db.inner.flush_lock.lock().unwrap();
        db.put(b"first", b"v").unwrap(); // fills the queue
        std::thread::scope(|scope| {
            let (done, finished) = std::sync::mpsc::channel();
            let db = &db;
            scope.spawn(move || {
                db.put(b"second", b"v").unwrap();
                done.send(()).unwrap();
            });
            // It must not get through while nothing can be flushed...
            assert!(finished.recv_timeout(Duration::from_millis(200)).is_err());
            assert_eq!(db.immutable_count().unwrap(), 1, "the queue is bounded");
            // ...and its record is already readable, being committed.
            assert_eq!(db.get(b"second").unwrap(), Some(b"v".to_vec()));
            drop(flushing);
            finished.recv_timeout(Duration::from_secs(20)).unwrap();
        });
    }

    #[test]
    fn closing_the_database_never_deletes_live_tables() {
        let dir = tempfile::tempdir().unwrap();
        let db = StrataKV::open(dir.path(), Options::default()).unwrap();
        db.put(b"k", b"v").unwrap();
        db.flush().unwrap();
        let path = db.inner.state.read().unwrap().version.tables[0]
            .table
            .path()
            .to_path_buf();
        drop(db);
        assert!(path.exists());
    }
}
