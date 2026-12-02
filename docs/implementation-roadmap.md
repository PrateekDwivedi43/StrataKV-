# Roadmap

Earlier versions of this file held the Phase 0 plan and per-phase status notes; they remain in the git history. Decisions taken along the way are in [technical-decisions.md](technical-decisions.md).

## Done

| Phase | Delivered |
|---|---|
| 0 | Repository audit and design |
| 1 | Write-ahead log, MemTable, database API, recovery |
| 2 | SSTables, manifest, flush |
| 3 | Recovery hardening, fault injection, invariant tests |
| 4 | Bloom filters, sparse index options, read metrics |
| 5 | Size-tiered compaction |
| 6 | Concurrent access, background flush and compaction |
| 7 | Command-line interface |
| 8 | Benchmarks, two optimizations, stress tests, fuzzing, audit |

## Next, in suggested order

The reasons are in [benchmarks.md](benchmarks.md) and [limitations.md](limitations.md).

1. **Scheduled fuzz and sanitizer jobs and a dependency audit** in continuous integration. Basic CI, a license file and a minimum Rust version (1.89) exist.
2. **Group commit.** The largest write-side gain available: durable throughput is bounded by one sync per write. It changes the commit path, so fault-injection and ordering tests must be extended first.
3. **Block cache.** A table lookup is still dominated by reading and checksumming a block.
4. **Atomic batches** (a batch record type), which group commit and transactions build on.
5. **Iterators, range scans and snapshots.** Compaction must then keep the versions a snapshot needs.
6. **Splitting compaction output or leveled compaction**, to bound table size, stall length and temporary space. Needs a new manifest version.
7. **Compaction backpressure** and rate limiting.
8. **A repair and inspection tool** for damaged databases.
9. **Real power-loss testing** (virtual machine resets or block-level fault tools), more filesystems, and native Windows.
