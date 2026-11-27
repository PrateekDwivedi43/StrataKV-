//! Property-based tests against an in-memory reference model.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use proptest::prelude::*;
use strata_kv::manifest::Manifest;
use strata_kv::wal::wal_path;
use strata_kv::{Options, StrataKV};

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

const KEYS: u8 = 6;

#[derive(Debug, Clone)]
enum Operation {
    Put(u8, Vec<u8>),
    Delete(u8),
    Flush,
    Reopen,
}

fn operation() -> impl Strategy<Value = Operation> {
    prop_oneof![
        5 => (0..KEYS, proptest::collection::vec(any::<u8>(), 0..24))
            .prop_map(|(k, v)| Operation::Put(k, v)),
        3 => (0..KEYS).prop_map(Operation::Delete),
        1 => Just(Operation::Flush),
        1 => Just(Operation::Reopen),
    ]
}

fn key(k: u8) -> Vec<u8> {
    // Includes the empty key.
    vec![b'k'; usize::from(k)]
}

fn open(dir: &Path, flush_bytes: usize) -> StrataKV {
    let options = Options {
        memtable_flush_bytes: flush_bytes,
        ..Options::default()
    };
    StrataKV::open(dir, options).unwrap()
}

/// Apply the operations, returning the database and the model after every write.
fn apply(dir: &Path, flush_bytes: usize, operations: &[Operation]) -> (StrataKV, Vec<Model>) {
    let mut db = open(dir, flush_bytes);
    let mut history = vec![Model::new()];
    for op in operations {
        let mut next = history[history.len() - 1].clone();
        match op {
            Operation::Put(k, v) => {
                db.put(&key(*k), v).unwrap();
                next.insert(key(*k), v.clone());
                history.push(next);
            }
            Operation::Delete(k) => {
                db.delete(&key(*k)).unwrap();
                next.remove(&key(*k));
                history.push(next);
            }
            Operation::Flush => db.flush().unwrap(),
            Operation::Reopen => {
                drop(db);
                db = open(dir, flush_bytes);
            }
        }
    }
    (db, history)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn engine_matches_the_model_after_every_operation(
        flush_bytes in 80usize..2000,
        operations in proptest::collection::vec(operation(), 1..60),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path(), flush_bytes);
        let mut model = Model::new();
        let mut writes = 0u64;
        for op in &operations {
            match op {
                Operation::Put(k, v) => {
                    db.put(&key(*k), v).unwrap();
                    model.insert(key(*k), v.clone());
                    writes += 1;
                }
                Operation::Delete(k) => {
                    db.delete(&key(*k)).unwrap();
                    model.remove(&key(*k));
                    writes += 1;
                }
                Operation::Flush => db.flush().unwrap(),
                Operation::Reopen => {
                    drop(db);
                    db = open(dir.path(), flush_bytes);
                }
            }
            for k in 0..KEYS {
                prop_assert_eq!(db.get(&key(k)).unwrap(), model.get(&key(k)).cloned());
            }
            prop_assert_eq!(db.last_sequence().unwrap().unwrap_or(0), writes);
        }
    }

    #[test]
    fn a_damaged_byte_never_produces_wrong_data(
        flush_bytes in 80usize..800,
        operations in proptest::collection::vec(operation(), 1..40),
        file_choice in any::<prop::sample::Index>(),
        byte_choice in any::<prop::sample::Index>(),
        mask in 1u8..=255,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (db, history) = apply(dir.path(), flush_bytes, &operations);
        drop(db);
        let expected = &history[history.len() - 1];

        let mut files: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| fs::metadata(p).unwrap().len() > 0)
            .collect();
        files.sort();
        let target = &files[file_choice.index(files.len())];
        let mut bytes = fs::read(target).unwrap();
        let at = byte_choice.index(bytes.len());
        bytes[at] ^= mask;
        fs::write(target, bytes).unwrap();

        let options = Options { memtable_flush_bytes: 64 * 1024 * 1024, ..Options::default() };
        match StrataKV::open(dir.path(), options) {
            Err(err) => prop_assert!(err.is_corruption(), "{}", err),
            // Data blocks are verified lazily, so the damage may surface on read.
            Ok(db) => {
                let mut reported = false;
                for k in 0..KEYS {
                    match db.get(&key(k)) {
                        Ok(value) => prop_assert_eq!(value, expected.get(&key(k)).cloned()),
                        Err(err) => {
                            prop_assert!(err.is_corruption(), "{}", err);
                            reported = true;
                        }
                    }
                }
                // Only a table's data block can be damaged without failing open.
                prop_assert!(
                    !reported || target.extension().is_some_and(|e| e == "sst")
                );
            }
        }
    }

    #[test]
    fn cutting_the_active_log_yields_a_prefix_of_history(
        flush_bytes in 200usize..4000,
        operations in proptest::collection::vec(operation(), 1..40),
        cut in any::<prop::sample::Index>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (db, history) = apply(dir.path(), flush_bytes, &operations);
        drop(db);
        let manifest = Manifest::load(dir.path()).unwrap().unwrap();
        let segment = wal_path(dir.path(), manifest.wal_segments[0]);
        let bytes = fs::read(&segment).unwrap();
        let keep = cut.index(bytes.len() + 1);
        fs::write(&segment, &bytes[..keep]).unwrap();

        let db = open(dir.path(), flush_bytes);
        let sequence = db.last_sequence().unwrap().unwrap_or(0);
        // Nothing that reached a table can be lost, and nothing can be invented.
        prop_assert!(sequence >= manifest.last_sequence);
        prop_assert!((sequence as usize) < history.len());
        for k in 0..KEYS {
            prop_assert_eq!(
                db.get(&key(k)).unwrap(),
                history[sequence as usize].get(&key(k)).cloned()
            );
        }
    }
}
