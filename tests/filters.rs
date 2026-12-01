//! Bloom filters, the sparse index, read metrics and format compatibility.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use proptest::prelude::*;
use strata_kv::manifest::{Manifest, TableRecord};
use strata_kv::memtable::{Entry, Lookup};
use strata_kv::sstable::{sst_path, SsTable, SsTableBuilder, TableOptions};
use strata_kv::{Error, Options, StrataKV, SyncPolicy};

const BIG: usize = 64 * 1024 * 1024;

fn options(rate: Option<f64>, block_bytes: usize) -> Options {
    Options {
        // Dataset construction does not test WAL durability.
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: BIG,
        bloom_false_positive_rate: rate,
        table_block_bytes: block_bytes,
        ..Options::default()
    }
}

/// Keys are even numbers, so odd numbers are absent yet inside the key range.
fn key(i: u64) -> Vec<u8> {
    format!("key{i:08}").into_bytes()
}

fn value(i: u64) -> Vec<u8> {
    format!("value-{i}-{}", "v".repeat(40)).into_bytes()
}

/// `tables` tables whose key ranges all overlap: table `t` holds keys `2i` with
/// `i % tables == t`.
fn overlapping(dir: &Path, rate: Option<f64>, tables: u64, per_table: u64) -> StrataKV {
    let db = StrataKV::open(dir, options(rate, 4096)).unwrap();
    for t in 0..tables {
        for j in 0..per_table {
            let i = j * tables + t;
            db.put(&key(2 * i), &value(i)).unwrap();
        }
        db.flush().unwrap();
    }
    assert_eq!(db.table_count().unwrap() as u64, tables);
    db
}

fn table_paths(dir: &Path) -> Vec<PathBuf> {
    Manifest::load(dir)
        .unwrap()
        .unwrap()
        .tables
        .iter()
        .map(|t| sst_path(dir, t.number))
        .collect()
}

fn build_table(path: &Path, options: TableOptions, keys: u64) -> SsTable {
    let mut builder = SsTableBuilder::create_with(path, options).unwrap();
    for i in 0..keys {
        builder
            .add(&key(2 * i), i + 1, &Entry::Put(value(i)))
            .unwrap();
    }
    builder.finish().unwrap();
    SsTable::open(path).unwrap()
}

// ------------------------------------------------------- no false negatives

#[test]
fn every_stored_key_passes_its_table_filter() {
    let dir = tempfile::tempdir().unwrap();
    for (n, rate) in [0.5, 0.1, 0.01, 0.001, 1e-9].into_iter().enumerate() {
        let table = build_table(
            &sst_path(dir.path(), n as u64 + 1),
            TableOptions {
                block_bytes: 256,
                bloom_false_positive_rate: Some(rate),
            },
            3000,
        );
        let filter = table.filter().unwrap();
        assert_eq!(filter.key_count(), 3000);
        for i in 0..3000 {
            assert!(filter.may_contain(&key(2 * i)), "rate {rate} key {i}");
            assert_eq!(
                table.get(&key(2 * i), u64::MAX).unwrap(),
                Lookup::Found(value(i))
            );
        }
    }
}

#[test]
fn tombstoned_and_multi_version_keys_are_in_the_filter_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = sst_path(dir.path(), 1);
    let mut builder = SsTableBuilder::create(&path).unwrap();
    builder.add(b"", 9, &Entry::Delete).unwrap();
    builder.add(b"deleted", 8, &Entry::Delete).unwrap();
    for seq in (1..=5).rev() {
        builder
            .add(b"versions", seq, &Entry::Put(vec![seq as u8]))
            .unwrap();
    }
    builder.finish().unwrap();
    let table = SsTable::open(&path).unwrap();

    assert_eq!(table.filter().unwrap().key_count(), 3);
    assert_eq!(table.get(b"", u64::MAX).unwrap(), Lookup::Deleted);
    assert_eq!(table.get(b"deleted", u64::MAX).unwrap(), Lookup::Deleted);
    assert_eq!(table.get(b"versions", 3).unwrap(), Lookup::Found(vec![3]));
    // Present, but with no version old enough: not a filter false positive.
    assert_eq!(table.get(b"versions", 0).unwrap(), Lookup::NotFound);
    assert_eq!(table.metrics().filter_false_positives, 0);
}

#[test]
fn a_filtered_tombstone_still_hides_an_older_table() {
    for rate in [None, Some(0.5), Some(0.001)] {
        let dir = tempfile::tempdir().unwrap();
        let db = StrataKV::open(dir.path(), options(rate, 4096)).unwrap();
        for i in 0..500 {
            db.put(&key(i), b"old").unwrap();
        }
        db.flush().unwrap();
        for i in 0..500 {
            db.delete(&key(i)).unwrap();
        }
        db.flush().unwrap();
        drop(db);
        let db = StrataKV::open(dir.path(), options(rate, 4096)).unwrap();
        for i in 0..500 {
            assert_eq!(db.get(&key(i)).unwrap(), None, "{rate:?} {i}");
        }
        // The newer table answered every lookup; the older one was never asked.
        assert_eq!(db.metrics().table_lookups, 500);
    }
}

// ------------------------------------------------------------ read reduction

#[test]
fn filters_remove_most_unnecessary_block_reads() {
    const TABLES: u64 = 10;
    const PER_TABLE: u64 = 500;
    const ABSENT: u64 = 4000;
    // Keys 2i+1 for i well inside every table's range.
    let absent = |n: u64| key(2 * (TABLES + n) + 1);

    let measure = |rate| {
        let dir = tempfile::tempdir().unwrap();
        let db = overlapping(dir.path(), rate, TABLES, PER_TABLE);
        for n in 0..ABSENT {
            assert_eq!(db.get(&absent(n)).unwrap(), None);
        }
        let missing = db.metrics();
        for i in 0..TABLES * PER_TABLE {
            assert_eq!(db.get(&key(2 * i)).unwrap(), Some(value(i)));
        }
        (missing, db.metrics().since(&missing))
    };

    let (plain_missing, plain_present) = measure(None);
    assert_eq!(plain_missing.block_reads, ABSENT * TABLES);
    assert_eq!(plain_missing.filter_checks, 0);

    let (missing, present) = measure(Some(0.01));
    assert_eq!(missing.filter_checks, ABSENT * TABLES);
    // About 1 % of the unfiltered reads remain.
    assert!(missing.block_reads < ABSENT * TABLES / 50, "{missing:?}");
    assert_eq!(missing.block_reads, missing.filter_false_positives);
    let observed = missing.observed_false_positive_rate().unwrap();
    assert!((0.005..0.02).contains(&observed), "{observed}");

    // Every present key still costs its one necessary read, plus false
    // positives from newer tables.
    let gets = TABLES * PER_TABLE;
    assert_eq!(present.block_reads, gets + present.filter_false_positives);
    assert!(present.block_reads < gets * 11 / 10, "{present:?}");
    assert!(plain_present.block_reads > gets * 4, "{plain_present:?}");
}

// ------------------------------------------------------------------ metrics

#[test]
fn counters_describe_each_kind_of_lookup_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let db = overlapping(dir.path(), Some(1e-9), 1, 1000);
    let table = SsTable::open(&table_paths(dir.path())[0]).unwrap();
    let blocks: Vec<u32> = table.index_entries().map(|(_, _, len)| len).collect();
    let delta = |action: &dyn Fn()| {
        let before = db.metrics();
        action();
        db.metrics().since(&before)
    };

    let found = delta(&|| assert!(db.get(&key(0)).unwrap().is_some()));
    assert_eq!(found.gets, 1);
    assert_eq!(found.table_lookups, 1);
    assert_eq!((found.filter_checks, found.filter_positives), (1, 1));
    assert_eq!((found.index_lookups, found.block_reads), (1, 1));
    assert_eq!(found.block_bytes_read, u64::from(blocks[0]));
    assert_eq!(found.filter_false_positives, 0);
    assert_eq!(found.lookups_avoided(), 0);

    let filtered = delta(&|| assert!(db.get(&key(1)).unwrap().is_none()));
    assert_eq!((filtered.filter_checks, filtered.filter_negatives), (1, 1));
    assert_eq!((filtered.index_lookups, filtered.block_reads), (0, 0));
    assert_eq!(filtered.lookups_avoided(), 1);

    let outside = delta(&|| assert!(db.get(b"zzz").unwrap().is_none()));
    assert_eq!(outside.range_rejections, 1);
    assert_eq!((outside.filter_checks, outside.block_reads), (0, 0));

    db.put(b"in-memory", b"1").unwrap();
    let memory = delta(&|| assert!(db.get(b"in-memory").unwrap().is_some()));
    assert_eq!((memory.gets, memory.table_lookups), (1, 0));
}

#[test]
fn counter_identities_hold_after_concurrent_reads() {
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(overlapping(dir.path(), Some(0.1), 5, 200));
    let handles: Vec<_> = (0..4u64)
        .map(|t| {
            let db = Arc::clone(&db);
            thread::spawn(move || {
                for n in 0..1000u64 {
                    let k = (t * 7 + n * 3) % 2100;
                    let expected = (k % 2 == 0 && k / 2 < 1000).then(|| value(k / 2));
                    assert_eq!(db.get(&key(k)).unwrap(), expected);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    let m = db.metrics();
    assert_eq!(m.gets, 4000);
    assert_eq!(m.filter_checks, m.filter_positives + m.filter_negatives);
    assert_eq!(
        m.table_lookups,
        m.range_rejections + m.filter_negatives + m.index_lookups
    );
    assert_eq!(m.index_lookups, m.block_reads);
    assert!(m.filter_false_positives <= m.filter_positives);
}

// ------------------------------------------------------------- sparse index

#[test]
fn block_size_controls_index_density_and_memory() {
    let dir = tempfile::tempdir().unwrap();
    let mut previous: Option<(usize, usize)> = None;
    for (n, block_bytes) in [256usize, 1024, 4096, 16384].into_iter().enumerate() {
        let table = build_table(
            &sst_path(dir.path(), n as u64 + 1),
            TableOptions {
                block_bytes,
                bloom_false_positive_rate: None,
            },
            2000,
        );
        let entries: Vec<(Vec<u8>, u64, u32)> = table
            .index_entries()
            .map(|(k, o, l)| (k.to_vec(), o, l))
            .collect();
        assert_eq!(entries.len(), table.block_count());
        assert!(entries.len() < 2000, "the index is sparse");
        // Blocks are contiguous and close once they reach the target size.
        for pair in entries.windows(2) {
            assert_eq!(pair[0].1 + u64::from(pair[0].2), pair[1].1);
            assert!(pair[0].2 as usize >= block_bytes);
            assert!((pair[0].2 as usize) < block_bytes + 200);
        }

        let memory = table.memory();
        assert_eq!(memory.filter_bytes, 0);
        let key_bytes: usize = entries.iter().map(|(k, _, _)| k.len()).sum();
        let fixed = (memory.index_bytes - key_bytes) / entries.len();
        assert_eq!(
            memory.index_bytes,
            key_bytes + fixed * entries.len(),
            "a constant per block plus its key"
        );
        assert!((32..=64).contains(&fixed), "{fixed}");
        if let Some((blocks, bytes)) = previous {
            assert!(entries.len() < blocks && memory.index_bytes < bytes);
        }
        previous = Some((entries.len(), memory.index_bytes));

        // One block per lookup, whatever the block size.
        for i in (0..2000).step_by(37) {
            assert_eq!(
                table.get(&key(2 * i), u64::MAX).unwrap(),
                Lookup::Found(value(i))
            );
        }
        let m = table.metrics();
        assert_eq!(m.block_reads, m.index_lookups);
    }
}

#[test]
fn database_reports_filter_and_index_memory() {
    let dir = tempfile::tempdir().unwrap();
    let db = overlapping(dir.path(), Some(0.01), 4, 1000);
    let memory = db.table_memory().unwrap();
    // 1000 keys at 1 % is 9592 bits.
    assert_eq!(memory.filter_bytes, 4 * 1199);
    assert!(memory.index_bytes > 0);
    assert_eq!(memory.total(), memory.index_bytes + memory.filter_bytes);
}

// ------------------------------------------------ configuration and formats

#[test]
fn invalid_read_options_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    for (rate, block) in [
        (Some(0.0), 4096),
        (Some(0.9), 4096),
        (Some(f64::NAN), 4096),
        (None, 0),
        (None, 63),
        (None, 65 * 1024 * 1024),
    ] {
        let err = StrataKV::open(dir.path(), options(rate, block))
            .err()
            .unwrap();
        assert!(
            matches!(err, Error::InvalidConfig(_)),
            "{rate:?} {block} {err}"
        );
    }
}

#[test]
fn options_only_affect_new_tables() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = StrataKV::open(dir.path(), options(Some(0.01), 4096)).unwrap();
        db.put(&key(0), b"filtered").unwrap();
        db.put(&key(10), b"filtered").unwrap();
        db.flush().unwrap();
    }
    {
        let db = StrataKV::open(dir.path(), options(None, 128)).unwrap();
        db.put(&key(2), b"plain").unwrap();
        db.put(&key(8), b"plain").unwrap();
        db.flush().unwrap();
    }
    let db = StrataKV::open(dir.path(), options(Some(0.5), 4096)).unwrap();
    let tables: Vec<SsTable> = table_paths(dir.path())
        .iter()
        .map(|p| SsTable::open(p).unwrap())
        .collect();
    assert!(tables[0].filter().is_some());
    assert!(tables[1].filter().is_none());
    for i in [0, 10] {
        assert_eq!(db.get(&key(i)).unwrap(), Some(b"filtered".to_vec()));
    }
    for i in [2, 8] {
        assert_eq!(db.get(&key(i)).unwrap(), Some(b"plain".to_vec()));
    }
}

#[test]
fn a_damaged_filter_fails_the_open() {
    let dir = tempfile::tempdir().unwrap();
    drop(overlapping(dir.path(), Some(0.01), 1, 100));
    let path = table_paths(dir.path())[0].clone();
    let bytes = fs::read(&path).unwrap();
    let start = bytes.windows(4).position(|w| w == b"STKB").unwrap();
    // Clearing bits would cause false negatives if it went unnoticed.
    let mut damaged = bytes.clone();
    damaged[start + 24..start + 56].fill(0);
    assert_ne!(damaged, bytes);
    fs::write(&path, damaged).unwrap();
    let err = StrataKV::open(dir.path(), Options::default())
        .err()
        .unwrap();
    assert!(err.is_corruption(), "{err}");
}

/// Written by the Phase 3 build, before filters existed.
const V1_FIXTURE: &[u8] = include_bytes!("fixtures/table_v1.sst");

fn v1_value(i: u64) -> Vec<u8> {
    format!("value-{i}-{}", "x".repeat(40)).into_bytes()
}

#[test]
fn version_1_tables_remain_readable() {
    let dir = tempfile::tempdir().unwrap();
    let path = sst_path(dir.path(), 1);
    fs::write(&path, V1_FIXTURE).unwrap();
    let table = SsTable::open(&path).unwrap();

    assert_eq!(table.format_version(), 1);
    assert!(table.filter().is_none());
    assert!(table.block_count() > 1);
    assert_eq!(table.iter().map(Result::unwrap).count(), 205);
    let get = |k: &[u8], s| table.get(k, s).unwrap();
    assert_eq!(get(b"", u64::MAX), Lookup::Found(b"empty-key".to_vec()));
    assert_eq!(get(b"apple", u64::MAX), Lookup::Found(b"new".to_vec()));
    assert_eq!(get(b"apple", 4), Lookup::Found(b"old".to_vec()));
    assert_eq!(get(b"banana", u64::MAX), Lookup::Deleted);
    assert_eq!(get(b"cherry", u64::MAX), Lookup::Found(Vec::new()));
    for i in 0..200 {
        let k = format!("key{i:04}");
        assert_eq!(get(k.as_bytes(), u64::MAX), Lookup::Found(v1_value(i)));
    }
    assert_eq!(get(b"blueberry", u64::MAX), Lookup::NotFound);
}

#[test]
fn damaged_version_1_tables_are_still_detected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.sst");
    for index in (0..V1_FIXTURE.len())
        .step_by(7)
        .chain(V1_FIXTURE.len() - 40..V1_FIXTURE.len())
    {
        let mut damaged = V1_FIXTURE.to_vec();
        damaged[index] ^= 0x01;
        fs::write(&path, damaged).unwrap();
        let detected = match SsTable::open(&path) {
            Err(err) => err.is_corruption(),
            Ok(table) => table.iter().any(|e| e.is_err()),
        };
        assert!(detected, "flip at byte {index}");
    }
}

#[test]
fn a_database_can_mix_old_and_new_tables() {
    let dir = tempfile::tempdir().unwrap();
    drop(StrataKV::open(dir.path(), options(Some(0.01), 4096)).unwrap());
    // Install the old table as a database written by the previous version would
    // list it.
    let mut manifest = Manifest::load(dir.path()).unwrap().unwrap();
    let number = manifest.next_file_number;
    let path = sst_path(dir.path(), number);
    fs::write(&path, V1_FIXTURE).unwrap();
    let props = SsTable::open(&path).unwrap().properties().clone();
    manifest.next_file_number = number + 1;
    manifest.last_sequence = props.max_sequence;
    manifest.tables.push(TableRecord {
        number,
        level: 0,
        file_size: props.file_size,
        entry_count: props.entry_count,
        min_sequence: props.min_sequence,
        max_sequence: props.max_sequence,
        min_key: props.min_key,
        max_key: props.max_key,
    });
    manifest.store(dir.path()).unwrap();

    let db = StrataKV::open(dir.path(), options(Some(0.01), 4096)).unwrap();
    db.put(b"apple", b"newest").unwrap();
    db.delete(b"key0007").unwrap();
    db.put(b"mango", b"fruit").unwrap();
    db.flush().unwrap();
    assert_eq!(db.table_count().unwrap(), 2);
    assert_eq!(db.get(b"apple").unwrap(), Some(b"newest".to_vec()));
    assert_eq!(db.get(b"key0007").unwrap(), None);
    assert_eq!(db.get(b"key0008").unwrap(), Some(v1_value(8)));
    assert_eq!(db.get(b"banana").unwrap(), None);
    assert_eq!(db.get(b"mango").unwrap(), Some(b"fruit".to_vec()));
}

// ----------------------------------------------------------------- property

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    /// Filters and block size change the cost of a read, never its result.
    #[test]
    fn every_read_configuration_returns_the_same_data(
        rate in prop_oneof![Just(None), (1e-6f64..=0.5).prop_map(Some)],
        block_bytes in 64usize..2048,
        writes in proptest::collection::vec(
            (proptest::collection::vec(any::<u8>(), 0..6), any::<Option<u8>>(), any::<bool>()),
            1..120,
        ),
        probes in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..6), 0..40),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = StrataKV::open(dir.path(), options(rate, block_bytes)).unwrap();
        let mut model = BTreeMap::new();
        for (k, v, flush) in &writes {
            match v {
                Some(v) => {
                    db.put(k, &[*v]).unwrap();
                    model.insert(k.clone(), vec![*v]);
                }
                None => {
                    db.delete(k).unwrap();
                    model.remove(k);
                }
            }
            if *flush {
                db.flush().unwrap();
            }
        }
        db.flush().unwrap();
        drop(db);
        let db = StrataKV::open(dir.path(), options(rate, block_bytes)).unwrap();
        for k in writes.iter().map(|(k, _, _)| k).chain(&probes) {
            prop_assert_eq!(db.get(k).unwrap(), model.get(k).cloned());
        }
    }
}
