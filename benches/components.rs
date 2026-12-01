//! Criterion micro-benchmarks of the pieces on the read and write paths. Used to
//! find where time goes and to compare a change with a saved baseline:
//!
//! ```text
//! cargo bench --bench components -- --save-baseline before
//! cargo bench --bench components -- --baseline before
//! ```
//!
//! Files are created under the system temporary directory.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use strata_kv::memtable::{BTreeMemTable, Entry, MemTable};
use strata_kv::record::{decode, Record};
use strata_kv::sstable::{sst_path, BloomFilter, SsTable, SsTableBuilder, TableOptions};
use strata_kv::{Options, StrataKV, SyncPolicy};

const KEYS: u64 = 10_000;

fn key(n: u64) -> Vec<u8> {
    format!("user:{n:012}").into_bytes()
}

/// A fixed pseudo-random sequence, so that runs are comparable.
fn sequence() -> impl FnMut() -> u64 {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % KEYS
    }
}

fn codec(c: &mut Criterion) {
    let mut group = c.benchmark_group("codec");
    for size in [100usize, 4096] {
        let record = Record::put(7, key(1), vec![b'v'; size]);
        let bytes = record.encode().expect("encode");
        group.throughput(Throughput::Bytes(bytes.len() as u64));
        group.bench_function(format!("record_encode/{size}"), |b| {
            b.iter(|| black_box(&record).encode().expect("encode"))
        });
        group.bench_function(format!("record_decode/{size}"), |b| {
            b.iter(|| decode(black_box(&bytes)).expect("decode"))
        });
    }
    let block = vec![0xA5u8; 4096];
    group.throughput(Throughput::Bytes(block.len() as u64));
    group.bench_function("crc32c/4096", |b| {
        b.iter(|| crc32c::crc32c(black_box(&block)))
    });
    group.finish();
}

fn bloom(c: &mut Criterion) {
    let mut filter = BloomFilter::new(KEYS, 0.01).expect("filter");
    for n in 0..KEYS {
        filter.insert(&key(2 * n));
    }
    let mut group = c.benchmark_group("bloom");
    let mut next = sequence();
    group.bench_function("may_contain/present", |b| {
        b.iter_batched(
            || key(2 * next()),
            |k| filter.may_contain(black_box(&k)),
            BatchSize::SmallInput,
        )
    });
    let mut next = sequence();
    group.bench_function("may_contain/absent", |b| {
        b.iter_batched(
            || key(2 * next() + 1),
            |k| filter.may_contain(black_box(&k)),
            BatchSize::SmallInput,
        )
    });
    group.finish();
}

fn memtable(c: &mut Criterion) {
    let mut table = BTreeMemTable::new();
    for n in 0..KEYS {
        table.put(n + 1, &key(n), &[b'v'; 100]);
    }
    let mut group = c.benchmark_group("memtable");
    let mut next = sequence();
    group.bench_function("get", |b| {
        b.iter_batched(
            || key(next()),
            |k| table.get(black_box(&k), u64::MAX),
            BatchSize::SmallInput,
        )
    });
    group.bench_function("fill_10k", |b| {
        b.iter_batched(
            BTreeMemTable::new,
            |mut fresh| {
                for n in 0..KEYS {
                    fresh.put(n + 1, &key(n), &[b'v'; 100]);
                }
                fresh
            },
            BatchSize::LargeInput,
        )
    });
    group.bench_function("snapshot_10k", |b| b.iter(|| table.snapshot()));
    group.finish();
}

fn build_table(dir: &std::path::Path, number: u64, block_bytes: usize) -> SsTable {
    let path = sst_path(dir, number);
    let options = TableOptions {
        block_bytes,
        ..TableOptions::default()
    };
    let mut builder = SsTableBuilder::create_with(&path, options).expect("create");
    let value = Entry::Put(vec![b'v'; 100]);
    for n in 0..KEYS {
        builder.add(&key(2 * n), n + 1, &value).expect("add");
    }
    builder.finish().expect("finish");
    SsTable::open(&path).expect("open")
}

fn sstable(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("directory");
    let mut group = c.benchmark_group("sstable");
    for (number, block_bytes) in [(1, 4096usize), (2, 16384)] {
        let table = build_table(dir.path(), number, block_bytes);
        let mut next = sequence();
        group.bench_function(format!("get_present/block_{block_bytes}"), |b| {
            b.iter_batched(
                || key(2 * next()),
                |k| table.get(black_box(&k), u64::MAX).expect("get"),
                BatchSize::SmallInput,
            )
        });
    }
    let table = build_table(dir.path(), 3, 4096);
    let mut next = sequence();
    group.bench_function("get_absent_filtered", |b| {
        b.iter_batched(
            || key(2 * next() + 1),
            |k| table.get(black_box(&k), u64::MAX).expect("get"),
            BatchSize::SmallInput,
        )
    });
    group.throughput(Throughput::Elements(KEYS));
    group.bench_function("iterate_10k", |b| {
        b.iter(|| {
            table
                .iter()
                .map(|e| e.expect("entry").sequence)
                .sum::<u64>()
        })
    });
    group.sample_size(20);
    group.bench_function("build_10k", |b| {
        let mut number = 100;
        b.iter(|| {
            number += 1;
            let built = build_table(dir.path(), number, 4096);
            std::fs::remove_file(built.path()).expect("remove");
        })
    });
    group.finish();
}

fn database(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("directory");
    let options = Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: usize::MAX,
        ..Options::default()
    };
    let db = StrataKV::open(dir.path(), options).expect("open");
    for n in 0..KEYS {
        db.put(&key(2 * n), &[b'v'; 100]).expect("put");
    }
    let mut group = c.benchmark_group("database");
    let mut next = sequence();
    group.bench_function("get_memtable", |b| {
        b.iter_batched(
            || key(2 * next()),
            |k| db.get(black_box(&k)).expect("get"),
            BatchSize::SmallInput,
        )
    });
    db.flush().expect("flush");
    let mut next = sequence();
    group.bench_function("get_table", |b| {
        b.iter_batched(
            || key(2 * next()),
            |k| db.get(black_box(&k)).expect("get"),
            BatchSize::SmallInput,
        )
    });
    group.sample_size(20);
    group.bench_function("flush_10k", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir().expect("directory");
                let options = Options {
                    sync_policy: SyncPolicy::Never,
                    memtable_flush_bytes: usize::MAX,
                    ..Options::default()
                };
                let db = StrataKV::open(dir.path(), options).expect("open");
                for n in 0..KEYS {
                    db.put(&key(n), &[b'v'; 100]).expect("put");
                }
                (dir, db)
            },
            |(dir, db)| {
                db.flush().expect("flush");
                (dir, db)
            },
            BatchSize::PerIteration,
        )
    });
    // Appends to the log and MemTable only; bounded so that memory stays small.
    group.sample_size(20);
    let mut next = sequence();
    group.bench_function("put_no_sync_1000", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir().expect("directory");
                let options = Options {
                    sync_policy: SyncPolicy::Never,
                    ..Options::default()
                };
                let db = StrataKV::open(dir.path(), options).expect("open");
                let keys: Vec<Vec<u8>> = (0..1000).map(|_| key(next())).collect();
                (dir, db, keys)
            },
            |(dir, db, keys)| {
                for k in &keys {
                    db.put(k, &[b'v'; 100]).expect("put");
                }
                (dir, db)
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
}

criterion_group!(benches, codec, bloom, memtable, sstable, database);
criterion_main!(benches);
