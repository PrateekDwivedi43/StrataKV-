//! End-to-end tests: operations, restart, replay, torn tails and corruption.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use strata_kv::memtable::Entry;
use strata_kv::record::Record;
use strata_kv::wal::{list_wal_files, replay, wal_path, WalTail, WalWriter};
use strata_kv::{Error, Options, StrataKV, SyncPolicy};

fn open(dir: &Path) -> StrataKV {
    StrataKV::open(dir, Options::default()).unwrap()
}

fn only_wal(dir: &Path) -> PathBuf {
    let files = list_wal_files(dir).unwrap();
    assert_eq!(files.len(), 1, "expected exactly one WAL");
    files[0].1.clone()
}

#[test]
fn put_get_delete_and_update() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());

    assert_eq!(db.get(b"k").unwrap(), None);
    db.put(b"k", b"v1").unwrap();
    assert_eq!(db.get(b"k").unwrap(), Some(b"v1".to_vec()));
    db.put(b"k", b"v2").unwrap();
    assert_eq!(db.get(b"k").unwrap(), Some(b"v2".to_vec()));
    db.delete(b"k").unwrap();
    assert_eq!(db.get(b"k").unwrap(), None);
    db.put(b"k", b"v3").unwrap();
    assert_eq!(db.get(b"k").unwrap(), Some(b"v3".to_vec()));

    db.delete(b"never-existed").unwrap();
    assert_eq!(db.get(b"never-existed").unwrap(), None);
}

#[test]
fn empty_keys_and_values_work_and_differ_from_delete() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"", b"empty-key").unwrap();
        db.put(b"empty-value", b"").unwrap();
        db.put(b"", b"").unwrap();
        db.put(b"deleted", b"x").unwrap();
        db.delete(b"deleted").unwrap();
    }
    let db = open(dir.path());
    assert_eq!(db.get(b"").unwrap(), Some(Vec::new()));
    assert_eq!(db.get(b"empty-value").unwrap(), Some(Vec::new()));
    assert_eq!(db.get(b"deleted").unwrap(), None);
}

#[test]
fn data_survives_reopen_including_updates_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.put(b"a", b"updated").unwrap();
        db.delete(b"b").unwrap();
        db.put(b"c", b"3").unwrap();
        db.close().unwrap();
    }
    let db = open(dir.path());
    assert_eq!(db.get(b"a").unwrap(), Some(b"updated".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), None);
    assert_eq!(db.get(b"c").unwrap(), Some(b"3".to_vec()));

    let info = db.recovery_info();
    assert_eq!(info.wal_files, 1);
    assert_eq!(info.records_replayed, 5);
    assert_eq!(info.torn_tail_bytes_discarded, 0);
    assert_eq!(info.last_sequence, Some(5));
}

#[test]
fn fresh_database_has_no_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let info = db.recovery_info();
    assert_eq!(info.records_replayed, 0);
    assert_eq!(info.last_sequence, None);
    assert_eq!(db.last_sequence().unwrap(), None);
    assert!(db.snapshot().unwrap().is_empty());
}

#[test]
fn sequence_numbers_increase_and_continue_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"a", b"1").unwrap();
        assert_eq!(db.last_sequence().unwrap(), Some(1));
        db.put(b"b", b"2").unwrap();
        db.delete(b"a").unwrap();
        assert_eq!(db.last_sequence().unwrap(), Some(3));
    }
    {
        let db = open(dir.path());
        assert_eq!(db.last_sequence().unwrap(), Some(3));
        db.put(b"c", b"3").unwrap();
        assert_eq!(db.last_sequence().unwrap(), Some(4));
    }

    let replayed = replay(&only_wal(dir.path()), None, true).unwrap();
    let sequences: Vec<u64> = replayed.records.iter().map(|r| r.sequence).collect();
    assert_eq!(sequences, vec![1, 2, 3, 4]);
}

#[test]
fn snapshot_orders_keys_ascending_and_versions_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    db.put(b"b", b"b1").unwrap();
    db.put(b"a", b"a1").unwrap();
    db.put(b"b", b"b2").unwrap();
    db.delete(b"a").unwrap();

    let view: Vec<(Vec<u8>, u64, bool)> = db
        .snapshot()
        .unwrap()
        .into_iter()
        .map(|e| (e.key, e.sequence, matches!(e.entry, Entry::Delete)))
        .collect();
    assert_eq!(
        view,
        vec![
            (b"a".to_vec(), 4, true),
            (b"a".to_vec(), 2, false),
            (b"b".to_vec(), 3, false),
            (b"b".to_vec(), 1, false),
        ]
    );
}

#[test]
fn torn_trailing_record_is_truncated_and_earlier_writes_survive() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"one", b"1").unwrap();
        db.put(b"two", b"2").unwrap();
        db.put(b"three", b"3").unwrap();
    }
    let wal = only_wal(dir.path());
    let full = fs::read(&wal).unwrap();
    fs::write(&wal, &full[..full.len() - 4]).unwrap();

    let db = open(dir.path());
    assert_eq!(db.get(b"one").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"two").unwrap(), Some(b"2".to_vec()));
    assert_eq!(db.get(b"three").unwrap(), None);
    let info = db.recovery_info();
    assert!(info.torn_tail_bytes_discarded > 0);
    assert_eq!(info.records_replayed, 2);
    assert_eq!(info.last_sequence, Some(2));

    // The torn bytes are physically gone and the sequence is reused safely.
    let repaired = replay(&wal, None, false).unwrap();
    assert_eq!(repaired.tail, WalTail::Clean);
    db.put(b"four", b"4").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(3));
    drop(db);

    let db = open(dir.path());
    assert_eq!(db.get(b"four").unwrap(), Some(b"4".to_vec()));
    assert_eq!(db.get(b"three").unwrap(), None);
    assert_eq!(db.recovery_info().torn_tail_bytes_discarded, 0);
}

#[test]
fn zero_filled_tail_is_recovered_as_torn() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"k", b"v").unwrap();
    }
    let wal = only_wal(dir.path());
    let mut data = fs::read(&wal).unwrap();
    data.extend_from_slice(&[0u8; 64]);
    fs::write(&wal, data).unwrap();

    let db = open(dir.path());
    assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()));
    assert_eq!(db.recovery_info().torn_tail_bytes_discarded, 64);
}

#[test]
fn corruption_in_the_middle_of_the_wal_fails_open_and_leaves_file_untouched() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"one", b"1").unwrap();
        db.put(b"two", b"2").unwrap();
        db.put(b"three", b"3").unwrap();
    }
    let wal = only_wal(dir.path());
    let mut data = fs::read(&wal).unwrap();
    let first_len = Record::put(1, b"one".to_vec(), b"1".to_vec())
        .encode()
        .unwrap()
        .len();
    // Flip a payload byte of the second record.
    data[first_len + 30] ^= 0xFF;
    fs::write(&wal, &data).unwrap();

    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .expect("open must fail");
    assert!(err.is_corruption(), "{err}");
    match err {
        Error::Corruption { offset, .. } => assert_eq!(offset, first_len as u64),
        other => panic!("unexpected error {other}"),
    }
    assert_eq!(fs::read(&wal).unwrap(), data, "recovery must not modify it");
}

#[test]
fn damaged_final_record_with_full_length_is_corruption_not_a_torn_tail() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"one", b"1").unwrap();
        db.put(b"two", b"2").unwrap();
    }
    let wal = only_wal(dir.path());
    let mut data = fs::read(&wal).unwrap();
    let last = data.len() - 1;
    data[last] ^= 0x01; // checksum byte of the last record
    fs::write(&wal, data).unwrap();

    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .expect("open must fail");
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn corrupted_length_field_does_not_silently_drop_later_records() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = open(dir.path());
        db.put(b"one", b"1").unwrap();
        db.put(b"two", b"2").unwrap();
        db.put(b"three", b"3").unwrap();
    }
    let wal = only_wal(dir.path());
    let mut data = fs::read(&wal).unwrap();
    let first_len = Record::put(1, b"one".to_vec(), b"1".to_vec())
        .encode()
        .unwrap()
        .len();
    // key_len of record two, bytes 14..18 of its header: make it huge.
    data[first_len + 17] = 0x7F;
    fs::write(&wal, data).unwrap();

    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .expect("open must fail");
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn multiple_wal_files_are_replayed_in_order_and_appends_go_to_the_last() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = WalWriter::create(&wal_path(dir.path(), 1), SyncPolicy::Always).unwrap();
    first
        .append(&Record::put(1, b"a".to_vec(), b"1".to_vec()))
        .unwrap();
    first
        .append(&Record::put(2, b"b".to_vec(), b"2".to_vec()))
        .unwrap();
    let mut second = WalWriter::create(&wal_path(dir.path(), 2), SyncPolicy::Always).unwrap();
    second.append(&Record::delete(3, b"a".to_vec())).unwrap();
    drop((first, second));

    let db = open(dir.path());
    assert_eq!(db.recovery_info().wal_files, 2);
    assert_eq!(db.get(b"a").unwrap(), None);
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    db.put(b"c", b"3").unwrap();
    drop(db);

    let second_replay = replay(&wal_path(dir.path(), 2), Some(2), true).unwrap();
    assert_eq!(second_replay.records.len(), 2);
}

#[test]
fn torn_tail_in_an_older_wal_file_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let path1 = wal_path(dir.path(), 1);
    let mut first = WalWriter::create(&path1, SyncPolicy::Always).unwrap();
    first
        .append(&Record::put(1, b"a".to_vec(), b"1".to_vec()))
        .unwrap();
    let mut second = WalWriter::create(&wal_path(dir.path(), 2), SyncPolicy::Always).unwrap();
    second
        .append(&Record::put(2, b"b".to_vec(), b"2".to_vec()))
        .unwrap();
    drop((first, second));
    let data = fs::read(&path1).unwrap();
    fs::write(&path1, &data[..data.len() - 2]).unwrap();

    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .expect("open must fail");
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn sequence_regression_across_files_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = WalWriter::create(&wal_path(dir.path(), 1), SyncPolicy::Always).unwrap();
    first
        .append(&Record::put(5, b"a".to_vec(), b"1".to_vec()))
        .unwrap();
    let mut second = WalWriter::create(&wal_path(dir.path(), 2), SyncPolicy::Always).unwrap();
    second
        .append(&Record::put(5, b"b".to_vec(), b"2".to_vec()))
        .unwrap();
    drop((first, second));

    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .expect("open must fail");
    assert!(err.is_corruption(), "{err}");
}

#[test]
fn second_open_of_the_same_directory_is_rejected_until_the_first_closes() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .expect("second open must fail");
    assert!(matches!(err, Error::Locked(_)), "{err}");
    db.close().unwrap();
    open(dir.path());
}

#[test]
fn never_policy_with_flush_and_close_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        sync_policy: SyncPolicy::Never,
        ..Options::default()
    };
    {
        let db = StrataKV::open(dir.path(), options.clone()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"b", b"2").unwrap();
        db.close().unwrap();
    }
    let db = StrataKV::open(dir.path(), options).unwrap();
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
}

#[test]
fn oversized_key_is_rejected_without_consuming_a_sequence_or_breaking_the_db() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path());
    let huge = vec![0u8; strata_kv::record::MAX_KEY_LEN + 1];
    let err = db.put(&huge, b"v").unwrap_err();
    assert!(matches!(err, Error::Serialization(_)), "{err}");
    assert_eq!(db.last_sequence().unwrap(), None);
    db.put(b"ok", b"v").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(1));
}

#[test]
fn memtable_limit_rejects_writes_and_reads_still_work() {
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        max_memtable_bytes: 300,
        ..Options::default()
    };
    let db = StrataKV::open(dir.path(), options).unwrap();
    db.put(b"a", b"1").unwrap();
    let err = db.put(b"b", &[0u8; 400]).unwrap_err();
    assert!(matches!(err, Error::MemTableFull { limit: 300 }), "{err}");
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), None);
}

#[test]
fn invalid_configuration_is_reported() {
    let dir = tempfile::tempdir().unwrap();

    let zero = Options {
        max_memtable_bytes: 0,
        ..Options::default()
    };
    let err = StrataKV::open(dir.path(), zero).err().unwrap();
    assert!(matches!(err, Error::InvalidConfig(_)), "{err}");

    let missing = dir.path().join("does-not-exist");
    let no_create = Options {
        create_if_missing: false,
        ..Options::default()
    };
    let err = StrataKV::open(&missing, no_create).err().unwrap();
    assert!(matches!(err, Error::InvalidConfig(_)), "{err}");

    let file = dir.path().join("plain-file");
    fs::write(&file, b"x").unwrap();
    let err = StrataKV::open(&file, Options::default()).err().unwrap();
    assert!(matches!(err, Error::InvalidConfig(_)), "{err}");
}

#[test]
fn creates_missing_directory_hierarchy() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("a").join("b");
    let db = StrataKV::open(&nested, Options::default()).unwrap();
    db.put(b"k", b"v").unwrap();
    assert!(nested.is_dir());
}

#[test]
fn concurrent_writers_get_unique_ordered_sequences_and_all_data_survives() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(open(dir.path()));

    let handles: Vec<_> = (0..4)
        .map(|t| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                for i in 0..50 {
                    let key = format!("t{t}-k{i}");
                    db.put(key.as_bytes(), key.as_bytes()).unwrap();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(db.last_sequence().unwrap(), Some(200));
    drop(db);

    let db = open(dir.path());
    for t in 0..4 {
        for i in 0..50 {
            let key = format!("t{t}-k{i}");
            assert_eq!(db.get(key.as_bytes()).unwrap(), Some(key.into_bytes()));
        }
    }
    let replayed = replay(&only_wal(dir.path()), None, true).unwrap();
    assert!(replayed
        .records
        .windows(2)
        .all(|w| w[0].sequence + 1 == w[1].sequence));
}
