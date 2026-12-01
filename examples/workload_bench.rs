//! Workload benchmark: throughput and latency percentiles of database operations,
//! flush and compaction time, recovery time, thread scaling and durable writes.
//! Methodology and limitations: `docs/benchmarks.md`.
//!
//! ```text
//! cargo run --release --example workload_bench -- [--quick] [--dir PATH]
//!     [--sections ops,maintenance,recovery,threads,durable]
//! ```
//!
//! Prints Markdown. Data is created under `--dir` (default: the system temporary
//! directory) and removed afterwards. Every read is checked.

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::time::Instant;

use strata_kv::{Options, StrataKV, SyncPolicy};

const KEY_LEN: usize = 17;

fn key(n: u64) -> Vec<u8> {
    format!("user:{n:012}").into_bytes()
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn shuffled(n: u64, seed: u64) -> Vec<u64> {
    let mut rng = Rng::new(seed);
    let mut items: Vec<u64> = (0..n).collect();
    for i in (1..items.len()).rev() {
        items.swap(i, rng.below(i as u64 + 1) as usize);
    }
    items
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn spread(values: &[f64], decimals: usize) -> String {
    let low = values.iter().copied().fold(f64::INFINITY, f64::min);
    let high = values.iter().copied().fold(0.0, f64::max);
    format!(
        "{:.decimals$} ({low:.decimals$}–{high:.decimals$})",
        median(values.to_vec())
    )
}

/// Timings of one pass of one workload.
#[derive(Clone, Copy)]
struct Pass {
    thousand_ops_per_second: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

/// Time each of `count` operations individually.
fn timed(count: usize, mut operation: impl FnMut(usize)) -> Pass {
    let mut latencies = Vec::with_capacity(count);
    let start = Instant::now();
    for i in 0..count {
        let before = Instant::now();
        operation(i);
        latencies.push(before.elapsed().as_nanos() as u64);
    }
    summarize(latencies, start.elapsed().as_secs_f64())
}

fn summarize(mut latencies: Vec<u64>, seconds: f64) -> Pass {
    latencies.sort_unstable();
    // Nearest-rank percentile, in microseconds.
    let at = |p: f64| {
        let rank = ((p * latencies.len() as f64).ceil() as usize).clamp(1, latencies.len());
        latencies[rank - 1] as f64 / 1000.0
    };
    Pass {
        thousand_ops_per_second: latencies.len() as f64 / seconds / 1000.0,
        p50: at(0.50),
        p95: at(0.95),
        p99: at(0.99),
        max: at(1.0),
    }
}

fn latency_header(first: &str) {
    println!("| {first} | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |");
    println!("|---|---:|---:|---:|---:|---:|");
}

/// Median across runs of each statistic; throughput with its range; worst max.
fn latency_row(name: &str, passes: &[Pass]) {
    let of = |f: fn(&Pass) -> f64| passes.iter().map(f).collect::<Vec<_>>();
    println!(
        "| {name} | {} | {:.2} | {:.2} | {:.2} | {:.0} |",
        spread(&of(|p| p.thousand_ops_per_second), 1),
        median(of(|p| p.p50)),
        median(of(|p| p.p95)),
        median(of(|p| p.p99)),
        of(|p| p.max).into_iter().fold(0.0, f64::max),
    );
    std::io::stdout().flush().expect("flush");
}

struct Settings {
    base: PathBuf,
    quick: bool,
}

impl Settings {
    fn directory(&self) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("strata-workload-")
            .tempdir_in(&self.base)
            .expect("create a data directory")
    }

    fn runs(&self) -> usize {
        if self.quick {
            1
        } else {
            3
        }
    }
}

/// The configuration used unless a section says otherwise.
fn standard() -> Options {
    Options {
        sync_policy: SyncPolicy::Never,
        auto_compaction: true,
        ..Options::default()
    }
}

// ---------------------------------------------------------------- operations

fn operations(settings: &Settings) {
    let shapes: &[(u64, usize)] = if settings.quick {
        &[(10_000, 100)]
    } else {
        &[
            (10_000, 100),
            (100_000, 100),
            (1_000_000, 100),
            (100_000, 16),
            (100_000, 1024),
            (10_000, 16384),
        ]
    };
    println!("## Operations\n");
    println!("`SyncPolicy::Never`, automatic compaction on the writing thread, 4 MiB MemTable, one thread. {} run(s) per dataset.\n", settings.runs());
    for &(count, value_len) in shapes {
        const NAMES: [&str; 10] = [
            "PUT, sequential keys (load)",
            "PUT, random keys (load)",
            "GET, random present",
            "GET, sequential present",
            "GET, absent",
            "mixed 50% GET / 50% PUT",
            "mixed 95% GET / 5% PUT",
            "PUT, random overwrite",
            "DELETE, random 10%",
            "GET after deletes",
        ];
        let mut results: Vec<Vec<Pass>> = vec![Vec::new(); NAMES.len()];
        let mut shape_facts = Vec::new();
        for run in 0..settings.runs() {
            let value = vec![b'v'; value_len];
            let sequential = settings.directory();
            let db = StrataKV::open(sequential.path(), standard()).expect("open");
            results[0].push(timed(count as usize, |i| {
                db.put(&key(2 * i as u64), &value).expect("put")
            }));
            drop(db);
            drop(sequential);

            let dir = settings.directory();
            let db = StrataKV::open(dir.path(), standard()).expect("open");
            let order = shuffled(count, run as u64 + 1);
            results[1].push(timed(count as usize, |i| {
                db.put(&key(2 * order[i]), &value).expect("put")
            }));

            let lookups = count.min(200_000) as usize;
            let mut rng = Rng::new(run as u64 + 11);
            let random: Vec<Vec<u8>> = (0..lookups).map(|_| key(2 * rng.below(count))).collect();
            let ordered: Vec<Vec<u8>> = (0..lookups as u64).map(|i| key(2 * i)).collect();
            let absent: Vec<Vec<u8>> = (0..lookups)
                .map(|_| key(2 * rng.below(count) + 1))
                .collect();
            let check = |k: &[u8], present: bool| {
                let got = db.get(k).expect("get");
                assert_eq!(got.is_some(), present, "wrong result");
                assert!(got.is_none_or(|v| v.len() == value_len), "wrong value");
            };
            let before = db.metrics();
            results[2].push(timed(lookups, |i| check(&random[i], true)));
            let reads = db.metrics().since(&before);
            results[3].push(timed(lookups, |i| check(&ordered[i], true)));
            results[4].push(timed(lookups, |i| check(&absent[i], false)));
            for (slot, write_percent) in [(5, 50), (6, 5)] {
                let mut choose = Rng::new(run as u64 + slot as u64);
                let writes: Vec<bool> = (0..lookups)
                    .map(|_| choose.below(100) < write_percent)
                    .collect();
                results[slot].push(timed(lookups, |i| {
                    if writes[i] {
                        db.put(&random[i], &value).expect("put");
                    } else {
                        check(&random[(i * 7 + 1) % lookups], true);
                    }
                }));
            }
            results[7].push(timed(count as usize, |i| {
                db.put(&key(2 * order[(i * 7 + 3) % order.len()]), &value)
                    .expect("put")
            }));
            let tenth = (count / 10) as usize;
            results[8].push(timed(tenth, |i| {
                db.delete(&key(2 * order[i])).expect("delete")
            }));
            results[9].push(timed(tenth, |i| check(&key(2 * order[i]), false)));

            if run == 0 {
                db.flush().expect("flush");
                let storage = db.storage_metrics().expect("metrics");
                let tables: u64 = db.table_sizes().expect("sizes").iter().sum();
                let live = (count - count / 10) * (KEY_LEN + value_len) as u64;
                let memory = db.table_memory().expect("memory");
                shape_facts = vec![
                    format!("tables {}", db.table_count().expect("count")),
                    format!(
                        "write amplification {:.2}",
                        storage.write_amplification().unwrap_or(0.0)
                    ),
                    format!("space amplification {:.2}", tables as f64 / live as f64),
                    format!(
                        "random GET: {:.2} tables consulted and {:.3} block reads per lookup",
                        reads.table_lookups as f64 / reads.gets as f64,
                        reads.block_reads as f64 / reads.gets as f64
                    ),
                    format!(
                        "filter memory {} bytes, index memory {} bytes",
                        memory.filter_bytes, memory.index_bytes
                    ),
                    format!(
                        "longest compaction {:.0} ms",
                        storage.longest_compaction_micros as f64 / 1000.0
                    ),
                ];
            }
        }
        println!("### {count} keys, {value_len}-byte values\n");
        latency_header("workload");
        for (name, passes) in NAMES.iter().zip(&results) {
            latency_row(name, passes);
        }
        println!(
            "\nAfter the last phase of the first run: {}.\n",
            shape_facts.join("; ")
        );
    }
}

// --------------------------------------------------------------- maintenance

fn maintenance(settings: &Settings) {
    println!("## Flush and compaction latency\n");
    let repeats = if settings.quick { 3 } else { 10 };
    println!("100-byte values, random keys, `SyncPolicy::Never` for the writes; flushes and compactions fsync as always. {repeats} repetitions.\n");
    println!("| operation | data | time ms, median (min–max) | MiB/s, median |");
    println!("|---|---:|---:|---:|");
    let manual = Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: usize::MAX,
        ..Options::default()
    };
    let sizes: &[u64] = if settings.quick {
        &[1, 4]
    } else {
        &[1, 4, 16, 64]
    };
    let value = [b'v'; 100];
    for &mebibytes in sizes {
        let entries = mebibytes * 1024 * 1024 / (KEY_LEN as u64 + 100);
        let dir = settings.directory();
        let db = StrataKV::open(dir.path(), manual.clone()).expect("open");
        let mut times = Vec::new();
        let mut written = 0;
        for round in 0..repeats {
            for n in shuffled(entries, round as u64 + 1) {
                db.put(&key(n), &value).expect("put");
            }
            let before = db.storage_metrics().expect("metrics").flush_bytes;
            let start = Instant::now();
            db.flush().expect("flush");
            times.push(start.elapsed().as_secs_f64() * 1000.0);
            written = db.storage_metrics().expect("metrics").flush_bytes - before;
            db.compact_all().expect("compact");
        }
        println!(
            "| flush | {mebibytes} MiB of keys and values | {} | {:.0} |",
            spread(&times, 1),
            written as f64 / 1048576.0 / (median(times.clone()) / 1000.0)
        );
    }
    for &mebibytes in sizes {
        let entries = mebibytes * 1024 * 1024 / (KEY_LEN as u64 + 100);
        let mut times = Vec::new();
        let mut input = 0;
        for round in 0..repeats.min(5) {
            let dir = settings.directory();
            let db = StrataKV::open(dir.path(), manual.clone()).expect("open");
            // Four overlapping tables.
            for (i, n) in shuffled(entries, round as u64 + 1).into_iter().enumerate() {
                db.put(&key(n), &value).expect("put");
                if (i as u64 + 1).is_multiple_of(entries / 4) {
                    db.flush().expect("flush");
                }
            }
            db.flush().expect("flush");
            let report = db.compact_all().expect("compact").expect("work");
            times.push(report.duration.as_secs_f64() * 1000.0);
            input = report.input_bytes;
        }
        println!(
            "| compaction | {mebibytes} MiB in 4+ tables | {} | {:.0} |",
            spread(&times, 1),
            input as f64 / 1048576.0 / (median(times.clone()) / 1000.0)
        );
        std::io::stdout().flush().expect("flush");
    }
    println!();
}

// ------------------------------------------------------------------ recovery

fn recovery(settings: &Settings) {
    println!("## Recovery time\n");
    let repeats = if settings.quick { 3 } else { 7 };
    println!("Time of `StrataKV::open`, {repeats} consecutive opens of the same directory after one warm-up; data in the page cache. 100-byte values.\n");
    println!("| state on disk | log bytes | tables | open ms, median (min–max) |");
    println!("|---|---:|---:|---:|");
    let manual = Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: usize::MAX,
        ..Options::default()
    };
    let value = [b'v'; 100];
    let measure = |name: String, dir: &std::path::Path| {
        drop(StrataKV::open(dir, manual.clone()).expect("open"));
        let mut times = Vec::new();
        let mut tables = 0;
        for _ in 0..repeats {
            let start = Instant::now();
            let db = StrataKV::open(dir, manual.clone()).expect("open");
            times.push(start.elapsed().as_secs_f64() * 1000.0);
            tables = db.table_count().expect("count");
        }
        let log: u64 = std::fs::read_dir(dir)
            .expect("list")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "wal"))
            .map(|e| e.metadata().expect("metadata").len())
            .sum();
        println!("| {name} | {log} | {tables} | {} |", spread(&times, 2));
        std::io::stdout().flush().expect("flush");
    };
    let logs: &[u64] = if settings.quick {
        &[0, 10_000]
    } else {
        &[0, 10_000, 100_000, 1_000_000]
    };
    for &records in logs {
        let dir = settings.directory();
        let db = StrataKV::open(dir.path(), manual.clone()).expect("open");
        for n in 0..records {
            db.put(&key(n), &value).expect("put");
        }
        db.close().expect("close");
        measure(format!("{records} records in the log"), dir.path());
    }
    let table_counts: &[u64] = if settings.quick {
        &[10]
    } else {
        &[1, 10, 100, 500]
    };
    for &tables in table_counts {
        let dir = settings.directory();
        let db = StrataKV::open(dir.path(), manual.clone()).expect("open");
        let total = 200_000u64;
        for n in 0..total {
            db.put(&key(n), &value).expect("put");
            if (n + 1) % (total / tables) == 0 {
                db.flush().expect("flush");
            }
        }
        db.close().expect("close");
        measure(
            format!("{total} keys in {tables} table(s), empty log"),
            dir.path(),
        );
    }
    println!();
}

// ------------------------------------------------------------------- threads

fn threads(settings: &Settings) {
    println!("## Thread scaling\n");
    let count: u64 = if settings.quick { 20_000 } else { 200_000 };
    let per_thread = if settings.quick { 20_000 } else { 100_000 };
    println!("{count} keys, 100-byte values, `SyncPolicy::Never`, background flush and compaction. Each thread performs {per_thread} operations. {} run(s). The machine has {} logical CPUs.\n", settings.runs(), std::thread::available_parallelism().map_or(0, |n| n.get()));
    latency_header("workload, threads");
    for (name, write_percent) in [("GET", 0), ("mixed 90% GET / 10% PUT", 10), ("PUT", 100)] {
        for thread_count in [1usize, 2, 4, 8] {
            let passes: Vec<Pass> = (0..settings.runs())
                .map(|run| {
                    let dir = settings.directory();
                    let options = Options {
                        background_work: true,
                        ..standard()
                    };
                    let db = Arc::new(StrataKV::open(dir.path(), options).expect("open"));
                    for n in shuffled(count, 5) {
                        db.put(&key(n), &[b'v'; 100]).expect("put");
                    }
                    db.flush().expect("flush");
                    db.wait_for_background().expect("wait");
                    let start = Arc::new(Barrier::new(thread_count + 1));
                    let workers: Vec<_> = (0..thread_count)
                        .map(|t| {
                            let (db, start) = (Arc::clone(&db), Arc::clone(&start));
                            std::thread::spawn(move || {
                                let mut rng = Rng::new((run * 100 + t) as u64);
                                let operations: Vec<(bool, Vec<u8>)> = (0..per_thread)
                                    .map(|_| {
                                        (rng.below(100) < write_percent, key(rng.below(count)))
                                    })
                                    .collect();
                                let mut latencies = Vec::with_capacity(per_thread);
                                start.wait();
                                for (write, k) in &operations {
                                    let before = Instant::now();
                                    if *write {
                                        db.put(k, &[b'w'; 100]).expect("put");
                                    } else {
                                        assert!(db.get(k).expect("get").is_some());
                                    }
                                    latencies.push(before.elapsed().as_nanos() as u64);
                                }
                                latencies
                            })
                        })
                        .collect();
                    start.wait();
                    let began = Instant::now();
                    let latencies: Vec<u64> = workers
                        .into_iter()
                        .flat_map(|w| w.join().expect("worker"))
                        .collect();
                    let seconds = began.elapsed().as_secs_f64();
                    assert_eq!(db.background_error().expect("status"), None);
                    summarize(latencies, seconds)
                })
                .collect();
            latency_row(&format!("{name}, {thread_count}"), &passes);
        }
    }
    println!();
}

// ------------------------------------------------------------------- durable

fn durable(settings: &Settings) {
    println!("## Durable writes (`SyncPolicy::Always`)\n");
    let writes = if settings.quick { 200 } else { 2_000 };
    println!("{writes} PUTs of 100-byte values per thread; every write calls `fdatasync`. The first row is the same storage without the engine: append 143 bytes to a file and `fdatasync`. {} run(s).\n", settings.runs());
    latency_header("workload");
    let raw: Vec<Pass> = (0..settings.runs())
        .map(|_| {
            let dir = settings.directory();
            let mut file = std::fs::File::create(dir.path().join("raw")).expect("create");
            let record = [0xA5u8; 143];
            timed(writes, |_| {
                file.write_all(&record).expect("write");
                file.sync_data().expect("sync");
            })
        })
        .collect();
    latency_row("raw append + fdatasync, 1 thread", &raw);
    for thread_count in [1usize, 4] {
        let passes: Vec<Pass> = (0..settings.runs())
            .map(|_| {
                let dir = settings.directory();
                let db = Arc::new(StrataKV::open(dir.path(), Options::default()).expect("open"));
                let start = Arc::new(Barrier::new(thread_count + 1));
                let workers: Vec<_> = (0..thread_count as u64)
                    .map(|t| {
                        let (db, start) = (Arc::clone(&db), Arc::clone(&start));
                        std::thread::spawn(move || {
                            start.wait();
                            (0..writes as u64)
                                .map(|i| {
                                    let k = key(t * 1_000_000 + i);
                                    let before = Instant::now();
                                    db.put(&k, &[b'v'; 100]).expect("put");
                                    before.elapsed().as_nanos() as u64
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                start.wait();
                let began = Instant::now();
                let latencies: Vec<u64> = workers
                    .into_iter()
                    .flat_map(|w| w.join().expect("worker"))
                    .collect();
                summarize(latencies, began.elapsed().as_secs_f64())
            })
            .collect();
        latency_row(&format!("PUT, {thread_count} thread(s)"), &passes);
    }
    println!();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value_of = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
    };
    let settings = Settings {
        base: value_of("--dir").map_or_else(std::env::temp_dir, PathBuf::from),
        quick: args.iter().any(|a| a == "--quick"),
    };
    let sections =
        value_of("--sections").map_or("ops,maintenance,recovery,threads,durable", String::as_str);

    let mut overhead = Vec::with_capacity(100_000);
    for _ in 0..100_000 {
        let before = Instant::now();
        overhead.push(before.elapsed().as_nanos() as u64);
    }
    overhead.sort_unstable();
    println!(
        "Data under `{}`. Timer overhead included in every latency: median {} ns, p99 {} ns.\n",
        settings.base.display(),
        overhead[overhead.len() / 2],
        overhead[overhead.len() * 99 / 100]
    );
    for section in sections.split(',') {
        match section {
            "ops" => operations(&settings),
            "maintenance" => maintenance(&settings),
            "recovery" => recovery(&settings),
            "threads" => threads(&settings),
            "durable" => durable(&settings),
            other => {
                eprintln!("unknown section {other}");
                std::process::exit(2);
            }
        }
    }
}
