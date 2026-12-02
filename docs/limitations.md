# Known limitations

StrataKV is an educational engine. It has been tested heavily for a project of its size, but **it is not production ready**: no real power-loss testing, no long-term use, no independent review, one development machine, and no compatibility promise.

## Durability and recovery

- Power loss is only **simulated** (see [recovery.md](recovery.md), L1). No hardware was power-cycled.
- Cutting off or zeroing the end of the last log segment cannot be told from an interrupted write; the affected records are dropped silently.
- A final log record left full length but garbled stops the database opening, although only an unacknowledged write is affected. **There is no repair tool.**
- Damaged table data is found when read, not at open.
- If every metadata and data file is lost, the directory looks new.
- Directory syncs happen on Unix only. Native Windows is untested; `/mnt/*` drives under WSL and network filesystems are unverified.

## Performance

Measured in [benchmarks.md](benchmarks.md).

- Durable writes are limited to about one `fdatasync` each: there is **no group commit**, so more writer threads do not help.
- Writers share one lock. Write throughput does not scale with threads.
- No block cache: each lookup that reaches a table reads and checksums a whole block again.
- Without `background_work`, the thread whose write fills a MemTable pays for the flush, and for compactions if enabled: long tail latencies.
- Compaction writes one table per merge, so tables and merge times grow with the data; there is no backpressure when writes outpace background compaction.
- Every open reads and rewrites the live log, replays it into memory and opens every table.
- The MemTable's memory estimate is low by up to about a quarter for very small values.

## Features that do not exist

Range scans and iterators, snapshots, transactions and atomic batches, compression, TTLs, column families, replication, encryption, online backup, configuration stored in the database, line editing in the CLI.

## Operational

- One process per database directory.
- Compaction needs free space for its output (up to the size of the data being merged); nothing checks beforehand.
- A failed write, sync or manifest update poisons the handle; the application must reopen.
- A persistent background flush failure keeps committing writes into a growing MemTable while reporting `FlushFailed`.
- No logging or tracing; background failures are visible only through `background_error()`.

## API stability

Version 0.1. Several modules (`record`, `wal`, `sstable`, `manifest`, `memtable`) are public for study, tests and tools and expose internals that are likely to change. `Error`, `RecoveryInfo`, `ReadMetrics`, `StorageMetrics` and `CompactionReport` are `#[non_exhaustive]`. `Options` is not, so adding an option breaks code that builds it without `..Options::default()`. The minimum Rust version is 1.89 (`rust-version`; `cargo check --all-targets` passes on 1.89.0, older versions were not tried).

## Project

The package is MIT licensed (see `LICENSE`). Continuous integration is configured in `.github/workflows` (format, lint, tests, documentation, minimum version; macOS and Windows as experimental), but it has not yet run on GitHub as of this writing. There is no scheduled fuzzing or sanitizer job and no automated dependency or vulnerability audit.
