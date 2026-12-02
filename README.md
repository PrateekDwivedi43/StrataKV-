# Strata KV

An educational persistent key-value storage engine in Rust: a log-structured merge tree built in stages to explore database internals.

**Status: a learning project, not production ready.** It is tested extensively for its size, but power loss has only been simulated, it has run on one machine, and formats and APIs may change. Read [known limitations](docs/limitations.md) before relying on it.

## What it does

- `put`, `get`, `delete`, `flush`, `compact`, `close` over byte keys and values, from any number of threads
- Checksummed write-ahead log; writes are synced before they are acknowledged (by default)
- Immutable SSTables with Bloom filters and a sparse block index, published through an atomically replaced manifest
- Crash recovery that refuses damaged data instead of skipping it
- Size-tiered compaction; optional background flush and compaction
- A command-line program, `stratakv`
- One runtime dependency (`crc32c`), no `unsafe` code

Missing: range scans, snapshots, transactions, compression, group commit, block cache.

## Command line

```bash
cargo run --release --bin stratakv -- --path ./data
```

```text
stratakv> PUT name Prateek
OK
stratakv> GET name
"Prateek"
stratakv> DELETE name
OK
stratakv> EXIT
```

Also `FLUSH`, `COMPACT`, `STATS` and `HELP`; scripts through a pipe or `-c`. See the [quick start](docs/quickstart.md), the [command-line reference](docs/cli.md) and the [example scripts](examples/cli/).

## Library

```rust
use strata_kv::{Options, StrataKV};

let db = StrataKV::open("./data", Options::default())?;
db.put(b"user:1", b"alice")?;
assert_eq!(db.get(b"user:1")?, Some(b"alice".to_vec()));
db.delete(b"user:1")?;
db.flush()?; // MemTable -> SSTable (not needed for durability)
db.close()?;
# Ok::<(), strata_kv::Error>(())
```

Share the handle as `Arc<StrataKV>` between threads.

| Option | Default | Effect |
|---|---|---|
| `sync_policy` | `Always` | `Never` trades durability on power loss for speed |
| `memtable_flush_bytes` | 4 MiB | when the MemTable is written to a table |
| `bloom_false_positive_rate` | `Some(0.01)` | filter of new tables; `None` for none |
| `table_block_bytes` | 4096 | block size of new tables |
| `auto_compaction` | `false` | compact after flushes |
| `background_work` | `false` | flush and compact on background threads |
| `max_immutable_memtables` | 2 | full MemTables that may await flushing |

## Durability guarantees

| Policy | `put`/`delete` returns `Ok` when | Survives process crash | Survives power loss |
|---|---|---|---|
| `Always` (default) | the record is written **and** `fdatasync` succeeded | yes | yes, given honest hardware (simulated, not physically tested) |
| `Never` | the operating system accepted the write | yes | **not guaranteed**; recent writes may be lost |

- A write that returned an error may or may not be recovered, and the handle then rejects writes until reopened. `FlushFailed` and `CompactionFailed` are different: the write **was** saved.
- Tables and the manifest are always synced. Directory syncs happen on Unix only.
- Damaged data is reported as `Error::Corruption`. The exception: damage at the very end of the log looks like an interrupted write and is dropped.

Details: [recovery](docs/recovery.md).

## Performance

On a laptop under WSL, 100-byte values, single thread: unsynced writes in the hundreds of thousands per second; **synced writes a few hundred per second** (one disk sync each); random reads from 230k to 2.8M per second depending on where the data is. Writes do not scale with threads. Method, percentiles and caveats: [benchmarks](docs/benchmarks.md).

## Requirements and checks

Rust 1.89 or newer (the declared minimum, checked with 1.89.0; developed with 1.100.0) on Linux or WSL. macOS and native Windows are untested by the author; CI builds them as an experiment.

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets

# Long and special runs
cargo test --release --test stress -- --ignored --test-threads=1 --skip a_really_full_disk
scripts/disk-full.sh 3m                 # real out-of-space test
STRATA_STRESS=10 cargo test --release --test concurrency
scripts/fuzz.sh 300 2                   # needs nightly and cargo-fuzz
cargo bench --bench components
```

ThreadSanitizer instructions are in [concurrency](docs/concurrency.md).

## Documentation

| Document | Contents |
|---|---|
| [Architecture](docs/architecture.md) | components, invariants, read and write paths |
| [Storage format](docs/storage-format.md) | every on-disk byte |
| [Recovery](docs/recovery.md) | durability contract, fault model, invariants and tests |
| [Concurrency](docs/concurrency.md) | locks, ordering, visibility |
| [Compaction](docs/compaction.md) | selection, merge, tombstones, failures |
| [Benchmarks](docs/benchmarks.md) | methodology, results, optimizations |
| [Limitations](docs/limitations.md) | what it does not do or has not proven |
| [Roadmap](docs/implementation-roadmap.md) | what would come next |
| [Releasing](docs/releasing.md) | CI, GitHub Releases, crates.io, rustdoc on Pages |
| [Decisions](docs/technical-decisions.md) | choices and trade-offs, phase by phase |
| [Original design notes](docs/DESIGN-NOTES.md) | the starting brief |

## License

MIT. See [LICENSE](LICENSE).
