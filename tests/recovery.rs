//! Recovery invariants through the public API: sequence numbers, tombstones,
//! manifest contents, and refusal to accept damaged or incomplete state.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use strata_kv::manifest::{Manifest, FORMAT_VERSION};
use strata_kv::memtable::Entry;
use strata_kv::record::Record;
use strata_kv::sstable::{sst_path, SsTable};
use strata_kv::wal::{list_wal_files, replay, wal_path, WalWriter};
use strata_kv::{Error, Options, StrataKV, SyncPolicy};

const BIG: usize = 64 * 1024 * 1024;

fn options(flush_bytes: usize) -> Options {
    Options {
        memtable_flush_bytes: flush_bytes,
        ..Options::default()
    }
}

fn open(dir: &Path) -> StrataKV {
    StrataKV::open(dir, options(BIG)).unwrap()
}

fn open_error(dir: &Path) -> Error {
    StrataKV::open(dir, options(BIG))
        .err()
        .expect("open must fail")
}

fn manifest(dir: &Path) -> Manifest {
    Manifest::load(dir).unwrap().unwrap()
}

/// Every file name and its bytes.
fn directory_image(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().into_string().unwrap(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

fn write_segment(dir: &Path, number: u64, sequences: &[u64]) {
    let mut wal = WalWriter::create(&wal_path(dir, number), SyncPolicy::Always).unwrap();
    for &seq in sequences {
        wal.append(&Record::put(seq, format!("k{seq}"), b"v".to_vec()))
            .unwrap();
    }
}

/// Sequence numbers of every version stored in tables and active WAL segments.
fn stored_sequences(dir: &Path) -> Vec<u64> {
    let manifest = manifest(dir);
    let mut sequences = Vec::new();
    for table in &manifest.tables {
        let table = SsTable::open(&sst_path(dir, table.number)).unwrap();
        sequences.extend(table.iter().map(|e| e.unwrap().sequence));
    }
    for &segment in &manifest.wal_segments {
        let replayed = replay(&wal_path(dir, segment), None, true).unwrap();
        sequences.extend(replayed.records.iter().map(|r| r.sequence));
    }
    sequences.sort_unstable();
    sequences
}

// ---------------------------------------------------------------- sequences

#[test]
fn every_write_keeps_a_unique_gapless_sequence_across_flushes_and_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let mut written = 0u64;
    for round in 0..8 {
        let db = StrataKV::open(dir.path(), options(600)).unwrap();
        assert_eq!(db.last_sequence().unwrap().unwrap_or(0), written);
        for i in 0..13 {
            let key = format!("k{}", i % 4);
            if (i + round) % 5 == 0 {
                db.delete(key.as_bytes()).unwrap();
            } else {
                db.put(key.as_bytes(), b"value").unwrap();
            }
            written += 1;
        }
        if round % 3 == 0 {
            db.flush().unwrap();
        }
        drop(db);
        assert_eq!(
            stored_sequences(dir.path()),
            (1..=written).collect::<Vec<_>>(),
            "round {round}"
        );
    }
}

#[test]
fn a_gap_between_wal_segments_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    write_segment(dir.path(), 1, &[1, 2]);
    write_segment(dir.path(), 2, &[4]);
    let err = open_error(dir.path());
    assert!(err.is_corruption(), "{err}");
    assert!(err.to_string().contains("gap"), "{err}");
}

#[test]
fn a_non_final_segment_cut_at_a_record_boundary_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    write_segment(dir.path(), 1, &[1, 2]);
    write_segment(dir.path(), 2, &[3]);
    let first = wal_path(dir.path(), 1);
    let one_record = Record::put(1, "k1", b"v".to_vec()).encode().unwrap().len();
    let bytes = fs::read(&first).unwrap();
    fs::write(&first, &bytes[..one_record]).unwrap();
    assert!(open_error(dir.path()).is_corruption());
}

#[test]
fn history_that_does_not_start_where_the_tables_end_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    write_segment(dir.path(), 1, &[2, 3]);
    assert!(open_error(dir.path()).is_corruption());
}

#[test]
fn sequence_numbers_stop_before_wrapping_around() {
    let dir = tempfile::tempdir().unwrap();
    let mut seeded = Manifest::empty(2);
    seeded.last_sequence = u64::MAX - 2;
    seeded.wal_segments = vec![1];
    WalWriter::create(&wal_path(dir.path(), 1), SyncPolicy::Always).unwrap();
    seeded.store(dir.path()).unwrap();

    let db = open(dir.path());
    db.put(b"last", b"v").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(u64::MAX - 1));
    assert!(matches!(
        db.put(b"over", b"v"),
        Err(Error::SequenceExhausted)
    ));
    drop(db);
    let db = open(dir.path());
    assert_eq!(db.get(b"last").unwrap(), Some(b"v".to_vec()));
    assert_eq!(db.get(b"over").unwrap(), None);
}

// --------------------------------------------------------------- tombstones

#[test]
fn deleted_keys_stay_deleted_through_every_flush_and_restart_boundary() {
    // Each digit places one operation: where the delete lands relative to the
    // value, the flushes and the restarts.
    for plan in 0..16u8 {
        let flush_value = plan & 1 != 0;
        let restart_before_delete = plan & 2 != 0;
        let flush_delete = plan & 4 != 0;
        let restart_after = plan & 8 != 0;

        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        db.put(b"victim", b"old").unwrap();
        db.put(b"keeper", b"kept").unwrap();
        if flush_value {
            db.flush().unwrap();
        }
        if restart_before_delete {
            drop(db);
            db = open(dir.path());
        }
        db.delete(b"victim").unwrap();
        if flush_delete {
            db.flush().unwrap();
        }
        // Unrelated tables piled on top must not disturb the tombstone.
        for round in 0..3 {
            db.put(format!("other{round}").as_bytes(), b"x").unwrap();
            db.flush().unwrap();
            assert_eq!(db.get(b"victim").unwrap(), None, "plan {plan}");
        }
        if restart_after {
            drop(db);
            db = open(dir.path());
        }
        assert_eq!(db.get(b"victim").unwrap(), None, "plan {plan}");
        assert_eq!(db.get(b"keeper").unwrap(), Some(b"kept".to_vec()));
    }
}

#[test]
fn tombstones_are_persisted_and_never_discarded() {
    // The property a future compaction has to start from: every delete is on
    // disk as a tombstone, newer than the value it hides, even when the key was
    // never written.
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    db.put(b"a", b"1").unwrap(); // sequence 1
    db.flush().unwrap();
    db.delete(b"a").unwrap(); // sequence 2
    db.delete(b"never-written").unwrap(); // sequence 3
    db.flush().unwrap();
    for i in 0..5 {
        db.put(format!("z{i}").as_bytes(), b"x").unwrap();
        db.flush().unwrap();
    }
    drop(db);
    drop(open(dir.path()));

    let mut tombstones = Vec::new();
    let mut old_values = Vec::new();
    for record in &manifest(dir.path()).tables {
        let table = SsTable::open(&sst_path(dir.path(), record.number)).unwrap();
        for entry in table.iter().map(Result::unwrap) {
            match entry.entry {
                Entry::Delete => tombstones.push((entry.key, entry.sequence)),
                Entry::Put(_) if entry.key == b"a" => old_values.push(entry.sequence),
                Entry::Put(_) => {}
            }
        }
    }
    assert_eq!(
        tombstones,
        vec![(b"a".to_vec(), 2), (b"never-written".to_vec(), 3)]
    );
    assert_eq!(old_values, vec![1], "the shadowed value is still on disk");
}

// ----------------------------------------------------------------- manifest

#[test]
fn manifest_records_ids_names_levels_ranges_segments_and_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    db.put(b"m", b"1").unwrap();
    db.put(b"c", b"2").unwrap();
    db.put(b"x", b"3").unwrap();
    db.flush().unwrap();
    db.delete(b"b").unwrap();
    db.put(b"d", b"4").unwrap();
    db.flush().unwrap();
    db.put(b"tail", b"5").unwrap();
    drop(db);

    let manifest = manifest(dir.path());
    let bytes = fs::read(Manifest::path(dir.path())).unwrap();
    assert_eq!(bytes[4..8], FORMAT_VERSION.to_le_bytes());
    assert_eq!(manifest.last_sequence, 5);

    let summary: Vec<_> = manifest
        .tables
        .iter()
        .map(|t| {
            (
                t.level,
                t.min_key.clone(),
                t.max_key.clone(),
                t.min_sequence,
                t.max_sequence,
                t.entry_count,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (0, b"c".to_vec(), b"x".to_vec(), 1, 3, 3),
            (0, b"b".to_vec(), b"d".to_vec(), 4, 5, 2),
        ]
    );
    for table in &manifest.tables {
        let path = dir.path().join(table.file_name());
        assert_eq!(fs::metadata(path).unwrap().len(), table.file_size);
    }
    let on_disk: Vec<u64> = list_wal_files(dir.path())
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(manifest.wal_segments, on_disk);
    assert!(manifest
        .wal_segments
        .iter()
        .chain(manifest.tables.iter().map(|t| &t.number))
        .all(|&n| n < manifest.next_file_number));
}

#[test]
fn missing_active_wal_segment_is_corruption_not_an_empty_log() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"a", b"1").unwrap();
    }
    let segment = wal_path(dir.path(), manifest(dir.path()).wal_segments[0]);
    fs::remove_file(segment).unwrap();
    let err = open_error(dir.path());
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn unlisted_wal_holding_data_is_corruption_and_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()));
    write_segment(dir.path(), 50, &[1]);
    let before = directory_image(dir.path());
    assert!(open_error(dir.path()).is_corruption());
    assert_eq!(directory_image(dir.path()), before);
}

#[test]
fn a_failed_open_changes_nothing_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"b", b"2").unwrap();
        db.put(b"c", b"3").unwrap();
    }
    // Things recovery would normally clean up...
    let table = sst_path(dir.path(), manifest(dir.path()).tables[0].number);
    fs::copy(&table, sst_path(dir.path(), 90)).unwrap();
    fs::write(dir.path().join("000091.sst.tmp"), b"partial").unwrap();
    // ...and damage in the middle of the live log.
    let segment = wal_path(dir.path(), manifest(dir.path()).wal_segments[0]);
    let mut bytes = fs::read(&segment).unwrap();
    bytes[27] ^= 0xFF;
    fs::write(&segment, bytes).unwrap();

    let before = directory_image(dir.path());
    assert!(open_error(dir.path()).is_corruption());
    assert_eq!(directory_image(dir.path()), before);
}

#[test]
fn a_partially_published_table_is_never_read() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"k", b"committed").unwrap();
        db.flush().unwrap();
    }
    // A complete table holding different data, but not in the manifest, under
    // both a temporary and a final name.
    let donor = tempfile::tempdir().unwrap();
    {
        let db = open(donor.path());
        db.put(b"k", b"unpublished").unwrap();
        db.put(b"ghost", b"boo").unwrap();
        db.flush().unwrap();
    }
    let source = sst_path(donor.path(), manifest(donor.path()).tables[0].number);
    fs::copy(&source, sst_path(dir.path(), 40)).unwrap();
    fs::copy(&source, dir.path().join("000041.sst.tmp")).unwrap();

    let db = open(dir.path());
    assert_eq!(db.get(b"k").unwrap(), Some(b"committed".to_vec()));
    assert_eq!(db.get(b"ghost").unwrap(), None);
    assert!(!sst_path(dir.path(), 40).exists());
}

#[test]
fn repeated_recovery_changes_neither_contents_nor_bytes() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.delete(b"a").unwrap();
        db.put(b"b", b"2").unwrap();
    }
    // Leave a torn tail for the first recovery to deal with.
    let segment = wal_path(dir.path(), manifest(dir.path()).wal_segments[0]);
    let mut bytes = fs::read(&segment).unwrap();
    bytes.extend_from_slice(b"STKV\x02\x01");
    fs::write(&segment, bytes).unwrap();

    let first = open(dir.path());
    assert_eq!(first.recovery_info().torn_tail_bytes_discarded, 6);
    drop(first);
    let settled = directory_image(dir.path());
    for _ in 0..5 {
        let db = open(dir.path());
        assert_eq!(db.recovery_info().torn_tail_bytes_discarded, 0);
        assert_eq!(db.get(b"a").unwrap(), None);
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
        assert_eq!(db.last_sequence().unwrap(), Some(3));
        drop(db);
        assert_eq!(directory_image(dir.path()), settled);
    }
}
