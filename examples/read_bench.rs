//! Point-lookup benchmark for Bloom filters and the sparse index.
//!
//! ```text
//! cargo run --release --example read_bench              # full run
//! cargo run --release --example read_bench -- --quick   # smoke run
//! cargo run --release --example read_bench -- --dir PATH
//! ```
//!
//! Prints Markdown. Datasets are created under `--dir` (default: the system
//! temporary directory) and removed afterwards. Every lookup result is checked.
//! Timings are single-threaded wall-clock times with the data in the OS page
//! cache; they measure CPU, system-call and memory costs, not disk latency.

use std::hint::black_box;
use std::path::PathBuf;
use std::time::Instant;

use strata_kv::{Options, ReadMetrics, StrataKV, SyncPolicy};

const VALUE_LEN: usize = 100;
const SEED: u64 = 0x9E37_79B9_7F4A_7C15;

struct Scale {
    keys: u64,
    lookups: usize,
    trials: usize,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn shuffled(n: u64, seed: u64) -> Vec<u64> {
    let mut rng = Rng(seed);
    let mut items: Vec<u64> = (0..n).collect();
    for i in (1..items.len()).rev() {
        items.swap(i, rng.below(i as u64 + 1) as usize);
    }
    items
}

/// Stored keys have even numbers.
fn key(n: u64) -> Vec<u8> {
    format!("user:{n:012}").into_bytes()
}

#[derive(Clone, Copy, PartialEq)]
enum Layout {
    /// Keys inserted in random order: every table spans nearly the whole range.
    Random,
    /// Keys inserted in order: table ranges are disjoint.
    Sequential,
}

#[derive(Clone, Copy)]
enum Workload {
    PresentUniform,
    /// Log-uniform popularity (roughly Zipf with exponent 1), hot keys scattered.
    PresentSkewed,
    AbsentInRange,
    AbsentOutOfRange,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Self::PresentUniform => "present, uniform",
            Self::PresentSkewed => "present, skewed",
            Self::AbsentInRange => "absent, inside key range",
            Self::AbsentOutOfRange => "absent, outside key range",
        }
    }

    fn present(self) -> bool {
        matches!(self, Self::PresentUniform | Self::PresentSkewed)
    }

    fn queries(self, scale: &Scale) -> Vec<Vec<u8>> {
        let n = scale.keys;
        let mut rng = Rng(SEED ^ self as u64);
        let popularity = shuffled(n, SEED ^ 0xABCD);
        (0..scale.lookups)
            .map(|_| match self {
                Self::PresentUniform => key(2 * rng.below(n)),
                Self::PresentSkewed => {
                    let rank = (n as f64).powf(rng.unit()) as u64;
                    key(2 * popularity[(rank.clamp(1, n) - 1) as usize])
                }
                // Odd numbers below the largest stored key.
                Self::AbsentInRange => key(2 * rng.below(n - 1) + 1),
                Self::AbsentOutOfRange => key(2 * n + 1 + rng.below(n)),
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Config {
    layout: Layout,
    tables: u64,
    rate: Option<f64>,
    block_bytes: usize,
}

struct Dataset {
    db: StrataKV,
    file_bytes: u64,
    _dir: tempfile::TempDir,
}

fn build(base: &PathBuf, scale: &Scale, config: Config) -> Dataset {
    let dir = tempfile::Builder::new()
        .prefix("strata-bench-")
        .tempdir_in(base)
        .expect("create dataset directory");
    let options = Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: usize::MAX,
        bloom_false_positive_rate: config.rate,
        table_block_bytes: config.block_bytes,
        ..Options::default()
    };
    let db = StrataKV::open(dir.path(), options).expect("open");
    let order = match config.layout {
        Layout::Random => shuffled(scale.keys, SEED),
        Layout::Sequential => (0..scale.keys).collect(),
    };
    let per_table = scale.keys.div_ceil(config.tables) as usize;
    let value = vec![b'v'; VALUE_LEN];
    for chunk in order.chunks(per_table) {
        for &i in chunk {
            db.put(&key(2 * i), &value).expect("put");
        }
        db.flush().expect("flush");
    }
    assert_eq!(db.table_count().expect("count") as u64, config.tables);
    let file_bytes = std::fs::read_dir(dir.path())
        .expect("list")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "sst"))
        .map(|e| e.metadata().expect("metadata").len())
        .sum();
    Dataset {
        db,
        file_bytes,
        _dir: dir,
    }
}

/// Bytes this process caused to be fetched from storage, as counted by Linux.
fn storage_bytes_read() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/io").ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("read_bytes: "))
        .and_then(|v| v.parse().ok())
}

struct Measurement {
    median_ns: f64,
    min_ns: f64,
    max_ns: f64,
    /// Counters for exactly one pass over the queries.
    metrics: ReadMetrics,
    storage_bytes: Option<u64>,
}

fn measure(db: &StrataKV, scale: &Scale, workload: Workload) -> Measurement {
    let queries = workload.queries(scale);
    let pass = || {
        let mut found = 0usize;
        for query in &queries {
            found += usize::from(black_box(db.get(black_box(query)).expect("get")).is_some());
        }
        let expected = if workload.present() { queries.len() } else { 0 };
        assert_eq!(found, expected, "wrong results for {}", workload.name());
    };

    pass(); // warm-up
    let io_before = storage_bytes_read();
    let before = db.metrics();
    pass();
    let metrics = db.metrics().since(&before);
    let mut times: Vec<f64> = (0..scale.trials)
        .map(|_| {
            let start = Instant::now();
            pass();
            start.elapsed().as_nanos() as f64 / queries.len() as f64
        })
        .collect();
    let storage_bytes = storage_bytes_read()
        .zip(io_before)
        .map(|(after, before)| after - before);
    times.sort_by(f64::total_cmp);
    Measurement {
        median_ns: times[times.len() / 2],
        min_ns: times[0],
        max_ns: times[times.len() - 1],
        metrics,
        storage_bytes,
    }
}

fn rate_name(rate: Option<f64>) -> String {
    rate.map_or("off".to_string(), |r| format!("{r}"))
}

fn per_get(count: u64, m: &ReadMetrics) -> f64 {
    count as f64 / m.gets as f64
}

fn timing(m: &Measurement) -> String {
    format!(
        "{:.2} ({:.2}–{:.2})",
        m.median_ns / 1000.0,
        m.min_ns / 1000.0,
        m.max_ns / 1000.0
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quick = args.iter().any(|a| a == "--quick");
    let base = args
        .iter()
        .position(|a| a == "--dir")
        .and_then(|i| args.get(i + 1))
        .map_or_else(std::env::temp_dir, PathBuf::from);
    let scale = if quick {
        Scale {
            keys: 20_000,
            lookups: 2_000,
            trials: 3,
        }
    } else {
        Scale {
            keys: 200_000,
            lookups: 20_000,
            trials: 7,
        }
    };

    println!(
        "{} keys of {} bytes, {VALUE_LEN}-byte values; {} lookups per pass; median (min–max) of {} passes after one warm-up. Data under `{}`.\n",
        scale.keys,
        key(0).len(),
        scale.lookups,
        scale.trials,
        base.display()
    );
    let default = Config {
        layout: Layout::Random,
        tables: 20,
        rate: Some(0.01),
        block_bytes: 4096,
    };
    let rates = [None, Some(0.1), Some(0.01), Some(0.001), Some(0.0001)];

    println!("## 1. False-positive probability (20 overlapping tables, 4 KiB blocks)\n");
    println!("| target | workload | µs/get | block reads/get | observed FP rate | filter memory (bytes) | bits/key | table files (bytes) | storage bytes read |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|");
    for rate in rates {
        let data = build(&base, &scale, Config { rate, ..default });
        let memory = data.db.table_memory().expect("memory");
        for workload in [Workload::PresentUniform, Workload::AbsentInRange] {
            let m = measure(&data.db, &scale, workload);
            println!(
                "| {} | {} | {} | {:.3} | {} | {} | {:.2} | {} | {} |",
                rate_name(rate),
                workload.name(),
                timing(&m),
                per_get(m.metrics.block_reads, &m.metrics),
                m.metrics
                    .observed_false_positive_rate()
                    .map_or("n/a".into(), |r| format!("{r:.5}")),
                memory.filter_bytes,
                memory.filter_bytes as f64 * 8.0 / scale.keys as f64,
                data.file_bytes,
                m.storage_bytes.map_or("n/a".into(), |b| b.to_string()),
            );
        }
    }

    println!("\n## 2. Key distributions (20 tables, 4 KiB blocks)\n");
    println!("| insert order | lookups | filter | µs/get | tables consulted/get | rejected by range/get | skipped by filter/get | block reads/get |");
    println!("|---|---|---|---:|---:|---:|---:|---:|");
    for (layout, layout_name) in [
        (Layout::Random, "random"),
        (Layout::Sequential, "sequential"),
    ] {
        for rate in [None, Some(0.01)] {
            let data = build(
                &base,
                &scale,
                Config {
                    layout,
                    rate,
                    ..default
                },
            );
            for workload in [
                Workload::PresentUniform,
                Workload::PresentSkewed,
                Workload::AbsentInRange,
                Workload::AbsentOutOfRange,
            ] {
                let m = measure(&data.db, &scale, workload);
                println!(
                    "| {layout_name} | {} | {} | {} | {:.2} | {:.2} | {:.2} | {:.3} |",
                    workload.name(),
                    rate_name(rate),
                    timing(&m),
                    per_get(m.metrics.table_lookups, &m.metrics),
                    per_get(m.metrics.range_rejections, &m.metrics),
                    per_get(m.metrics.filter_negatives, &m.metrics),
                    per_get(m.metrics.block_reads, &m.metrics),
                );
            }
        }
    }

    println!("\n## 3. SSTable size (random insert order, same total data)\n");
    println!("| tables | keys/table | bytes/table | filter | lookups | µs/get | block reads/get | index memory (bytes) | filter memory (bytes) |");
    println!("|---:|---:|---:|---|---|---:|---:|---:|---:|");
    for tables in [2, 10, 40] {
        for rate in [None, Some(0.01)] {
            let data = build(
                &base,
                &scale,
                Config {
                    tables,
                    rate,
                    ..default
                },
            );
            let memory = data.db.table_memory().expect("memory");
            for workload in [Workload::PresentUniform, Workload::AbsentInRange] {
                let m = measure(&data.db, &scale, workload);
                println!(
                    "| {tables} | {} | {} | {} | {} | {} | {:.3} | {} | {} |",
                    scale.keys / tables,
                    data.file_bytes / tables,
                    rate_name(rate),
                    workload.name(),
                    timing(&m),
                    per_get(m.metrics.block_reads, &m.metrics),
                    memory.index_bytes,
                    memory.filter_bytes,
                );
            }
        }
    }

    println!("\n## 4. Block size / index density (20 tables, filter 0.01)\n");
    println!("| block target (bytes) | index memory (bytes) | index bytes/key | lookups | µs/get | bytes requested/get |");
    println!("|---:|---:|---:|---|---:|---:|");
    for block_bytes in [256, 1024, 4096, 16384, 65536] {
        let data = build(
            &base,
            &scale,
            Config {
                block_bytes,
                ..default
            },
        );
        let memory = data.db.table_memory().expect("memory");
        for workload in [Workload::PresentUniform, Workload::AbsentInRange] {
            let m = measure(&data.db, &scale, workload);
            println!(
                "| {block_bytes} | {} | {:.3} | {} | {} | {:.0} |",
                memory.index_bytes,
                memory.index_bytes as f64 / scale.keys as f64,
                workload.name(),
                timing(&m),
                per_get(m.metrics.block_bytes_read, &m.metrics),
            );
        }
    }
}
