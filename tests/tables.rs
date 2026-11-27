//! SSTable integration: flushing, multi-table reads, reopening and crash states.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use strata_kv::manifest::Manifest;
use strata_kv::sstable::sst_path;
use strata_kv::wal::{list_wal_files, wal_path, WalWriter};
use strata_kv::{Error, Options, StrataKV, SyncPolicy};

fn options(flush_bytes: usize) -> Options {
    Options {
        memtable_flush_bytes: flush_bytes,
        ..Options::default()
    }
}

fn open(dir: &Path, flush_bytes: usize) -> StrataKV {
    StrataKV::open(dir, options(flush_bytes)).unwrap()
}

fn key(i: usize) -> Vec<u8> {
    format!("key{i:05}").into_bytes()
}

fn value(i: usize) -> Vec<u8> {
    format!("value-{i}-{}", "x".repeat(80)).into_bytes()
}

fn sst_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sst"))
        .collect();
    files.sort();
    files
}

const BIG: usize = 64 * 1024 * 1024;

#[test]
fn memtable_flushes_at_the_threshold_and_old_wals_are_retired() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 4096);
    for i in 0..200 {
        db.put(&key(i), &value(i)).unwrap();
    }

    let tables = db.table_count().unwrap();
    assert!(tables >= 3, "expected several flushes, got {tables}");
    assert_eq!(sst_files(dir.path()).len(), tables);
    assert_eq!(
        list_wal_files(dir.path()).unwrap().len(),
        1,
        "old WALs retired"
    );
    assert!(db.approximate_memory_usage().unwrap() < 4096);
    for i in 0..200 {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)), "key {i}");
    }
    assert_eq!(db.get(b"absent").unwrap(), None);
}

#[test]
fn explicit_flush_creates_a_table_and_flushing_nothing_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), BIG);

    db.flush().unwrap();
    assert_eq!(db.table_count().unwrap(), 0);

    db.put(b"a", b"1").unwrap();
    db.flush().unwrap();
    assert_eq!(db.table_count().unwrap(), 1);
    assert!(
        db.snapshot().unwrap().is_empty(),
        "MemTable was swapped out"
    );
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));

    db.flush().unwrap();
    assert_eq!(db.table_count().unwrap(), 1, "empty flush adds no table");
}

#[test]
fn reads_return_the_newest_version_across_tables_and_tombstones_shadow_older_data() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), BIG);

    db.put(b"a", b"a1").unwrap();
    db.put(b"b", b"b1").unwrap();
    db.put(b"c", b"c1").unwrap();
    db.put(b"empty", b"").unwrap();
    db.flush().unwrap();

    db.put(b"a", b"a2").unwrap();
    db.delete(b"b").unwrap();
    db.flush().unwrap();

    db.put(b"a", b"a3").unwrap();
    db.flush().unwrap();
    assert_eq!(db.table_count().unwrap(), 3);

    db.put(b"b", b"b-reborn").unwrap();
    db.delete(b"c").unwrap();

    assert_eq!(db.get(b"a").unwrap(), Some(b"a3".to_vec()));
    assert_eq!(
        db.get(b"b").unwrap(),
        Some(b"b-reborn".to_vec()),
        "MemTable beats tables"
    );
    assert_eq!(
        db.get(b"c").unwrap(),
        None,
        "MemTable tombstone beats table value"
    );
    assert_eq!(db.get(b"empty").unwrap(), Some(Vec::new()));
    assert_eq!(db.get(b"missing").unwrap(), None);

    // Tombstone in a newer table hides the value in an older one.
    db.flush().unwrap();
    assert_eq!(db.get(b"c").unwrap(), None);
    assert_eq!(db.get(b"b").unwrap(), Some(b"b-reborn".to_vec()));
}

#[test]
fn tombstone_in_a_newer_table_shadows_an_older_table_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"gone", b"here").unwrap();
        db.flush().unwrap();
        db.delete(b"gone").unwrap();
        db.flush().unwrap();
    }
    let db = open(dir.path(), BIG);
    assert_eq!(db.recovery_info().tables_loaded, 2);
    assert_eq!(db.get(b"gone").unwrap(), None);
}

#[test]
fn reopen_restores_tables_the_wal_tail_and_sequence_numbers() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        for i in 0..5 {
            db.put(&key(i), &value(i)).unwrap();
        }
        db.flush().unwrap();
        db.put(&key(5), &value(5)).unwrap();
        db.delete(&key(0)).unwrap();
        db.close().unwrap();
    }
    let db = open(dir.path(), BIG);
    let info = db.recovery_info();
    assert_eq!(info.tables_loaded, 1);
    assert_eq!(info.records_replayed, 2);
    assert_eq!(info.last_sequence, Some(7));
    assert_eq!(db.get(&key(0)).unwrap(), None);
    for i in 1..6 {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)));
    }
    db.put(b"next", b"v").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(8));
}

#[test]
fn sequence_numbers_survive_a_flush_that_leaves_the_wal_empty() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        for i in 0..3 {
            db.put(&key(i), b"v").unwrap();
        }
        db.flush().unwrap();
    }
    let db = open(dir.path(), BIG);
    assert_eq!(db.recovery_info().records_replayed, 0);
    assert_eq!(db.last_sequence().unwrap(), Some(3));
    db.put(b"after", b"v").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(4));
    assert_eq!(db.get(b"after").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn lowered_threshold_flushes_a_large_replayed_memtable_on_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        for i in 0..50 {
            db.put(&key(i), &value(i)).unwrap();
        }
    }
    let db = open(dir.path(), 1024);
    assert_eq!(db.table_count().unwrap(), 1);
    for i in 0..50 {
        assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)));
    }
}

#[test]
fn table_files_are_never_modified_after_publication() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), BIG);
    db.put(b"a", b"1").unwrap();
    db.flush().unwrap();
    let first = sst_files(dir.path());
    assert_eq!(first.len(), 1);
    let before = fs::read(&first[0]).unwrap();

    for i in 0..100 {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.flush().unwrap();
    drop(db);
    let db = open(dir.path(), BIG);
    db.put(b"z", b"26").unwrap();
    db.flush().unwrap();

    assert_eq!(fs::read(&first[0]).unwrap(), before);
    assert_eq!(sst_files(dir.path()).len(), 3);
}

#[test]
fn stale_wal_below_the_manifest_log_number_is_discarded_not_replayed() {
    // Models a crash after the manifest was published but before the old WAL
    // was deleted.
    let dir = tempfile::tempdir().unwrap();
    let wal = list_wal_files(dir.path()).unwrap_or_default();
    assert!(wal.is_empty());
    let (stale_path, stale_bytes);
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        let files = list_wal_files(dir.path()).unwrap();
        stale_path = files[0].1.clone();
        stale_bytes = fs::read(&stale_path).unwrap();
        db.flush().unwrap();
    }
    assert!(!stale_path.exists(), "flush retires the old WAL");
    fs::write(&stale_path, &stale_bytes).unwrap();

    let db = open(dir.path(), BIG);
    let info = db.recovery_info();
    assert_eq!(info.obsolete_wal_files_removed, 1);
    assert_eq!(info.records_replayed, 0);
    assert!(!stale_path.exists());
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn files_from_an_interrupted_flush_are_cleaned_up_on_open() {
    // Models a crash after the table was published and the next WAL created but
    // before the manifest was replaced.
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"b", b"2").unwrap();
    }
    let existing = sst_files(dir.path());
    let orphan_table = sst_path(dir.path(), 90);
    fs::copy(&existing[0], &orphan_table).unwrap();
    fs::write(dir.path().join("000091.sst.tmp"), b"half a table").unwrap();
    fs::write(dir.path().join("MANIFEST.tmp"), b"half a manifest").unwrap();
    WalWriter::create(&wal_path(dir.path(), 92), SyncPolicy::Always).unwrap();

    let db = open(dir.path(), BIG);
    assert_eq!(db.recovery_info().orphan_files_removed, 3);
    assert!(!orphan_table.exists());
    assert!(!dir.path().join("000091.sst.tmp").exists());
    assert!(!dir.path().join("MANIFEST.tmp").exists());
    assert_eq!(db.table_count().unwrap(), 1);
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    db.put(b"c", b"3").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(3));
}

#[test]
fn missing_listed_table_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
    }
    fs::remove_file(&sst_files(dir.path())[0]).unwrap();
    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .unwrap();
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn missing_manifest_with_tables_present_is_corruption_not_a_reset() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
    }
    fs::remove_file(Manifest::path(dir.path())).unwrap();
    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .unwrap();
    assert!(err.is_corruption(), "{err}");
    assert_eq!(sst_files(dir.path()).len(), 1, "tables must not be deleted");
}

#[test]
fn corrupt_manifest_aborts_open_and_is_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
    }
    let path = Manifest::path(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    bytes[10] ^= 0xFF;
    fs::write(&path, &bytes).unwrap();
    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .unwrap();
    assert!(err.is_corruption(), "{err}");
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn damaged_table_structure_aborts_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
    }
    let table = sst_files(dir.path())[0].clone();
    let mut bytes = fs::read(&table).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01; // footer checksum
    fs::write(&table, &bytes).unwrap();
    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .unwrap();
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn damaged_data_block_is_an_error_on_read_never_a_silent_miss() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.flush().unwrap();
    }
    let table = sst_files(dir.path())[0].clone();
    let mut bytes = fs::read(&table).unwrap();
    bytes[14] ^= 0xFF; // inside the first data block (header is 12 bytes)
    fs::write(&table, &bytes).unwrap();

    let db = open(dir.path(), BIG);
    let err = db.get(b"a").unwrap_err();
    assert!(err.is_corruption(), "{err}");
    assert!(db.get(b"b").unwrap_err().is_corruption());
}

#[test]
fn table_that_does_not_match_the_manifest_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path(), BIG);
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"b", b"2").unwrap();
        db.flush().unwrap();
    }
    let tables = sst_files(dir.path());
    // Swap the contents of the two tables: each is internally valid but wrong.
    let first = fs::read(&tables[0]).unwrap();
    let second = fs::read(&tables[1]).unwrap();
    fs::write(&tables[0], &second).unwrap();
    fs::write(&tables[1], &first).unwrap();
    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .unwrap();
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn failed_automatic_flush_reports_the_error_keeps_the_write_and_retries() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path(), 2048);
    // A directory squatting on the next table's temporary name makes the
    // flush's create_new fail. The first table number on a fresh database is 2.
    let blocker = dir.path().join("000002.sst.tmp");
    fs::create_dir(&blocker).unwrap();

    let mut failed = false;
    for i in 0..100 {
        match db.put(&key(i), &value(i)) {
            Ok(()) => {}
            Err(Error::FlushFailed(_)) => {
                failed = true;
                // The committed write is readable despite the failed flush.
                assert_eq!(db.get(&key(i)).unwrap(), Some(value(i)));
                break;
            }
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert!(failed, "the flush should have failed");
    assert_eq!(db.table_count().unwrap(), 0);

    fs::remove_dir(&blocker).unwrap();
    db.flush().unwrap();
    assert_eq!(db.table_count().unwrap(), 1);
    drop(db);

    let db = open(dir.path(), BIG);
    for i in 0..100 {
        if let Some(v) = db.get(&key(i)).unwrap() {
            assert_eq!(v, value(i));
        }
    }
    assert!(db.get(&key(0)).unwrap().is_some());
}

#[test]
fn concurrent_writers_and_readers_during_flushes_lose_nothing() {
    const THREADS: usize = 4;
    const PER_THREAD: usize = 300;
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(open(dir.path(), 8 * 1024));

    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                for i in 0..PER_THREAD {
                    let k = key(t * PER_THREAD + i);
                    db.put(&k, &value(i)).unwrap();
                    // Read-your-write while other threads trigger flushes.
                    assert_eq!(db.get(&k).unwrap(), Some(value(i)));
                    // And an earlier write of ours must still be there.
                    let earlier = key(t * PER_THREAD + i / 2);
                    assert_eq!(db.get(&earlier).unwrap(), Some(value(i / 2)));
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    assert!(
        db.table_count().unwrap() >= 2,
        "flushes should have happened"
    );
    assert_eq!(
        db.last_sequence().unwrap(),
        Some((THREADS * PER_THREAD) as u64)
    );
    drop(db);

    let db = open(dir.path(), BIG);
    for t in 0..THREADS {
        for i in 0..PER_THREAD {
            assert_eq!(db.get(&key(t * PER_THREAD + i)).unwrap(), Some(value(i)));
        }
    }
}

#[test]
fn behaves_like_a_btreemap_across_flushes_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut db = open(dir.path(), 3000);
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    for step in 0..4000 {
        let k = key((next() % 80) as usize);
        match next() % 10 {
            0..=5 => {
                let v = value(step);
                db.put(&k, &v).unwrap();
                model.insert(k, v);
            }
            6 | 7 => {
                db.delete(&k).unwrap();
                model.remove(&k);
            }
            _ => assert_eq!(db.get(&k).unwrap(), model.get(&k).cloned(), "step {step}"),
        }
        if step % 500 == 499 {
            if step % 1000 == 499 {
                db.flush().unwrap();
            }
            db.close().unwrap();
            db = open(dir.path(), 3000);
            for i in 0..80 {
                let k = key(i);
                assert_eq!(
                    db.get(&k).unwrap(),
                    model.get(&k).cloned(),
                    "after reopen at {step}"
                );
            }
        }
    }
    assert!(db.table_count().unwrap() >= 1);
    for i in 0..80 {
        let k = key(i);
        assert_eq!(db.get(&k).unwrap(), model.get(&k).cloned());
    }
}
