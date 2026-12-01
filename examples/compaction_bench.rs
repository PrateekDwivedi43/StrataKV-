//! Measures compaction: throughput and read, write, space and temporary-space
//! amplification.
//!
//! ```text
//! cargo run --release --example compaction_bench              # full run
//! cargo run --release --example compaction_bench -- --quick   # smoke run
//! cargo run --release --example compaction_bench -- --dir PATH
//! ```
//!
//! Prints Markdown. Byte counts come from the engine's own counters and from file
//! sizes; times are wall-clock. Every read is checked against a model.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use strata_kv::{CompactionOptions, Options, StrataKV, SyncPolicy};

const VALUE_LEN: usize = 100;

struct Scale {
    writes: u64,
    lookups: u64,
    flush_bytes: usize,
    runs: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Workload {
    /// Many overwrites and some deletes over a small key space.
    Churn,
    /// Every write is a new key: nothing can be reclaimed.
    UniqueKeys,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    None,
    /// No compaction while loading, one `compact_all` at the end.
    FullAtEnd,
    Auto(CompactionOptions),
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn key(n: u64) -> Vec<u8> {
    format!("user:{n:012}").into_bytes()
}

fn directory_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Repeatedly measures a directory's size on another thread.
struct Sampler {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sampler {
    fn start(dir: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let (s, p) = (Arc::clone(&stop), Arc::clone(&peak));
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                p.fetch_max(directory_bytes(&dir), Ordering::Relaxed);
                std::thread::sleep(Duration::from_micros(500));
            }
        });
        Self {
            stop,
            peak,
            thread: Some(thread),
        }
    }

    fn finish(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread.join().expect("sampler");
        }
        self.peak.load(Ordering::Relaxed)
    }
}

struct ReadCost {
    tables_per_get: f64,
    block_reads_per_get: f64,
    micros_per_get: f64,
}

struct Outcome {
    load_seconds: f64,
    tables: usize,
    table_bytes: u64,
    live_bytes: u64,
    sampled_peak_bytes: u64,
    write_amplification: f64,
    wal_bytes: u64,
    flush_bytes: u64,
    compaction_input_bytes: u64,
    compaction_output_bytes: u64,
    compactions: u64,
    compaction_seconds: f64,
    longest_compaction_ms: f64,
    largest_output_bytes: u64,
    present: ReadCost,
    absent: ReadCost,
}

fn run(base: &Path, scale: &Scale, workload: Workload, mode: Mode, filter: Option<f64>) -> Outcome {
    let dir = tempfile::Builder::new()
        .prefix("strata-compaction-")
        .tempdir_in(base)
        .expect("dataset directory");
    let options = Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: scale.flush_bytes,
        bloom_false_positive_rate: filter,
        auto_compaction: matches!(mode, Mode::Auto(_)),
        compaction: match mode {
            Mode::Auto(policy) => policy,
            _ => CompactionOptions::default(),
        },
        ..Options::default()
    };
    let db = StrataKV::open(dir.path(), options).expect("open");
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let key_space = scale.writes / 5;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    let sampler = Sampler::start(dir.path().to_path_buf());
    let started = Instant::now();
    for step in 0..scale.writes {
        let (n, delete) = match workload {
            Workload::Churn => (rng.next() % key_space, rng.next().is_multiple_of(10)),
            // An odd multiplier permutes the numbers: unique, in random order.
            Workload::UniqueKeys => ((step.wrapping_mul(2_654_435_761)) % (1 << 32), false),
        };
        // Stored keys are even.
        let k = key(2 * n);
        if delete {
            db.delete(&k).expect("delete");
            model.remove(&k);
        } else {
            let mut v = vec![b'v'; VALUE_LEN];
            v[..8].copy_from_slice(&step.to_le_bytes());
            db.put(&k, &v).expect("put");
            model.insert(k, v);
        }
    }
    db.flush().expect("flush");
    if mode == Mode::FullAtEnd {
        db.compact_all().expect("compact").expect("work to do");
    }
    let load_seconds = started.elapsed().as_secs_f64();
    let sampled_peak_bytes = sampler.finish();

    let storage = db.storage_metrics().expect("storage metrics");
    let sizes = db.table_sizes().expect("sizes");
    let live_bytes: u64 = model.iter().map(|(k, v)| (k.len() + v.len()) as u64).sum();

    let keys: Vec<&Vec<u8>> = model.keys().collect();
    let read = |present: bool| {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        let queries: Vec<Vec<u8>> = (0..scale.lookups)
            .map(|_| {
                let existing = keys[(rng.next() % keys.len() as u64) as usize];
                if present {
                    existing.clone()
                } else {
                    // Directly after an existing key, so inside its range.
                    let mut missing = existing.clone();
                    missing.push(b'!');
                    missing
                }
            })
            .collect();
        let pass = || {
            for q in &queries {
                let got = db.get(q).expect("get");
                assert_eq!(got.as_ref(), model.get(q), "wrong result");
            }
        };
        pass();
        let before = db.metrics();
        let start = Instant::now();
        pass();
        let elapsed = start.elapsed();
        let m = db.metrics().since(&before);
        ReadCost {
            tables_per_get: m.table_lookups as f64 / m.gets as f64,
            block_reads_per_get: m.block_reads as f64 / m.gets as f64,
            // Includes checking the result against the model.
            micros_per_get: elapsed.as_secs_f64() * 1e6 / m.gets as f64,
        }
    };

    Outcome {
        load_seconds,
        tables: sizes.len(),
        table_bytes: sizes.iter().sum(),
        live_bytes,
        sampled_peak_bytes,
        write_amplification: storage.write_amplification().expect("data written"),
        wal_bytes: storage.wal_bytes,
        flush_bytes: storage.flush_bytes,
        compaction_input_bytes: storage.compaction_input_bytes,
        compaction_output_bytes: storage.compaction_output_bytes,
        compactions: storage.compactions,
        compaction_seconds: storage.compaction_micros as f64 / 1e6,
        longest_compaction_ms: storage.longest_compaction_micros as f64 / 1e3,
        largest_output_bytes: storage.largest_compaction_output_bytes,
        present: read(true),
        absent: read(false),
    }
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn median(mut values: Vec<f64>) -> (f64, f64, f64) {
    values.sort_by(f64::total_cmp);
    (
        values[values.len() / 2],
        values[0],
        values[values.len() - 1],
    )
}

fn spread(values: Vec<f64>, decimals: usize) -> String {
    let (mid, low, high) = median(values);
    format!("{mid:.decimals$} ({low:.decimals$}–{high:.decimals$})")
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
            writes: 40_000,
            lookups: 2_000,
            flush_bytes: 128 * 1024,
            runs: 1,
        }
    } else {
        Scale {
            writes: 500_000,
            lookups: 20_000,
            flush_bytes: 1024 * 1024,
            runs: 5,
        }
    };
    let eager = CompactionOptions {
        min_tables: 2,
        max_tables: 4,
        ..CompactionOptions::default()
    };
    let modes = [
        ("none", Mode::None),
        ("auto, default", Mode::Auto(CompactionOptions::default())),
        ("auto, eager (min 2, max 4)", Mode::Auto(eager)),
        ("one full compaction at end", Mode::FullAtEnd),
    ];

    println!(
        "{} writes of 17-byte keys and {VALUE_LEN}-byte values; MemTable flush at {} KiB; `SyncPolicy::Never`; {} run(s) per configuration; {} lookups per read measurement. Data under `{}`.\n",
        scale.writes,
        scale.flush_bytes / 1024,
        scale.runs,
        scale.lookups,
        base.display()
    );
    println!(
        "Byte counts are identical in every run of a configuration; times are median (min–max).\n"
    );

    for (workload, name) in [
        (
            Workload::Churn,
            "Churn: random keys from a space of writes/5, 10 % deletes",
        ),
        (
            Workload::UniqueKeys,
            "Unique keys: every write new, random order",
        ),
    ] {
        let results: Vec<(&str, Vec<Outcome>, Outcome)> = modes
            .iter()
            .map(|&(label, mode)| {
                let runs = (0..scale.runs)
                    .map(|_| run(&base, &scale, workload, mode, Some(0.01)))
                    .collect();
                let unfiltered = run(&base, &scale, workload, mode, None);
                (label, runs, unfiltered)
            })
            .collect();

        println!("## {name}\n");
        println!("### Write and space amplification\n");
        println!("| compaction | live data MiB | WAL MiB | flushed MiB | compaction read MiB | compaction written MiB | write amplification | tables at end | table MiB at end | space amplification |");
        println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
        for (label, runs, _) in &results {
            let r = &runs[0];
            println!(
                "| {label} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.2} | {} | {:.1} | {:.2} |",
                mib(r.live_bytes),
                mib(r.wal_bytes),
                mib(r.flush_bytes),
                mib(r.compaction_input_bytes),
                mib(r.compaction_output_bytes),
                r.write_amplification,
                r.tables,
                mib(r.table_bytes),
                r.table_bytes as f64 / r.live_bytes as f64,
            );
        }

        println!("\n### Compaction throughput, stalls and temporary space\n");
        println!("| compaction | compactions | compaction time s | input MiB/s | longest single compaction ms | load time s | largest single output MiB | sampled peak directory MiB | peak / final tables |");
        println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|");
        for (label, runs, _) in &results {
            let r = &runs[0];
            let load = spread(runs.iter().map(|r| r.load_seconds).collect(), 2);
            let peak = runs.iter().map(|r| r.sampled_peak_bytes).max().unwrap_or(0);
            let (time, throughput, longest) = if r.compactions == 0 {
                ("n/a".into(), "n/a".into(), "n/a".into())
            } else {
                (
                    spread(runs.iter().map(|r| r.compaction_seconds).collect(), 2),
                    spread(
                        runs.iter()
                            .map(|r| mib(r.compaction_input_bytes) / r.compaction_seconds)
                            .collect(),
                        0,
                    ),
                    spread(runs.iter().map(|r| r.longest_compaction_ms).collect(), 0),
                )
            };
            println!(
                "| {label} | {} | {time} | {throughput} | {longest} | {load} | {:.1} | {:.1} | {:.2} |",
                r.compactions,
                mib(r.largest_output_bytes),
                mib(peak),
                peak as f64 / r.table_bytes as f64,
            );
        }

        println!("\n### Read amplification\n");
        println!(
            "| compaction | filter | lookups | tables consulted/get | block reads/get | µs/get |"
        );
        println!("|---|---|---|---:|---:|---:|");
        for (label, runs, unfiltered) in &results {
            for (filter, outcomes) in [
                ("0.01", runs.iter().collect::<Vec<_>>()),
                ("off", vec![unfiltered]),
            ] {
                for present in [true, false] {
                    let cost = |o: &&Outcome| {
                        if present {
                            (
                                o.present.tables_per_get,
                                o.present.block_reads_per_get,
                                o.present.micros_per_get,
                            )
                        } else {
                            (
                                o.absent.tables_per_get,
                                o.absent.block_reads_per_get,
                                o.absent.micros_per_get,
                            )
                        }
                    };
                    let first = cost(&outcomes[0]);
                    println!(
                        "| {label} | {filter} | {} | {:.2} | {:.3} | {} |",
                        if present { "present" } else { "absent" },
                        first.0,
                        first.1,
                        spread(outcomes.iter().map(|o| cost(o).2).collect(), 2),
                    );
                }
            }
        }
        println!();
    }
}
