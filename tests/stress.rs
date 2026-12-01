//! Robustness and stress tests.
//!
//! The corruption sweeps run with the normal test suite. The long ones are
//! ignored by default:
//!
//! ```text
//! cargo test --release --test stress -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `STRATA_STRESS=N` multiplies their size.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use strata_kv::manifest::Manifest;
use strata_kv::{CompactionOptions, Error, Options, StrataKV, SyncPolicy};

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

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

fn scale() -> u64 {
    std::env::var("STRATA_STRESS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

fn key(n: u64) -> Vec<u8> {
    format!("key{n:08}").into_bytes()
}

fn open(dir: &Path) -> strata_kv::Result<StrataKV> {
    StrataKV::open(dir, Options::default())
}

// ------------------------------------------------------- damaged files

/// A small database with two tables, deletes, and records still in the log.
/// Returns the state after every write; `states[n]` follows sequence `n`.
fn small_database(dir: &Path) -> Vec<Model> {
    let db = open(dir).unwrap();
    let mut states = vec![Model::new()];
    let mut put = |db: &StrataKV, k: u64, v: Option<&str>| {
        let mut next = states[states.len() - 1].clone();
        match v {
            Some(v) => {
                db.put(&key(k), v.as_bytes()).unwrap();
                next.insert(key(k), v.into());
            }
            None => {
                db.delete(&key(k)).unwrap();
                next.remove(&key(k));
            }
        }
        states.push(next);
    };
    for k in 0..6 {
        put(&db, k, Some("first"));
    }
    db.flush().unwrap();
    put(&db, 1, Some("second"));
    put(&db, 2, None);
    db.flush().unwrap();
    put(&db, 3, Some("in the log"));
    put(&db, 4, None);
    put(&db, 7, Some(""));
    states
}

fn image(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().into_string().unwrap(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

fn restore(dir: &Path, files: &[(String, Vec<u8>)]) {
    for entry in fs::read_dir(dir).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    for (name, bytes) in files {
        fs::write(dir.join(name), bytes).unwrap();
    }
}

/// Reads must be right, or fail saying the data is damaged.
fn assert_correct_or_reported(db: &StrataKV, expected: &Model, context: &str) {
    for k in 0..9 {
        match db.get(&key(k)) {
            Ok(value) => assert_eq!(value, expected.get(&key(k)).cloned(), "{context} key {k}"),
            Err(err) => assert!(err.is_corruption(), "{context}: {err}"),
        }
    }
}

#[test]
fn every_single_byte_of_every_file_can_be_damaged_safely() {
    let dir = tempfile::tempdir().unwrap();
    let states = small_database(dir.path());
    let expected = &states[states.len() - 1];
    let pristine = image(dir.path());
    let (mut cases, mut refused) = (0, 0);

    for (target, original) in &pristine {
        for index in 0..original.len() {
            for mask in [0x01u8, 0xFF] {
                restore(dir.path(), &pristine);
                let mut damaged = original.clone();
                damaged[index] ^= mask;
                fs::write(dir.path().join(target), damaged).unwrap();
                let context = format!("{target} byte {index} ^ {mask:#x}");
                cases += 1;
                match open(dir.path()) {
                    Ok(db) => assert_correct_or_reported(&db, expected, &context),
                    Err(err) => {
                        assert!(err.is_corruption(), "{context}: {err}");
                        refused += 1;
                    }
                }
            }
        }
    }
    println!("{cases} damaged variants: {refused} refused at open, the rest read safely");
    assert!(cases > 1000);
}

#[test]
fn every_truncation_of_every_file_is_safe() {
    let dir = tempfile::tempdir().unwrap();
    let states = small_database(dir.path());
    let expected = &states[states.len() - 1];
    let pristine = image(dir.path());
    let manifest = Manifest::load(dir.path()).unwrap().unwrap();
    let active_log = format!("{:06}.wal", manifest.wal_segments.last().unwrap());

    for (target, original) in &pristine {
        for length in 0..original.len() {
            restore(dir.path(), &pristine);
            fs::write(dir.path().join(target), &original[..length]).unwrap();
            let context = format!("{target} cut to {length}");
            match open(dir.path()) {
                Err(err) => assert!(err.is_corruption(), "{context}: {err}"),
                Ok(db) if *target == active_log => {
                    // Indistinguishable from an interrupted write: an earlier
                    // state, never older than what the tables hold.
                    let sequence = db.last_sequence().unwrap().unwrap();
                    assert!(sequence >= manifest.last_sequence, "{context}");
                    assert_correct_or_reported(&db, &states[sequence as usize], &context);
                }
                Ok(db) => assert_correct_or_reported(&db, expected, &context),
            }
        }
    }
}

#[test]
fn absurd_file_numbers_are_corruption_not_a_crash() {
    // In a file name.
    for name in ["18446744073709551615.sst", "18446744073709551614.wal"] {
        let dir = tempfile::tempdir().unwrap();
        drop(open(dir.path()).unwrap());
        fs::write(dir.path().join(name), "").unwrap();
        let err = open(dir.path()).err().expect(name);
        assert!(err.is_corruption(), "{name}: {err}");
        assert!(dir.path().join(name).exists());
    }
    // In a manifest with a valid checksum.
    let dir = tempfile::tempdir().unwrap();
    drop(open(dir.path()).unwrap());
    let mut manifest = Manifest::load(dir.path()).unwrap().unwrap();
    manifest.next_file_number = u64::MAX;
    manifest.store(dir.path()).unwrap();
    match open(dir.path()) {
        Err(err) => assert!(err.is_corruption(), "{err}"),
        Ok(db) => {
            // Must not panic when the next numbers are needed.
            let _ = db.put(b"k", b"v").and_then(|()| db.flush());
            panic!("a manifest with an impossible counter was accepted");
        }
    }
}

// --------------------------------------------------------- long running

fn busy_options(rng: &mut Rng) -> Options {
    Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: 2_000 + rng.below(200_000) as usize,
        table_block_bytes: 256 + rng.below(8_000) as usize,
        bloom_false_positive_rate: (rng.below(4) != 0).then_some(0.01),
        auto_compaction: rng.below(2) == 0,
        background_work: rng.below(2) == 0,
        max_immutable_memtables: 1 + rng.below(4) as usize,
        compaction: CompactionOptions {
            small_table_bytes: 64 * 1024,
            ..CompactionOptions::default()
        },
        ..Options::default()
    }
}

/// One random operation, applied to the database and the model.
fn random_operation(db: &StrataKV, model: &mut Model, rng: &mut Rng, keys: u64, step: u64) -> bool {
    let k = key(rng.below(keys));
    match rng.below(10_000) {
        0..=4 => db.flush().unwrap(),
        5..=6 => {
            db.compact().unwrap();
        }
        7 => {
            db.compact_all().unwrap();
        }
        8..=1500 => {
            db.delete(&k).unwrap();
            model.remove(&k);
            return true;
        }
        1501..=6000 => {
            let mut value = format!("{step}:").into_bytes();
            let length = value.len() + rng.below(200) as usize;
            value.resize(length, b'v');
            db.put(&k, &value).unwrap();
            model.insert(k, value);
            return true;
        }
        _ => assert_eq!(db.get(&k).unwrap(), model.get(&k).cloned(), "step {step}"),
    }
    false
}

fn assert_all(db: &StrataKV, model: &Model, keys: u64) {
    for n in 0..keys {
        assert_eq!(
            db.get(&key(n)).unwrap(),
            model.get(&key(n)).cloned(),
            "key {n}"
        );
    }
}

#[test]
#[ignore = "long: run with --ignored --release"]
fn long_random_operation_sequence() {
    let steps = 2_000_000 * scale();
    let keys = 20_000;
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng::new(1);
    let mut model = Model::new();
    let mut writes = 0u64;
    let mut db = StrataKV::open(dir.path(), busy_options(&mut rng)).unwrap();
    let mut reopens = 0;
    for step in 0..steps {
        writes += u64::from(random_operation(&db, &mut model, &mut rng, keys, step));
        if step % 100_000 == 99_999 {
            db.wait_for_background().unwrap();
            assert_eq!(db.background_error().unwrap(), None);
            db.close().unwrap();
            db = StrataKV::open(dir.path(), busy_options(&mut rng)).unwrap();
            reopens += 1;
            assert_eq!(db.last_sequence().unwrap().unwrap_or(0), writes);
            assert_all(&db, &model, keys);
        }
    }
    assert_all(&db, &model, keys);
    println!(
        "{steps} operations, {writes} writes, {reopens} reopens, {} live keys",
        model.len()
    );
}

#[test]
#[ignore = "long: run with --ignored --release"]
fn thousands_of_restarts() {
    let rounds = 3_000 * scale();
    let keys = 500;
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng::new(2);
    let mut model = Model::new();
    let mut writes = 0u64;
    for round in 0..rounds {
        let options = Options {
            // Durable writes, so that dropping without close loses nothing.
            sync_policy: SyncPolicy::Always,
            ..busy_options(&mut rng)
        };
        let db =
            StrataKV::open(dir.path(), options).unwrap_or_else(|e| panic!("round {round}: {e}"));
        assert_eq!(
            db.last_sequence().unwrap().unwrap_or(0),
            writes,
            "round {round}"
        );
        for step in 0..rng.below(40) {
            writes += u64::from(random_operation(
                &db,
                &mut model,
                &mut rng,
                keys,
                round * 100 + step,
            ));
        }
        if round % 2 == 0 {
            db.close().unwrap();
        } else {
            drop(db); // without the final sync
        }
        if round % 250 == 249 {
            assert_all(&open(dir.path()).unwrap(), &model, keys);
        }
    }
    assert_all(&open(dir.path()).unwrap(), &model, keys);
    println!("{rounds} restarts, {writes} writes");
}

#[test]
#[ignore = "long: run with --ignored --release"]
fn large_dataset() {
    let count = 2_000_000 * scale();
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        sync_policy: SyncPolicy::Never,
        auto_compaction: true,
        background_work: true,
        ..Options::default()
    };
    let value = |n: u64| {
        let mut v = format!("{n}:").into_bytes();
        v.resize(100, b'v');
        v
    };
    // An odd multiplier visits every key once, in a scattered order.
    let scattered = |i: u64| (i * 1_000_003) % count;
    {
        let db = StrataKV::open(dir.path(), options.clone()).unwrap();
        for i in 0..count {
            let n = scattered(i);
            db.put(&key(n), &value(n)).unwrap();
        }
        for n in (0..count).step_by(10) {
            db.delete(&key(n)).unwrap();
        }
        db.flush().unwrap();
        db.wait_for_background().unwrap();
        assert_eq!(db.background_error().unwrap(), None);
        db.close().unwrap();
    }
    let db = StrataKV::open(dir.path(), options).unwrap();
    let check = |db: &StrataKV| {
        for n in 0..count {
            let expected = (n % 10 != 0).then(|| value(n));
            assert_eq!(db.get(&key(n)).unwrap(), expected, "key {n}");
        }
    };
    check(&db);
    let tables = db.table_count().unwrap();
    let report = db.compact_all().unwrap().unwrap();
    assert_eq!(report.entries_written, count - count.div_ceil(10));
    check(&db);
    let bytes: u64 = db.table_sizes().unwrap().iter().sum();
    println!(
        "{count} keys: {tables} tables before full compaction ({:.2} s), then {:.1} MiB in 1 table",
        report.duration.as_secs_f64(),
        bytes as f64 / 1048576.0
    );
}

/// Run only inside a size-limited filesystem (see `scripts/disk-full.sh`):
/// fills it until the engine reports an error, frees space, and recovers.
#[test]
#[ignore = "needs a small filesystem in STRATA_FULL_DIR"]
fn a_really_full_disk_loses_no_acknowledged_write() {
    let Ok(dir) = std::env::var("STRATA_FULL_DIR") else {
        panic!("set STRATA_FULL_DIR, or use scripts/disk-full.sh");
    };
    let dir = Path::new(&dir);
    for round in 0..6u64 {
        let database = dir.join(format!("db{round}"));
        let ballast = dir.join("ballast");
        fs::write(&ballast, vec![0u8; 512 * 1024]).unwrap();
        let options = Options {
            memtable_flush_bytes: 100_000 + (round as usize % 3) * 150_000,
            auto_compaction: round % 2 == 0,
            background_work: round % 3 == 2,
            sync_policy: SyncPolicy::Always,
            ..Options::default()
        };
        let db = StrataKV::open(&database, options.clone()).unwrap();
        let mut acknowledged = Model::new();
        let mut in_doubt = None;
        let mut failure = None;
        for n in 0..200_000u64 {
            let (k, v) = (
                // New keys, so that live data keeps growing.
                key(n),
                format!("{n}:{}", "v".repeat(500)).into_bytes(),
            );
            match db.put(&k, &v) {
                Ok(()) => {
                    acknowledged.insert(k, v);
                }
                // Committed; only the follow-up work failed.
                Err(err @ (Error::FlushFailed(_) | Error::CompactionFailed(_))) => {
                    acknowledged.insert(k, v);
                    failure = Some(err);
                    break;
                }
                Err(err) => {
                    in_doubt = Some((k, v));
                    failure = Some(err);
                    break;
                }
            }
        }
        let failure = failure.expect("the filesystem must fill up");
        // Everything acknowledged is still readable on the full disk.
        for (k, v) in &acknowledged {
            assert_eq!(db.get(k).unwrap().as_ref(), Some(v), "round {round}");
        }
        drop(db);
        fs::remove_file(&ballast).unwrap();

        let db = StrataKV::open(&database, options)
            .unwrap_or_else(|e| panic!("round {round}: cannot reopen after freeing space: {e}"));
        for (k, v) in &acknowledged {
            let got = db.get(k).unwrap();
            let doubtful = in_doubt.as_ref().filter(|(dk, _)| dk == k).map(|(_, v)| v);
            assert!(
                got.as_ref() == Some(v) || (doubtful.is_some() && got.as_ref() == doubtful),
                "round {round}: acknowledged write lost"
            );
        }
        db.put(b"after", b"recovery").unwrap();
        println!(
            "round {round}: {} keys intact; failed with: {failure}",
            acknowledged.len()
        );
        drop(db);
        fs::remove_dir_all(&database).unwrap();
    }
}
