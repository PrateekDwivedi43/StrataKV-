//! Many threads on one database: visibility, ordering, flush and compaction
//! running underneath, shutdown, and background failures.
//!
//! Every test runs under a watchdog, so a deadlock fails the run instead of
//! hanging it. Set `STRATA_STRESS` to a number above 1 to multiply the work, and
//! `STRATA_WATCHDOG_SECONDS` to allow more time on slow (instrumented) builds.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::Duration;

use strata_kv::manifest::Manifest;
use strata_kv::sstable::{sst_path, SsTable};
use strata_kv::wal::{replay, wal_path};
use strata_kv::{CompactionOptions, Error, Options, StrataKV, SyncPolicy};

fn setting(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn stress() -> u64 {
    setting("STRATA_STRESS").unwrap_or(1)
}

/// Abort the process if `test` does not finish in time.
fn watchdog(name: &str, test: impl FnOnce()) {
    let (done, finished) = mpsc::channel::<()>();
    let name = name.to_string();
    let limit =
        Duration::from_secs(setting("STRATA_WATCHDOG_SECONDS").unwrap_or(120 * stress()));
    let guard = thread::spawn(move || {
        if finished.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
            eprintln!("{name}: no progress within {limit:?}; possible deadlock");
            std::process::abort();
        }
    });
    test();
    drop(done);
    guard.join().unwrap();
}

#[derive(Debug, Clone, Copy)]
struct Mode {
    background: bool,
    auto_compaction: bool,
}

const MODES: [Mode; 4] = [
    Mode {
        background: false,
        auto_compaction: false,
    },
    Mode {
        background: false,
        auto_compaction: true,
    },
    Mode {
        background: true,
        auto_compaction: false,
    },
    Mode {
        background: true,
        auto_compaction: true,
    },
];

/// Small MemTables, so that rotation, flush and compaction happen constantly.
fn options(mode: Mode, flush_bytes: usize, queue: usize) -> Options {
    Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: flush_bytes,
        max_immutable_memtables: queue,
        background_work: mode.background,
        auto_compaction: mode.auto_compaction,
        compaction: CompactionOptions {
            min_tables: 3,
            max_tables_per_compaction: 5,
            size_ratio: 2.0,
            small_table_bytes: 16 * 1024,
            max_tables: 6,
        },
        ..Options::default()
    }
}

fn open(dir: &Path, mode: Mode, flush_bytes: usize) -> Arc<StrataKV> {
    Arc::new(StrataKV::open(dir, options(mode, flush_bytes, 2)).unwrap())
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn key(i: u64) -> Vec<u8> {
    format!("key{i:06}").into_bytes()
}

fn value(writer: u64, i: u64) -> Vec<u8> {
    format!("{writer}:{i}:{}", "x".repeat(40)).into_bytes()
}

fn join_all(handles: Vec<thread::JoinHandle<()>>) {
    for handle in handles {
        handle.join().expect("a worker thread panicked");
    }
}

/// Every `(sequence, key, value)` still stored, in sequence order. Only
/// complete without compaction, which discards superseded versions.
fn stored_history(dir: &Path) -> Vec<(u64, Vec<u8>, Option<Vec<u8>>)> {
    let manifest = Manifest::load(dir).unwrap().unwrap();
    let mut history = Vec::new();
    for table in &manifest.tables {
        let table = SsTable::open(&sst_path(dir, table.number)).unwrap();
        for entry in table.iter().map(Result::unwrap) {
            let value = match entry.entry {
                strata_kv::memtable::Entry::Put(v) => Some(v),
                strata_kv::memtable::Entry::Delete => None,
            };
            history.push((entry.sequence, entry.key, value));
        }
    }
    for &segment in &manifest.wal_segments {
        for record in replay(&wal_path(dir, segment), None, true).unwrap().records {
            history.push((record.sequence, record.key, record.value));
        }
    }
    history.sort();
    history
}

// ------------------------------------------------------------------- readers

#[test]
fn many_readers_see_stable_data_in_every_layer() {
    watchdog("readers", || {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), MODES[0], 4096);
        for i in 0..2000 {
            db.put(&key(i), &value(0, i)).unwrap();
        }
        for i in 0..2000 {
            if i % 5 == 0 {
                db.delete(&key(i)).unwrap();
            }
        }
        assert!(db.table_count().unwrap() > 10);
        assert!(
            db.approximate_memory_usage().unwrap() > 0,
            "memory layer too"
        );

        let readers = (0..16)
            .map(|t| {
                let db = Arc::clone(&db);
                thread::spawn(move || {
                    let mut rng = Rng::new(t);
                    for _ in 0..3000 * stress() {
                        let i = rng.below(2200);
                        let expected = (i < 2000 && !i.is_multiple_of(5)).then(|| value(0, i));
                        assert_eq!(db.get(&key(i)).unwrap(), expected, "key {i}");
                    }
                })
            })
            .collect();
        join_all(readers);
        assert_eq!(db.metrics().gets, 16 * 3000 * stress());
    });
}

// ------------------------------------------------------------------- writers

#[test]
fn concurrent_writers_get_unique_gapless_sequences_and_keep_their_own_order() {
    const WRITERS: u64 = 8;
    let per_writer = 600 * stress();
    watchdog("writers", || {
        for background in [false, true] {
            let mode = Mode {
                background,
                auto_compaction: false,
            };
            let dir = tempfile::tempdir().unwrap();
            let db = open(dir.path(), mode, 4096);
            let start = Arc::new(Barrier::new(WRITERS as usize));
            let writers = (0..WRITERS)
                .map(|w| {
                    let (db, start) = (Arc::clone(&db), Arc::clone(&start));
                    thread::spawn(move || {
                        start.wait();
                        for i in 0..per_writer {
                            // A few keys shared by everyone, to force conflicts.
                            db.put(&key(i % 7), &value(w, i)).unwrap();
                        }
                    })
                })
                .collect();
            join_all(writers);
            db.wait_for_background().unwrap();
            assert_eq!(db.background_error().unwrap(), None);
            let total = WRITERS * per_writer;
            assert_eq!(db.last_sequence().unwrap(), Some(total));
            let current: Vec<_> = (0..7).map(|k| db.get(&key(k)).unwrap()).collect();
            drop(db);

            let history = stored_history(dir.path());
            // Unique and gapless.
            let sequences: Vec<u64> = history.iter().map(|h| h.0).collect();
            assert_eq!(sequences, (1..=total).collect::<Vec<_>>());
            // Each writer's writes are ordered as it issued them.
            let mut next = [0u64; WRITERS as usize];
            let mut newest = BTreeMap::new();
            for (_, k, v) in &history {
                let text = String::from_utf8(v.clone().unwrap()).unwrap();
                let mut parts = text.split(':');
                let w: usize = parts.next().unwrap().parse().unwrap();
                let i: u64 = parts.next().unwrap().parse().unwrap();
                assert_eq!(i, next[w], "writer {w} reordered");
                next[w] += 1;
                newest.insert(k.clone(), v.clone().unwrap());
            }
            // The highest sequence wins, before and after reopening.
            let db = open(dir.path(), mode, 4096);
            for k in 0..7 {
                let expected = newest.get(&key(k)).cloned();
                assert_eq!(current[k as usize], expected);
                assert_eq!(db.get(&key(k)).unwrap(), expected);
            }
        }
    });
}

// ---------------------------------------------------------------- visibility

/// One writer per key writes versions 1, 2, 3, ...; every seventh is a delete.
/// A reader must observe a version no older than the last one acknowledged before
/// its read began, no newer than the last one started before it ended, and never
/// older than one it already saw.
fn check_visibility(mode: Mode, with_manual_maintenance: bool) {
    const KEYS: u64 = 6;
    let versions = 1500 * stress();
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), mode, 2048);
    let counters = || Arc::new((0..KEYS).map(|_| AtomicU64::new(0)).collect::<Vec<_>>());
    let started: Arc<Vec<AtomicU64>> = counters();
    let acknowledged: Arc<Vec<AtomicU64>> = counters();
    let writers_done = Arc::new(AtomicU64::new(0));
    let deleted = |version: u64| version.is_multiple_of(7);

    let mut threads: Vec<thread::JoinHandle<()>> = (0..KEYS)
        .map(|k| {
            let (db, started, acknowledged, writers_done) = (
                Arc::clone(&db),
                Arc::clone(&started),
                Arc::clone(&acknowledged),
                Arc::clone(&writers_done),
            );
            thread::spawn(move || {
                for version in 1..=versions {
                    started[k as usize].store(version, Ordering::SeqCst);
                    if deleted(version) {
                        db.delete(&key(k)).unwrap();
                    } else {
                        db.put(&key(k), &value(k, version)).unwrap();
                    }
                    acknowledged[k as usize].store(version, Ordering::SeqCst);
                }
                writers_done.fetch_add(1, Ordering::SeqCst);
            })
        })
        .collect();

    for r in 0..6 {
        let (db, started, acknowledged, writers_done) = (
            Arc::clone(&db),
            Arc::clone(&started),
            Arc::clone(&acknowledged),
            Arc::clone(&writers_done),
        );
        threads.push(thread::spawn(move || {
            let mut rng = Rng::new(100 + r);
            // Lowest version each key can still be at, by what was already seen.
            let mut floor = [0u64; KEYS as usize];
            while writers_done.load(Ordering::SeqCst) < KEYS {
                let k = rng.below(KEYS) as usize;
                let low = acknowledged[k].load(Ordering::SeqCst).max(floor[k]);
                let got = db.get(&key(k as u64)).unwrap();
                let high = started[k].load(Ordering::SeqCst);
                match got {
                    Some(bytes) => {
                        let text = String::from_utf8(bytes).unwrap();
                        let version: u64 = text.split(':').nth(1).unwrap().parse().unwrap();
                        assert!(
                            (low..=high).contains(&version),
                            "{mode:?} key {k}: saw {version}, allowed {low}..={high}"
                        );
                        floor[k] = version;
                    }
                    None => {
                        // Never written, or deleted somewhere in the window.
                        let first_delete = (low..=high).find(|&v| v == 0 || deleted(v));
                        let version = first_delete.unwrap_or_else(|| {
                            panic!("{mode:?} key {k}: missing, but live in {low}..={high}")
                        });
                        floor[k] = version;
                    }
                }
            }
        }));
    }

    if with_manual_maintenance {
        for m in 0..3 {
            let (db, writers_done) = (Arc::clone(&db), Arc::clone(&writers_done));
            threads.push(thread::spawn(move || {
                let mut rng = Rng::new(200 + m);
                while writers_done.load(Ordering::SeqCst) < KEYS {
                    match rng.below(3) {
                        0 => db.flush().unwrap(),
                        1 => {
                            db.compact().unwrap();
                        }
                        _ => {
                            db.compact_all().unwrap();
                        }
                    }
                    thread::yield_now();
                }
            }));
        }
    }
    join_all(threads);
    db.wait_for_background().unwrap();
    assert_eq!(db.background_error().unwrap(), None, "{mode:?}");

    let verify = |db: &StrataKV| {
        for k in 0..KEYS {
            let expected = (!deleted(versions)).then(|| value(k, versions));
            assert_eq!(db.get(&key(k)).unwrap(), expected, "{mode:?} final {k}");
        }
        assert_eq!(db.last_sequence().unwrap(), Some(KEYS * versions));
    };
    verify(&db);
    assert!(db.storage_metrics().unwrap().flushes > 0);
    drop(db);
    verify(&open(dir.path(), mode, 2048));
}

#[test]
fn reads_are_never_stale_or_early_while_writes_flush_and_compact() {
    watchdog("visibility", || {
        for mode in MODES {
            check_visibility(mode, false);
        }
    });
}

#[test]
fn visibility_holds_with_competing_flush_and_compaction_calls() {
    watchdog("maintenance", || {
        for mode in MODES {
            check_visibility(mode, true);
        }
    });
}

// -------------------------------------------------------------------- random

/// Threads own disjoint keys and check them against private models while doing
/// every kind of operation on the shared database.
#[test]
fn random_operations_from_many_threads_match_their_models() {
    watchdog("random", || {
        for (seed, mode) in (0..).zip(MODES.iter().cycle().take(8 * stress() as usize)) {
            const THREADS: u64 = 6;
            let dir = tempfile::tempdir().unwrap();
            let queue = 1 + (seed % 3) as usize;
            let flush_bytes = 600 + (seed as usize % 5) * 900;
            let options = options(*mode, flush_bytes, queue);
            let db = Arc::new(StrataKV::open(dir.path(), options.clone()).unwrap());
            let (send, models) = mpsc::channel();
            let threads = (0..THREADS)
                .map(|t| {
                    let (db, send) = (Arc::clone(&db), send.clone());
                    thread::spawn(move || {
                        let mut rng = Rng::new(seed * 100 + t);
                        let mut model: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
                        for step in 0..500 {
                            let k = t * 1000 + rng.below(15);
                            match rng.below(40) {
                                0 => db.flush().unwrap(),
                                1 => {
                                    db.compact().unwrap();
                                }
                                2 if rng.below(4) == 0 => {
                                    db.compact_all().unwrap();
                                }
                                3..=8 => {
                                    db.delete(&key(k)).unwrap();
                                    model.remove(&k);
                                }
                                9..=24 => {
                                    let v = value(t, step);
                                    db.put(&key(k), &v).unwrap();
                                    model.insert(k, v);
                                }
                                _ => assert_eq!(
                                    db.get(&key(k)).unwrap(),
                                    model.get(&k).cloned(),
                                    "seed {seed} thread {t} step {step}"
                                ),
                            }
                        }
                        send.send(model).unwrap();
                    })
                })
                .collect();
            join_all(threads);
            drop(send);
            let combined: BTreeMap<u64, Vec<u8>> = models.iter().flatten().collect();
            db.wait_for_background().unwrap();
            assert_eq!(db.background_error().unwrap(), None, "seed {seed}");
            drop(db);
            let db = StrataKV::open(dir.path(), options).unwrap();
            for t in 0..THREADS {
                for k in t * 1000..t * 1000 + 15 {
                    assert_eq!(db.get(&key(k)).unwrap(), combined.get(&k).cloned());
                }
            }
        }
    });
}

// ------------------------------------------------------------------ shutdown

#[test]
fn closing_with_background_work_outstanding_loses_nothing() {
    watchdog("shutdown", || {
        let mode = MODES[3];
        let dir = tempfile::tempdir().unwrap();
        let mut written = 0u64;
        let mut interrupted = 0usize;
        for round in 0..60 * stress() {
            let db = StrataKV::open(dir.path(), options(mode, 700, 4)).unwrap();
            let info = db.recovery_info();
            assert_eq!(info.last_sequence.unwrap_or(0), written, "round {round}");
            interrupted += info.orphan_files_removed;
            for _ in 0..20 + round % 60 {
                written += 1;
                db.put(&key(written % 97), &value(0, written)).unwrap();
            }
            // Leave while flushes and compactions are queued or running.
            if round % 2 == 0 {
                db.close().unwrap();
            } else {
                drop(db);
            }
        }
        let db = StrataKV::open(dir.path(), options(mode, 700, 4)).unwrap();
        assert_eq!(db.last_sequence().unwrap(), Some(written));
        for k in 0..97 {
            let newest = written - (written + 97 - k) % 97;
            assert_eq!(db.get(&key(k)).unwrap(), Some(value(0, newest)));
        }
        println!("{interrupted} unfinished files cleaned up across reopens");
    });
}

#[test]
fn the_last_owner_may_drop_the_database_from_any_thread() {
    watchdog("shared drop", || {
        for round in 0..40 {
            let dir = tempfile::tempdir().unwrap();
            let db = open(dir.path(), MODES[3], 500);
            let threads = (0..4)
                .map(|t| {
                    let db = Arc::clone(&db);
                    thread::spawn(move || {
                        for i in 0..=(round + t * 7) {
                            db.put(&key(t * 1000 + i), b"v").unwrap();
                        }
                    })
                })
                .collect();
            drop(db);
            join_all(threads);
            // The directory lock was released by whichever thread was last.
            let db = open(dir.path(), MODES[0], 500);
            for t in 0..4 {
                assert!(db.get(&key(t * 1000 + round + t * 7)).unwrap().is_some());
            }
        }
    });
}

#[test]
fn only_one_of_many_concurrent_opens_succeeds() {
    watchdog("open race", || {
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..50 {
            let start = Arc::new(Barrier::new(8));
            let path = dir.path().to_path_buf();
            let attempts: Vec<_> = (0..8)
                .map(|_| {
                    let (start, path) = (Arc::clone(&start), path.clone());
                    thread::spawn(move || {
                        start.wait();
                        StrataKV::open(path, Options::default())
                    })
                })
                .collect();
            // Keep every handle until all attempts are over.
            let results: Vec<_> = attempts.into_iter().map(|a| a.join().unwrap()).collect();
            let winners = results.iter().filter(|r| r.is_ok()).count();
            assert_eq!(winners, 1);
            for result in &results {
                if let Err(err) = result {
                    assert!(matches!(err, Error::Locked(_)), "{err}");
                }
            }
        }
    });
}

// ------------------------------------------------------- background failures

#[test]
fn failing_background_flushes_are_reported_bounded_and_recoverable() {
    watchdog("flush failure", || {
        let dir = tempfile::tempdir().unwrap();
        // A directory on every candidate temporary name makes flushes fail.
        let blockers: Vec<_> = (1..200)
            .map(|n| dir.path().join(format!("{n:06}.sst.tmp")))
            .collect();
        for blocker in &blockers {
            fs::create_dir(blocker).unwrap();
        }
        let db = StrataKV::open(dir.path(), options(MODES[3], 200, 2)).unwrap();

        let mut stalled = None;
        for i in 0..100 {
            match db.put(&key(i), &value(0, i)) {
                Ok(()) => {}
                Err(Error::FlushFailed(_)) => {
                    stalled = Some(i);
                    break;
                }
                Err(other) => panic!("unexpected: {other}"),
            }
        }
        // The queue filled, and the writer was told instead of waiting forever.
        let last = stalled.expect("a writer must be told that flushing fails");
        db.wait_for_background().unwrap();
        assert_eq!(db.immutable_count().unwrap(), 2);
        assert!(db.background_error().unwrap().is_some());
        for i in 0..=last {
            assert_eq!(db.get(&key(i)).unwrap(), Some(value(0, i)), "key {i}");
        }

        for blocker in &blockers {
            fs::remove_dir(blocker).unwrap();
        }
        db.flush().unwrap();
        db.put(&key(500), b"after").unwrap();
        db.flush().unwrap();
        db.wait_for_background().unwrap();
        assert_eq!(db.immutable_count().unwrap(), 0);
        assert_eq!(db.background_error().unwrap(), None);
        drop(db);
        let db = open(dir.path(), MODES[0], 1 << 20);
        for i in 0..=last {
            assert_eq!(db.get(&key(i)).unwrap(), Some(value(0, i)));
        }
    });
}

#[test]
fn a_corrupt_table_found_in_the_background_is_reported_and_stays_reported() {
    watchdog("background corruption", || {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = open(dir.path(), MODES[0], 1 << 20);
            for i in 0..2 {
                db.put(&key(i), b"v").unwrap();
                db.flush().unwrap();
            }
        }
        let manifest = Manifest::load(dir.path()).unwrap().unwrap();
        let damaged = sst_path(dir.path(), manifest.tables[0].number);
        let mut bytes = fs::read(&damaged).unwrap();
        bytes[20] ^= 0xFF;
        fs::write(&damaged, bytes).unwrap();

        let db = open(dir.path(), MODES[3], 200);
        for i in 10..60 {
            db.put(&key(i), &value(0, i)).unwrap();
            db.wait_for_background().unwrap();
        }
        let error = db.background_error().unwrap().expect("must be reported");
        assert!(error.contains("corruption"), "{error}");
        assert!(damaged.exists());
        for i in 10..60 {
            assert_eq!(db.get(&key(i)).unwrap(), Some(value(0, i)));
        }
    });
}

#[test]
fn readers_are_not_disturbed_by_writes_to_a_poisoned_database() {
    watchdog("poisoned", || {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), MODES[0], 1 << 20);
        db.put(b"stable", b"value").unwrap();
        db.flush().unwrap();
        db.put(b"memory", b"value").unwrap();
        fs::create_dir(dir.path().join("MANIFEST.tmp")).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        for k in [&b"stable"[..], b"memory"] {
                            assert_eq!(db.get(k).unwrap(), Some(b"value".to_vec()));
                        }
                    }
                })
            })
            .collect();
        // Rotation cannot publish its manifest.
        assert!(db.flush().is_err());
        let writers: Vec<_> = (0..4)
            .map(|_| {
                let db = Arc::clone(&db);
                thread::spawn(move || {
                    for _ in 0..200 {
                        assert!(matches!(db.put(b"stable", b"no"), Err(Error::WalPoisoned)));
                    }
                })
            })
            .collect();
        join_all(writers);
        stop.store(true, Ordering::Relaxed);
        join_all(readers);
    });
}
