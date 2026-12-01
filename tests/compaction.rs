//! Compaction through the public API: results, tombstones, failures, retirement.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use proptest::prelude::*;
use strata_kv::manifest::{Manifest, TableRecord};
use strata_kv::memtable::Entry;
use strata_kv::sstable::{sst_path, SsTable};
use strata_kv::{CompactionOptions, Error, Options, StrataKV, SyncPolicy};

const BIG: usize = 64 * 1024 * 1024;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Manual flushes only; a policy under which small tables count as similar.
fn manual() -> Options {
    Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: BIG,
        compaction: CompactionOptions {
            min_tables: 3,
            max_tables_per_compaction: 4,
            size_ratio: 2.0,
            small_table_bytes: 2048,
            max_tables: 8,
        },
        ..Options::default()
    }
}

fn automatic(flush_bytes: usize) -> Options {
    Options {
        memtable_flush_bytes: flush_bytes,
        auto_compaction: true,
        ..manual()
    }
}

fn open(dir: &Path) -> StrataKV {
    StrataKV::open(dir, manual()).unwrap()
}

fn key(i: u64) -> Vec<u8> {
    format!("key{i:06}").into_bytes()
}

fn value(i: u64) -> Vec<u8> {
    format!("value-{i}-{}", "v".repeat(40)).into_bytes()
}

fn manifest(dir: &Path) -> Manifest {
    Manifest::load(dir).unwrap().unwrap()
}

fn listed(dir: &Path) -> Vec<PathBuf> {
    manifest(dir)
        .tables
        .iter()
        .map(|t| sst_path(dir, t.number))
        .collect()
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

fn sorted(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths
}

/// Every stored version in every live table.
fn stored(dir: &Path) -> Vec<(Vec<u8>, u64, Entry)> {
    listed(dir)
        .iter()
        .flat_map(|p| {
            SsTable::open(p)
                .unwrap()
                .iter()
                .map(|e| {
                    let e = e.unwrap();
                    (e.key, e.sequence, e.entry)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

fn assert_matches(db: &StrataKV, model: &Model, keys: u64) {
    for i in 0..keys {
        assert_eq!(
            db.get(&key(i)).unwrap(),
            model.get(&key(i)).cloned(),
            "key {i}"
        );
    }
}

/// Four tables with overwrites and deletes across them.
fn layered(db: &StrataKV) -> Model {
    let mut model = Model::new();
    for round in 0..4u64 {
        for i in 0..60 {
            if (i + round) % 7 == 0 {
                db.delete(&key(i)).unwrap();
                model.remove(&key(i));
            } else if i % (round + 1) == 0 {
                let v = value(round * 1000 + i);
                db.put(&key(i), &v).unwrap();
                model.insert(key(i), v);
            }
        }
        db.flush().unwrap();
    }
    model
}

// ------------------------------------------------------------------- results

#[test]
fn full_compaction_keeps_exactly_the_live_data() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let model = layered(&db);
    let before = stored(dir.path());
    let input_files = sst_files(dir.path());
    let input_bytes: u64 = db.table_sizes().unwrap().iter().sum();

    let report = db.compact_all().unwrap().unwrap();

    assert_eq!((report.input_tables, report.output_tables), (4, 1));
    assert_eq!(report.input_bytes, input_bytes);
    assert_eq!(report.output_bytes, db.table_sizes().unwrap()[0]);
    assert_eq!(report.peak_table_bytes, input_bytes + report.output_bytes);
    assert_eq!(report.entries_read, before.len() as u64);
    assert_eq!(report.entries_written, model.len() as u64);
    assert_eq!(report.tombstones_retained, 0);
    assert_eq!(
        report.entries_read,
        report.entries_written + report.shadowed_versions_dropped + report.tombstones_dropped
    );
    assert!(report.output_bytes < input_bytes);

    // Old files are gone, only the listed output remains.
    assert_eq!(sst_files(dir.path()), listed(dir.path()));
    assert!(input_files.iter().all(|p| !p.exists()));
    // The output holds the newest version of each live key and nothing else.
    let after: Model = stored(dir.path())
        .into_iter()
        .map(|(k, _, e)| match e {
            Entry::Put(v) => (k, v),
            Entry::Delete => panic!("tombstone survived a full compaction"),
        })
        .collect();
    assert_eq!(after, model);
    assert_matches(&db, &model, 60);
    drop(db);
    assert_matches(&open(dir.path()), &model, 60);
}

#[test]
fn a_run_without_the_oldest_table_keeps_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    // A large old table that the policy will not touch.
    for i in 0..500 {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.flush().unwrap();
    for round in 0..3 {
        db.delete(&key(round)).unwrap();
        db.put(&key(100 + round), b"updated").unwrap();
        db.flush().unwrap();
    }
    let oldest = listed(dir.path())[0].clone();

    let report = db.compact().unwrap().unwrap();

    assert_eq!(report.input_tables, 3);
    assert_eq!(report.tombstones_dropped, 0);
    assert_eq!(report.tombstones_retained, 3);
    assert_eq!(db.table_count().unwrap(), 2);
    assert_eq!(listed(dir.path())[0], oldest, "oldest table untouched");
    let check = |db: &StrataKV| {
        for i in 0..3 {
            assert_eq!(db.get(&key(i)).unwrap(), None, "deleted key {i} reappeared");
            assert_eq!(db.get(&key(100 + i)).unwrap(), Some(b"updated".to_vec()));
        }
        assert_eq!(db.get(&key(3)).unwrap(), Some(value(3)));
    };
    check(&db);
    drop(db);
    let db = open(dir.path());
    check(&db);

    // Including the oldest table makes dropping them safe.
    let report = db.compact_all().unwrap().unwrap();
    assert_eq!(report.tombstones_dropped, 3);
    check(&db);
    assert!(stored(dir.path()).iter().all(|(k, _, _)| *k > key(2)));
}

#[test]
fn compacting_away_everything_leaves_a_working_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    for i in 0..30 {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.flush().unwrap();
    for i in 0..30 {
        db.delete(&key(i)).unwrap();
    }
    db.flush().unwrap();

    let report = db.compact_all().unwrap().unwrap();
    assert_eq!((report.output_tables, report.output_bytes), (0, 0));
    assert_eq!(report.tombstones_dropped, 30);
    assert_eq!(db.table_count().unwrap(), 0);
    assert!(sst_files(dir.path()).is_empty());
    drop(db);

    // Sequence numbers do not restart although no table or record carries them.
    let db = open(dir.path());
    assert_eq!(db.last_sequence().unwrap(), Some(60));
    assert_matches(&db, &Model::new(), 30);
    db.put(&key(0), b"again").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(61));
    assert_eq!(db.compact_all().unwrap(), None, "nothing in tables");
}

#[test]
fn a_new_file_number_takes_the_old_tables_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    for i in 0..3 {
        db.put(&key(0), &value(i)).unwrap();
        db.flush().unwrap();
    }
    // A newer, much larger table stays outside the run.
    db.put(&key(0), b"newest").unwrap();
    for i in 1..400 {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.flush().unwrap();

    db.compact().unwrap().unwrap();
    let tables = manifest(dir.path()).tables;
    assert_eq!(tables.len(), 2);
    assert!(tables[0].number > tables[1].number, "{tables:?}");
    assert!(tables[0].max_sequence < tables[1].min_sequence);
    assert_eq!(db.get(&key(0)).unwrap(), Some(b"newest".to_vec()));
    drop(db);
    let db = open(dir.path());
    assert_eq!(db.get(&key(0)).unwrap(), Some(b"newest".to_vec()));
}

#[test]
fn nothing_to_do_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    assert_eq!(db.compact().unwrap(), None);
    assert_eq!(db.compact_all().unwrap(), None);
    db.put(b"a", b"1").unwrap();
    db.flush().unwrap();
    db.put(b"b", b"2").unwrap();
    db.flush().unwrap();
    let before = fs::read(Manifest::path(dir.path())).unwrap();
    assert_eq!(db.compact().unwrap(), None, "fewer than min_tables");
    assert_eq!(fs::read(Manifest::path(dir.path())).unwrap(), before);
    assert_eq!(db.storage_metrics().unwrap().compactions, 0);
}

#[test]
fn the_memtable_is_not_part_of_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    db.put(b"deleted-in-memory", b"x").unwrap();
    db.put(b"updated-in-memory", b"old").unwrap();
    db.flush().unwrap();
    db.delete(b"deleted-in-memory").unwrap();
    db.put(b"updated-in-memory", b"new").unwrap();
    db.compact_all().unwrap().unwrap();
    assert_eq!(db.get(b"deleted-in-memory").unwrap(), None);
    assert_eq!(db.get(b"updated-in-memory").unwrap(), Some(b"new".to_vec()));
    assert_eq!(db.snapshot().unwrap().len(), 2);
}

#[test]
fn old_format_tables_are_rewritten_in_the_current_format() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    let mut manifest_now = manifest(dir.path());
    let number = manifest_now.next_file_number;
    let path = sst_path(dir.path(), number);
    fs::write(&path, include_bytes!("fixtures/table_v1.sst")).unwrap();
    let props = SsTable::open(&path).unwrap().properties().clone();
    manifest_now.next_file_number = number + 1;
    manifest_now.last_sequence = props.max_sequence;
    manifest_now.tables.push(TableRecord {
        number,
        level: 0,
        file_size: props.file_size,
        entry_count: props.entry_count,
        min_sequence: props.min_sequence,
        max_sequence: props.max_sequence,
        min_key: props.min_key,
        max_key: props.max_key,
    });
    manifest_now.store(dir.path()).unwrap();

    let db = open(dir.path());
    let report = db.compact_all().unwrap().unwrap();
    assert_eq!(report.shadowed_versions_dropped, 1);
    assert_eq!(report.tombstones_dropped, 1);
    let output = SsTable::open(&listed(dir.path())[0]).unwrap();
    assert_eq!(output.format_version(), 2);
    assert!(output.filter().is_some());
    assert_eq!(db.get(b"apple").unwrap(), Some(b"new".to_vec()));
    assert_eq!(db.get(b"banana").unwrap(), None);
    assert_eq!(db.get(b"cherry").unwrap(), Some(Vec::new()));
}

#[test]
fn automatic_compaction_bounds_tables_and_accounts_for_every_byte() {
    let dir = tempfile::tempdir().unwrap();
    let db = StrataKV::open(dir.path(), automatic(2048)).unwrap();
    let mut model = Model::new();
    let mut user_bytes = 0u64;
    for step in 0..5000u64 {
        let k = key((step * 7919) % 300);
        if step % 11 == 0 {
            db.delete(&k).unwrap();
            model.remove(&k);
            user_bytes += k.len() as u64;
        } else {
            let v = value(step);
            db.put(&k, &v).unwrap();
            user_bytes += (k.len() + v.len()) as u64;
            model.insert(k, v);
        }
        assert!(db.table_count().unwrap() <= 8);
    }
    assert_matches(&db, &model, 300);

    let m = db.storage_metrics().unwrap();
    assert_eq!(m.user_bytes, user_bytes);
    // Header, checksums: 30 bytes of framing per record.
    assert_eq!(m.wal_bytes, user_bytes + 5000 * 30);
    assert!(m.flushes > 50 && m.compactions > 10, "{m:?}");
    assert!(m.compaction_output_bytes < m.compaction_input_bytes);
    let live: u64 = db.table_sizes().unwrap().iter().sum();
    // Every table byte was written by a flush or a compaction and is either
    // still live or was consumed by a compaction.
    assert_eq!(
        m.flush_bytes + m.compaction_output_bytes,
        m.compaction_input_bytes + live
    );
    assert!(m.write_amplification().unwrap() > 2.0);
    assert_eq!(sst_files(dir.path()), sorted(listed(dir.path())));
    drop(db);
    assert_matches(&open(dir.path()), &model, 300);
}

// ------------------------------------------------------------------ failures

#[test]
fn failure_to_create_the_output_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let model = layered(&db);
    let files = sst_files(dir.path());
    // Occupy the output's temporary name.
    let next = manifest(dir.path()).next_file_number;
    let blocker = dir.path().join(format!("{next:06}.sst.tmp"));
    fs::create_dir(&blocker).unwrap();

    let err = db.compact_all().unwrap_err();
    assert!(matches!(err, Error::Io { .. }), "{err}");
    assert_eq!(sst_files(dir.path()), files);
    assert_matches(&db, &model, 60);
    db.put(b"still", b"writable").unwrap();

    fs::remove_dir(&blocker).unwrap();
    db.compact_all().unwrap().unwrap();
    assert_matches(&db, &model, 60);
}

/// Flip a byte inside the first data block of the oldest table.
fn damage_oldest(dir: &Path) -> PathBuf {
    let path = listed(dir)[0].clone();
    let mut bytes = fs::read(&path).unwrap();
    bytes[20] ^= 0xFF;
    fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn a_corrupt_input_aborts_compaction_and_nothing_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    layered(&db);
    drop(db);
    let damaged = damage_oldest(dir.path());
    let damaged_bytes = fs::read(&damaged).unwrap();
    let files = sst_files(dir.path());
    let manifest_before = manifest(dir.path()).tables;
    let db = open(dir.path());

    let err = db.compact_all().unwrap_err();
    assert!(err.is_corruption(), "{err}");
    assert_eq!(
        sst_files(dir.path()),
        files,
        "no input removed, no output left"
    );
    assert_eq!(manifest(dir.path()).tables, manifest_before);
    assert_eq!(fs::read(&damaged).unwrap(), damaged_bytes);
    db.put(b"still", b"writable").unwrap();
    db.flush().unwrap();
    assert_eq!(db.get(b"still").unwrap(), Some(b"writable".to_vec()));
}

#[test]
fn automatic_compaction_reports_corruption_once_then_stays_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    for round in 0..2 {
        db.put(&key(round), &value(round)).unwrap();
        db.flush().unwrap();
    }
    drop(db);
    damage_oldest(dir.path());
    let db = StrataKV::open(dir.path(), automatic(BIG)).unwrap();

    db.put(b"third", b"3").unwrap();
    let err = db.flush().unwrap_err();
    assert!(
        matches!(&err, Error::CompactionFailed(c) if c.is_corruption()),
        "{err}"
    );
    assert_eq!(db.table_count().unwrap(), 3, "the flush itself succeeded");
    for i in 0..5 {
        db.put(format!("more{i}").as_bytes(), b"v").unwrap();
        db.flush().expect("automatic compaction is suspended");
    }
    assert_eq!(db.table_count().unwrap(), 8);
    assert_eq!(db.get(b"third").unwrap(), Some(b"3".to_vec()));
}

#[test]
fn a_write_that_triggers_a_failing_compaction_is_still_committed() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    for round in 0..2 {
        db.put(&key(round), &value(round)).unwrap();
        db.flush().unwrap();
    }
    drop(db);
    damage_oldest(dir.path());
    // Every write flushes.
    let db = StrataKV::open(dir.path(), automatic(1)).unwrap();
    let err = db.put(b"committed", b"yes").unwrap_err();
    assert!(matches!(err, Error::CompactionFailed(_)), "{err}");
    drop(db);
    let db = open(dir.path());
    assert_eq!(db.get(b"committed").unwrap(), Some(b"yes".to_vec()));
}

#[test]
fn failed_manifest_publication_poisons_the_handle_and_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let model = layered(&db);
    let files = sst_files(dir.path());
    let blocker = dir.path().join("MANIFEST.tmp");
    fs::create_dir(&blocker).unwrap();

    assert!(db.compact_all().is_err());
    assert!(matches!(db.put(b"x", b"y"), Err(Error::WalPoisoned)));
    assert!(matches!(db.flush(), Err(Error::WalPoisoned)));
    assert!(matches!(db.compact(), Err(Error::WalPoisoned)));
    assert!(files.iter().all(|p| p.exists()), "inputs must survive");
    assert_matches(&db, &model, 60);
    drop(db);
    fs::remove_dir(&blocker).unwrap();

    let db = open(dir.path());
    assert_eq!(db.recovery_info().orphan_files_removed, 1, "the output");
    assert_eq!(sst_files(dir.path()), files);
    assert_matches(&db, &model, 60);
    db.compact_all().unwrap().unwrap();
    assert_matches(&db, &model, 60);
}

#[test]
fn reopening_after_a_crash_before_publication_discards_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let model = layered(&db);
    drop(db);
    let files = sst_files(dir.path());
    // A finished but unlisted output, and a half-written one.
    let next = manifest(dir.path()).next_file_number;
    fs::copy(&files[0], sst_path(dir.path(), next + 1)).unwrap();
    fs::write(dir.path().join(format!("{:06}.sst.tmp", next + 2)), b"half").unwrap();

    let db = open(dir.path());
    assert_eq!(db.recovery_info().orphan_files_removed, 2);
    assert_eq!(sst_files(dir.path()), files);
    assert_matches(&db, &model, 60);
}

#[test]
fn inputs_left_behind_after_publication_cannot_resurrect_deleted_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let model = layered(&db);
    let inputs: Vec<(PathBuf, Vec<u8>)> = sst_files(dir.path())
        .into_iter()
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect();
    db.compact_all().unwrap().unwrap();
    drop(db);
    // As if the process died, or the deletions never reached the disk.
    for (path, bytes) in &inputs {
        fs::write(path, bytes).unwrap();
    }

    let db = open(dir.path());
    assert_eq!(db.recovery_info().orphan_files_removed, inputs.len());
    assert_eq!(db.table_count().unwrap(), 1);
    assert_matches(&db, &model, 60);
}

#[test]
fn invalid_compaction_options_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = manual();
    options.compaction.min_tables = 1;
    let err = StrataKV::open(dir.path(), options).err().unwrap();
    assert!(matches!(err, Error::InvalidConfig(_)), "{err}");
}

// --------------------------------------------------------------- concurrency

#[test]
fn readers_are_correct_while_tables_are_compacted_underneath_them() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(StrataKV::open(dir.path(), automatic(4096)).unwrap());
    // Keys below 100 never change; keys 100..120 are deleted before readers start.
    for i in 0..120 {
        db.put(&key(i), &value(i)).unwrap();
    }
    db.flush().unwrap();
    for i in 100..120 {
        db.delete(&key(i)).unwrap();
    }
    let done = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|t| {
            let (db, done) = (Arc::clone(&db), Arc::clone(&done));
            thread::spawn(move || {
                let mut reads = 0u64;
                while !done.load(Ordering::Relaxed) || reads < 500 {
                    let i = (reads * 13 + t) % 120;
                    let expected = (i < 100).then(|| value(i));
                    assert_eq!(db.get(&key(i)).unwrap(), expected, "key {i}");
                    reads += 1;
                }
            })
        })
        .collect();
    for round in 0..3000u64 {
        db.put(&key(1000 + round % 50), &value(round)).unwrap();
        if round % 500 == 499 {
            db.compact_all().unwrap();
        }
    }
    done.store(true, Ordering::Relaxed);
    for reader in readers {
        reader.join().unwrap();
    }
    assert!(db.storage_metrics().unwrap().compactions > 5);
    assert_eq!(sst_files(dir.path()), sorted(listed(dir.path())));
}

// ------------------------------------------------------------------ property

#[derive(Debug, Clone)]
enum Operation {
    Put(u64, u8),
    Delete(u64),
    Flush,
    Compact,
    CompactAll,
    Reopen,
}

fn operation() -> impl Strategy<Value = Operation> {
    prop_oneof![
        8 => (0..12u64, any::<u8>()).prop_map(|(k, v)| Operation::Put(k, v)),
        5 => (0..12u64).prop_map(Operation::Delete),
        4 => Just(Operation::Flush),
        2 => Just(Operation::Compact),
        1 => Just(Operation::CompactAll),
        1 => Just(Operation::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

    #[test]
    fn compaction_never_changes_what_is_read(
        auto in any::<bool>(),
        flush_bytes in 100usize..1500,
        min_tables in 2usize..4,
        // Large: all tables look alike. Small: runs often exclude the oldest.
        small_table_bytes in prop_oneof![Just(1u64), Just(250), Just(100_000)],
        operations in proptest::collection::vec(operation(), 1..100),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let options = Options {
            auto_compaction: auto,
            memtable_flush_bytes: flush_bytes,
            compaction: CompactionOptions {
                min_tables,
                max_tables_per_compaction: min_tables + 1,
                size_ratio: 1.5,
                small_table_bytes,
                max_tables: min_tables + 2,
            },
            ..manual()
        };
        let mut db = StrataKV::open(dir.path(), options.clone()).unwrap();
        let mut model = Model::new();
        let mut writes = 0u64;
        for op in &operations {
            match op {
                Operation::Put(k, v) => {
                    db.put(&key(*k), &[*v; 20]).unwrap();
                    model.insert(key(*k), vec![*v; 20]);
                    writes += 1;
                }
                Operation::Delete(k) => {
                    db.delete(&key(*k)).unwrap();
                    model.remove(&key(*k));
                    writes += 1;
                }
                Operation::Flush => db.flush().unwrap(),
                Operation::Compact => { db.compact().unwrap(); }
                Operation::CompactAll => { db.compact_all().unwrap(); }
                Operation::Reopen => {
                    drop(db);
                    db = StrataKV::open(dir.path(), options.clone()).unwrap();
                }
            }
            for k in 0..12 {
                prop_assert_eq!(db.get(&key(k)).unwrap(), model.get(&key(k)).cloned());
            }
            prop_assert_eq!(db.last_sequence().unwrap().unwrap_or(0), writes);
            prop_assert_eq!(sst_files(dir.path()), sorted(listed(dir.path())));
        }
    }
}
