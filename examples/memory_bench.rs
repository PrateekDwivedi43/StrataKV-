//! Heap allocations and memory use, measured with a counting allocator, together
//! with the sizes the engine reports.
//!
//! ```text
//! cargo run --release --example memory_bench
//! ```
//!
//! "Heap bytes" are bytes requested from the allocator and not yet freed. The
//! allocator's own bookkeeping and rounding, and memory the operating system
//! holds for files, are not included.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use strata_kv::{Options, StrataKV, SyncPolicy};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);

fn grew(bytes: usize) {
    ALLOCATIONS.fetch_add(1, Relaxed);
    ALLOCATED.fetch_add(bytes as u64, Relaxed);
    let live = LIVE.fetch_add(bytes as u64, Relaxed) + bytes as u64;
    PEAK.fetch_max(live, Relaxed);
}

// SAFETY: every call is forwarded unchanged to the system allocator, which
// upholds the contract; this type only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        grew(layout.size());
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as u64, Relaxed);
        System.dealloc(pointer, layout)
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        LIVE.fetch_sub(layout.size() as u64, Relaxed);
        grew(size);
        System.realloc(pointer, layout, size)
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

struct Used {
    allocations: u64,
    bytes: u64,
    /// Highest live heap above the level at the start.
    peak_extra: u64,
}

fn measure(work: impl FnOnce()) -> Used {
    let (allocations, bytes) = (ALLOCATIONS.load(Relaxed), ALLOCATED.load(Relaxed));
    let live = LIVE.load(Relaxed);
    PEAK.store(live, Relaxed);
    work();
    Used {
        allocations: ALLOCATIONS.load(Relaxed) - allocations,
        bytes: ALLOCATED.load(Relaxed) - bytes,
        peak_extra: PEAK.load(Relaxed).saturating_sub(live),
    }
}

fn key(n: u64) -> Vec<u8> {
    format!("user:{n:012}").into_bytes()
}

fn options(flush: usize) -> Options {
    Options {
        sync_policy: SyncPolicy::Never,
        memtable_flush_bytes: flush,
        ..Options::default()
    }
}

const LOOKUPS: u64 = 20_000;

fn per(total: u64, count: u64) -> f64 {
    total as f64 / count as f64
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn main() {
    let shapes: [(u64, usize); 4] = [
        (100_000, 16),
        (100_000, 100),
        (50_000, 1024),
        (4_000, 16384),
    ];

    println!(
        "### Heap allocations per operation (17-byte keys; query keys are prepared beforehand)\n"
    );
    println!("| keys | value bytes | operation | allocations/op | bytes allocated/op |");
    println!("|---:|---:|---|---:|---:|");
    let mut memory_rows = Vec::new();
    let mut flush_rows = Vec::new();
    for (count, value_len) in shapes {
        let dir = tempfile::tempdir().expect("directory");
        let db = StrataKV::open(dir.path(), options(usize::MAX)).expect("open");
        // Even keys are stored; a pseudo-random order.
        let keys: Vec<Vec<u8>> = (0..count)
            .map(|i| key(2 * ((i * 2_654_435_761) % count)))
            .collect();
        let value = vec![b'v'; value_len];

        let live_before = LIVE.load(Relaxed);
        let put = measure(|| {
            for k in &keys {
                db.put(k, &value).expect("put");
            }
        });
        let heap = LIVE.load(Relaxed) - live_before;
        let estimate = db.approximate_memory_usage().expect("usage") as u64;
        let user: u64 = count * (17 + value_len as u64);
        memory_rows.push(format!(
            "| {count} | {value_len} | {:.1} | {:.1} | {:.1} | {:.2} |",
            mib(user),
            mib(estimate),
            mib(heap),
            heap as f64 / estimate as f64,
        ));
        let row = |name: &str, used: &Used, operations: u64| {
            println!(
                "| {count} | {value_len} | {name} | {:.2} | {:.0} |",
                per(used.allocations, operations),
                per(used.bytes, operations),
            );
        };
        row("put", &put, count);

        let lookups = LOOKUPS.min(count);
        let present = &keys[..lookups as usize];
        let absent: Vec<Vec<u8>> = (0..lookups)
            .map(|i| key(2 * ((i * 7919) % count) + 1))
            .collect();
        let reads = |queries: &[Vec<u8>]| {
            measure(|| {
                for k in queries {
                    std::hint::black_box(db.get(k).expect("get"));
                }
            })
        };
        row("get, in MemTable", &reads(present), lookups);

        let flush = measure(|| db.flush().expect("flush"));
        row("get, in a table", &reads(present), lookups);
        row("get, absent", &reads(&absent), lookups);

        let table_bytes: u64 = db.table_sizes().expect("sizes").iter().sum();
        let memory = db.table_memory().expect("memory");
        flush_rows.push(format!(
            "| {count} | {value_len} | flush | {:.1} | {:.1} | {} | {} | {:.1} | {:.2} | {:.2} |",
            mib(table_bytes),
            mib(flush.peak_extra),
            memory.filter_bytes,
            memory.index_bytes,
            table_bytes as f64 / user as f64,
            per(memory.filter_bytes as u64, count),
            per(memory.index_bytes as u64, count),
        ));

        // A second table that replaces everything, then merge the two.
        for k in &keys {
            db.put(k, &value).expect("put");
        }
        db.flush().expect("flush");
        let before: u64 = db.table_sizes().expect("sizes").iter().sum();
        let mut report = None;
        let compaction = measure(|| report = db.compact_all().expect("compact"));
        let report = report.expect("work");
        flush_rows.push(format!(
            "| {count} | {value_len} | compaction of {:.1} MiB | {:.1} | {:.1} | | | {:.1} temporary table bytes (MiB) | | |",
            mib(before),
            mib(report.output_bytes),
            mib(compaction.peak_extra),
            mib(report.peak_table_bytes - report.input_bytes),
        ));
    }

    println!("\n### MemTable memory: the engine's estimate against measured heap\n");
    println!("| keys | value bytes | key+value MiB | estimate MiB | measured heap MiB | measured / estimate |");
    println!("|---:|---:|---:|---:|---:|---:|");
    for row in memory_rows {
        println!("{row}");
    }
    println!("\n### Flush and compaction: file sizes and heap\n");
    println!("| keys | value bytes | operation | table MiB written | peak extra heap MiB | filter bytes | index bytes | file / key+value | filter bytes/key | index bytes/key |");
    println!("|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|");
    for row in flush_rows {
        println!("{row}");
    }
}
