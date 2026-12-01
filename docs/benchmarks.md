# Benchmarks

Measurements of the final Phase 8 code, taken on 2026-12-02. Earlier per-phase measurements are in the git history; they predate the optimizations below and should not be mixed with these.

## Reproducing

Run on Linux (here: WSL) from the repository root. Pass `--quick` to the examples for a short run.

```bash
cargo bench --bench components                      # component micro-benchmarks (Criterion)
cargo run --release --example workload_bench        # operations, flush, compaction, recovery, threads
cargo run --release --example workload_bench -- --dir ~/bench-data --sections durable
cargo run --release --example workload_bench -- --dir ~/bench-data --sections maintenance,recovery --quick
cargo run --release --example memory_bench          # allocations, memory and file sizes
cargo run --release --example read_bench            # Bloom filters, distributions, table and block size
cargo run --release --example compaction_bench      # amplification and compaction cost
```

`--dir` must be on the storage you want to measure; the default is the system temporary directory.

## Environment

| Item | Value |
|---|---|
| CPU | Intel Core i3-1005G1 @ 1.20 GHz (2 cores, 4 logical) |
| System | WSL 2 on a Windows laptop, kernel 6.6.114.1, 9.6 GiB visible to WSL |
| Rust | 1.100.0, release profile |
| "tmpfs" | `/tmp`, RAM. Syncs cost nothing |
| "ext4" | the WSL virtual disk on an NVMe SSD. Syncs are real, but pass through a virtualization layer |

## Methodology

- **Latency percentiles** (`workload_bench`): every operation is timed individually with `Instant`; all samples are kept and percentiles computed by nearest rank. The timer adds a median 18 ns (p99 20 ns), included in every figure. Each dataset is run 3 times; the table shows the median of the 3 runs for p50, p95 and p99, the median and range for throughput, and the single worst latency seen.
- **Closed loop:** each thread issues its next operation when the previous one returns. Latencies therefore do not include queueing that a fixed arrival rate would produce (coordinated omission); tail figures are optimistic for open-loop use.
- **Checks:** reads verify presence and value length (or full results in the other programs).
- **Component benchmarks** use Criterion's sampling. This laptop's speed drifted by tens of percent between runs (frequency scaling and background load), so **before/after comparisons were made by building both versions and alternating them** over 7 rounds, with unchanged benchmarks as controls.
- **Memory** (`memory_bench`): a counting global allocator; requested bytes, not resident set size.
- **Profiling:** a sampling profiler was not available (`perf` needs administrator rights in this environment). Bottlenecks were located with component benchmarks, allocation counts, engine counters and thread-scaling runs. Where time goes *inside* a component is inferred, not sampled.

**Treat differences under about 30 % between separate runs as noise.** One machine, one filesystem pair, datasets that fit in memory: no result here describes behaviour on data larger than RAM.

## Findings

1. **Durable writes are bounded by the disk sync.** On ext4 a `put` took p50 2.35 ms against 2.39 ms for a bare 143-byte append plus `fdatasync`: engine overhead is not measurable. Throughput is a few hundred writes per second, and 4 threads gained nothing (p99 rose to 62 ms, one write took 3.8 s). Group commit is the missing feature.
2. **Concurrent writers hurt each other.** Without syncs, `put` throughput fell from 523k ops/s on 1 thread to 202k on 4, and p99 rose from 7.6 µs to 315 µs. Writers share one mutex. (Inferred cause: contention on that lock; not profiled.)
3. **Reads scale partly.** `get` rose from 361k ops/s on 1 thread to 988k on 4 (2.7×) on 2 physical cores.
4. **Tail latency comes from inline maintenance.** Without background threads the worst single write took up to 1.17 s (1,000,000 keys, overwrite), consistent with the longest compaction of 883 ms in that dataset's first run. Medians stayed near 1 µs.
5. **Unsynced single-thread throughput** with 100-byte values: roughly 350k–870k puts/s on load, and 230k–2.8M random gets/s, depending mainly on whether the data is still in the MemTable (the 10,000-key dataset never leaves it).
6. **Flush and compaction** ran at 187–488 MiB/s (flush) and 215–231 MiB/s (compaction) on tmpfs, but only 34–111 MiB/s for 1–4 MiB inputs on ext4, where sync cost dominates small files.
7. **Recovery** is proportional to the log: 50 ms for 100,000 records (14.7 MB), 0.9 s (0.70–1.23) for 1,000,000 (147 MB). Opening 500 tables took 6 ms (tmpfs).
8. **Amplification** (500,000 writes with overwrites, `compaction_bench`): without compaction write 2.47, space 6.05, 82 tables; default policy write 4.45, space 2.03, 4 tables; eager write 7.41, space 1.17, 1 table. With unique keys there is nothing to reclaim and compaction only costs writes (2.44 to 5.51).
9. **Temporary space:** a full compaction of non-reclaimable data peaked at twice the final size (130 MiB for 65 MiB).
10. **Memory:** about 1.2 filter bytes per key at 1 %; index bytes per key from 0.70 (16-byte values) to 57 (16 KiB values) with 4 KiB blocks. The MemTable estimate understates real heap use by 26 % for 16-byte values, 14 % for 100-byte values and under 3 % from 1 KiB.

## Optimizations made in Phase 8

Each was made and measured on its own.

### 1. Point lookups scan a block in place

**Found by:** a table lookup made 68–172 heap allocations (11–21 KB) and took about 5 µs, against 135 ns when the filter skipped the table. The reader copied every key and value of the block to return one.

**Change:** iterate over borrowed slices with the same checksum and structural validation; copy only the result.

| benchmark | before: median ns (min–max) | after: median ns (min–max) | after / before |
|---|---:|---:|---:|
| `sstable/get_present/block_4096` | 4099 (3956–4397) | 1862 (1834–2560) | **0.45** |
| `sstable/get_present/block_16384` | 15438 (15142–16817) | 4539 (4400–4700) | **0.29** |
| `database/get_table` | 4036 (3945–4326) | 1924 (1895–1998) | **0.48** |
| control: `memtable/get` | 344 (333–471) | 342 (332–407) | 0.99 |
| control: `crc32c/4096` | 222 (218–412) | 220 (218–228) | 0.99 |
| control: `database/get_memtable` | 365 (351–443) | 375 (354–392) | 1.03 |

Allocations per table lookup: 68–172 before, **3** after. (`sstable/get_absent_filtered` also read 0.80, on a path whose logic did not change; not claimed.)

### 2. Flush streams the MemTable

**Found by:** during a flush, peak extra heap equalled the size of the MemTable (up to 62.8 MiB), because it was copied before writing.

**Change:** `MemTable::for_each` visits entries in order without copying.

| peak extra heap during flush | 16 B values | 100 B | 1 KiB | 16 KiB |
|---|---:|---:|---:|---:|
| before (MiB) | 8.5 | 16.5 | 52.3 | 62.8 |
| after (MiB) | 1.3 | 1.4 | 2.1 | 0.5 |

`database/flush_10k` (tmpfs): 4.78 ms (3.64–6.05) before, 3.22 ms (2.83–4.05) after, ratio 0.67; the ranges overlap slightly, so the memory figure is the firmer result.

### Considered, not done

| Bottleneck | Why not now |
|---|---|
| One sync per durable write | Group commit changes the commit protocol; it needs its own fault-injection work |
| Writer lock contention | Same area as above |
| Whole-block read and checksum per lookup | Needs a block cache, a new component with invalidation rules |
| Record encoding and MemTable copies (5 allocations per put) | Small next to everything above |
| Bloom hashing (65–75 ns per probe) | Changing it changes the file format |

## Component benchmarks (final code)

| benchmark | estimate | interval |
|---|---:|---|
| codec/record_encode/100 | 56.075 ns | 54.033 ns – 58.728 ns |
| codec/record_decode/100 | 78.303 ns | 75.077 ns – 82.512 ns |
| codec/record_encode/4096 | 367.47 ns | 360.00 ns – 377.27 ns |
| codec/record_decode/4096 | 374.47 ns | 365.22 ns – 386.54 ns |
| codec/crc32c/4096 | 220.73 ns | 216.90 ns – 225.54 ns |
| bloom/may_contain/present | 74.513 ns | 72.783 ns – 76.887 ns |
| bloom/may_contain/absent | 64.558 ns | 63.434 ns – 66.010 ns |
| memtable/get | 351.53 ns | 337.98 ns – 369.99 ns |
| memtable/fill_10k | 3.1842 ms | 3.0946 ms – 3.2933 ms |
| memtable/snapshot_10k | 942.12 µs | 876.75 µs – 1.0520 ms |
| sstable/get_present/block_4096 | 1.8004 µs | 1.7379 µs – 1.8775 µs |
| sstable/get_present/block_16384 | 4.3248 µs | 4.1810 µs – 4.5122 µs |
| sstable/get_absent_filtered | 117.08 ns | 109.81 ns – 126.88 ns |
| sstable/iterate_10k | 1.1126 ms | 1.0823 ms – 1.1496 ms |
| sstable/build_10k | 2.7804 ms | 2.6589 ms – 2.9296 ms |
| database/get_memtable | 368.68 ns | 356.54 ns – 384.66 ns |
| database/get_table | 2.5525 µs | 2.3416 µs – 2.8225 µs |
| database/flush_10k | 2.6927 ms | 2.6151 ms – 2.7677 ms |
| database/put_no_sync_1000 | 1.3199 ms | 1.1709 ms – 1.5250 ms |

Raw program output follows, unedited apart from heading levels.

## Workloads (tmpfs)

Data under `/tmp`. Timer overhead included in every latency: median 18 ns, p99 20 ns.

#### Operations

`SyncPolicy::Never`, automatic compaction on the writing thread, 4 MiB MemTable, one thread. 3 run(s) per dataset.

##### 10000 keys, 100-byte values

| workload | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| PUT, sequential keys (load) | 865.7 (753.8–878.8) | 0.93 | 1.68 | 3.29 | 177 |
| PUT, random keys (load) | 771.6 (711.2–794.6) | 1.06 | 2.17 | 3.52 | 67 |
| GET, random present | 2761.6 (2566.9–2818.0) | 0.29 | 0.51 | 0.77 | 54 |
| GET, sequential present | 4062.7 (3108.1–4214.3) | 0.20 | 0.32 | 0.52 | 69 |
| GET, absent | 2293.0 (2288.4–3072.8) | 0.32 | 0.62 | 0.90 | 122 |
| mixed 50% GET / 50% PUT | 1069.3 (1035.6–1165.1) | 0.86 | 1.48 | 3.22 | 140 |
| mixed 95% GET / 5% PUT | 1612.8 (1437.1–2039.7) | 0.46 | 1.11 | 2.08 | 111 |
| PUT, random overwrite | 413.7 (384.1–423.3) | 1.20 | 2.70 | 4.56 | 9505 |
| DELETE, random 10% | 823.5 (821.2–916.6) | 0.95 | 1.38 | 2.88 | 36 |
| GET after deletes | 3247.1 (3017.4–3267.6) | 0.28 | 0.34 | 0.39 | 19 |

After the last phase of the first run: tables 2; write amplification 2.43; space amplification 3.33; random GET: 0.00 tables consulted and 0.000 block reads per lookup; filter memory 15843 bytes, index memory 46398 bytes; longest compaction 0 ms.

##### 100000 keys, 100-byte values

| workload | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| PUT, sequential keys (load) | 509.1 (504.4–516.8) | 0.95 | 1.84 | 3.32 | 59200 |
| PUT, random keys (load) | 420.4 (409.9–421.3) | 1.16 | 2.45 | 3.92 | 74003 |
| GET, random present | 273.4 (253.6–337.0) | 2.84 | 5.47 | 8.98 | 9460 |
| GET, sequential present | 595.6 (580.5–597.2) | 1.57 | 2.29 | 3.23 | 710 |
| GET, absent | 2222.5 (2030.0–2271.5) | 0.33 | 0.62 | 2.90 | 314 |
| mixed 50% GET / 50% PUT | 352.7 (303.7–383.7) | 1.77 | 5.08 | 8.28 | 12494 |
| mixed 95% GET / 5% PUT | 273.1 (243.2–339.1) | 3.24 | 5.99 | 10.16 | 8273 |
| PUT, random overwrite | 325.0 (315.6–425.7) | 1.39 | 2.87 | 5.38 | 77296 |
| DELETE, random 10% | 863.7 (553.0–885.4) | 0.95 | 1.40 | 2.95 | 211 |
| GET after deletes | 2196.2 (2150.9–2822.2) | 0.33 | 0.67 | 0.94 | 137 |

After the last phase of the first run: tables 6; write amplification 3.14; space amplification 2.94; random GET: 0.93 tables consulted and 0.927 block reads per lookup; filter memory 280715 bytes, index memory 417297 bytes; longest compaction 64 ms.

##### 1000000 keys, 100-byte values

| workload | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| PUT, sequential keys (load) | 434.8 (371.7–436.9) | 0.95 | 1.84 | 2.98 | 281680 |
| PUT, random keys (load) | 347.5 (344.9–372.4) | 1.15 | 2.42 | 3.92 | 321730 |
| GET, random present | 226.0 (186.9–247.2) | 3.73 | 6.88 | 10.89 | 11393 |
| GET, sequential present | 445.0 (422.5–457.8) | 1.99 | 3.35 | 4.15 | 3771 |
| GET, absent | 921.1 (823.4–931.4) | 0.78 | 3.49 | 4.91 | 3005 |
| mixed 50% GET / 50% PUT | 304.8 (294.5–311.0) | 2.04 | 5.55 | 8.23 | 66862 |
| mixed 95% GET / 5% PUT | 248.8 (242.2–265.8) | 3.58 | 6.98 | 10.83 | 5763 |
| PUT, random overwrite | 251.3 (248.5–264.6) | 1.15 | 2.37 | 3.70 | 1174887 |
| DELETE, random 10% | 517.9 (472.8–527.8) | 1.07 | 1.64 | 3.04 | 71908 |
| GET after deletes | 516.4 (282.8–524.1) | 0.95 | 3.75 | 4.90 | 8138 |

After the last phase of the first run: tables 6; write amplification 5.15; space amplification 2.14; random GET: 5.79 tables consulted and 1.045 block reads per lookup; filter memory 2069159 bytes, index memory 3038841 bytes; longest compaction 883 ms.

##### 100000 keys, 16-byte values

| workload | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| PUT, sequential keys (load) | 830.4 (826.9–835.7) | 0.93 | 1.25 | 2.46 | 8504 |
| PUT, random keys (load) | 625.1 (588.8–646.1) | 1.12 | 1.68 | 3.27 | 19950 |
| GET, random present | 266.0 (164.9–311.2) | 3.23 | 5.77 | 7.70 | 10794 |
| GET, sequential present | 525.0 (521.0–529.7) | 1.99 | 2.29 | 3.67 | 1628 |
| GET, absent | 1861.3 (1821.5–1879.1) | 0.42 | 0.58 | 3.40 | 157 |
| mixed 50% GET / 50% PUT | 458.8 (365.1–460.2) | 1.36 | 3.90 | 5.32 | 39907 |
| mixed 95% GET / 5% PUT | 350.9 (335.2–402.0) | 3.03 | 5.64 | 7.56 | 3426 |
| PUT, random overwrite | 430.7 (426.3–458.9) | 1.20 | 2.07 | 3.53 | 80187 |
| DELETE, random 10% | 396.9 (377.5–402.4) | 1.10 | 1.62 | 3.19 | 14156 |
| GET after deletes | 628.4 (624.7–639.1) | 2.29 | 3.09 | 3.91 | 53 |

After the last phase of the first run: tables 4; write amplification 4.10; space amplification 3.29; random GET: 1.30 tables consulted and 0.870 block reads per lookup; filter memory 228518 bytes, index memory 131328 bytes; longest compaction 60 ms.

##### 100000 keys, 1024-byte values

| workload | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| PUT, sequential keys (load) | 163.4 (97.1–170.6) | 1.35 | 3.11 | 4.63 | 195474 |
| PUT, random keys (load) | 167.7 (155.8–172.8) | 1.48 | 3.42 | 5.20 | 189765 |
| GET, random present | 334.0 (330.6–337.7) | 2.78 | 3.99 | 5.78 | 290 |
| GET, sequential present | 569.3 (395.0–572.6) | 1.60 | 2.33 | 3.04 | 10338 |
| GET, absent | 1455.2 (1444.6–1457.0) | 0.52 | 2.00 | 3.49 | 230 |
| mixed 50% GET / 50% PUT | 170.6 (166.8–185.2) | 2.83 | 5.67 | 8.63 | 154910 |
| mixed 95% GET / 5% PUT | 276.1 (244.4–301.8) | 2.93 | 5.16 | 7.74 | 60849 |
| PUT, random overwrite | 92.9 (73.7–100.2) | 1.51 | 3.48 | 5.03 | 489925 |
| DELETE, random 10% | 911.8 (559.4–926.9) | 0.95 | 1.54 | 2.50 | 426 |
| GET after deletes | 2828.4 (1711.1–2933.0) | 0.31 | 0.38 | 0.53 | 53 |

After the last phase of the first run: tables 5; write amplification 4.30; space amplification 1.28; random GET: 4.22 tables consulted and 1.018 block reads per lookup; filter memory 146432 bytes, index memory 1602669 bytes; longest compaction 268 ms.

##### 10000 keys, 16384-byte values

| workload | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| PUT, sequential keys (load) | 17.9 (17.2–18.6) | 7.31 | 11.83 | 35.01 | 138264 |
| PUT, random keys (load) | 20.4 (15.8–21.0) | 7.25 | 11.70 | 32.36 | 113205 |
| GET, random present | 188.4 (184.9–193.9) | 4.71 | 8.40 | 11.92 | 724 |
| GET, sequential present | 211.6 (195.1–227.1) | 4.10 | 6.51 | 10.58 | 224 |
| GET, absent | 1237.4 (1163.2–1257.0) | 0.48 | 4.17 | 5.81 | 53 |
| mixed 50% GET / 50% PUT | 34.0 (28.9–38.0) | 6.70 | 9.41 | 20.18 | 106777 |
| mixed 95% GET / 5% PUT | 129.5 (99.8–130.9) | 5.01 | 9.08 | 12.87 | 25199 |
| PUT, random overwrite | 11.8 (10.5–12.8) | 7.26 | 11.45 | 31.41 | 341296 |
| DELETE, random 10% | 993.4 (992.1–1015.2) | 0.89 | 1.22 | 2.27 | 21 |
| GET after deletes | 3529.2 (3415.1–3675.7) | 0.25 | 0.28 | 0.32 | 18 |

After the last phase of the first run: tables 5; write amplification 4.30; space amplification 2.14; random GET: 5.05 tables consulted and 1.035 block reads per lookup; filter memory 24227 bytes, index memory 1095483 bytes; longest compaction 235 ms.

#### Flush and compaction latency

100-byte values, random keys, `SyncPolicy::Never` for the writes; flushes and compactions fsync as always. 10 repetitions.

| operation | data | time ms, median (min–max) | MiB/s, median |
|---|---:|---:|---:|
| flush | 1 MiB of keys and values | 2.4 (2.2–2.7) | 488 |
| flush | 4 MiB of keys and values | 15.4 (14.7–21.4) | 304 |
| flush | 16 MiB of keys and values | 76.2 (74.2–99.0) | 245 |
| flush | 64 MiB of keys and values | 399.8 (358.4–633.2) | 187 |
| compaction | 1 MiB in 4+ tables | 5.1 (4.9–8.1) | 230 |
| compaction | 4 MiB in 4+ tables | 20.3 (20.2–20.3) | 230 |
| compaction | 16 MiB in 4+ tables | 80.9 (79.8–96.3) | 231 |
| compaction | 64 MiB in 4+ tables | 346.7 (311.1–404.5) | 215 |

#### Recovery time

Time of `StrataKV::open`, 7 consecutive opens of the same directory after one warm-up; data in the page cache. 100-byte values.

| state on disk | log bytes | tables | open ms, median (min–max) |
|---|---:|---:|---:|
| 0 records in the log | 0 | 0 | 0.07 (0.06–0.09) |
| 10000 records in the log | 1470000 | 0 | 5.00 (4.88–5.30) |
| 100000 records in the log | 14700000 | 0 | 49.51 (48.71–50.80) |
| 1000000 records in the log | 147000000 | 0 | 907.57 (695.81–1229.64) |
| 200000 keys in 1 table(s), empty log | 0 | 1 | 0.59 (0.55–0.78) |
| 200000 keys in 10 table(s), empty log | 0 | 10 | 0.66 (0.64–0.76) |
| 200000 keys in 100 table(s), empty log | 0 | 100 | 1.83 (1.58–2.72) |
| 200000 keys in 500 table(s), empty log | 0 | 500 | 6.09 (5.32–6.52) |

#### Thread scaling

200000 keys, 100-byte values, `SyncPolicy::Never`, background flush and compaction. Each thread performs 100000 operations. 3 run(s). The machine has 4 logical CPUs.

| workload, threads | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| GET, 1 | 360.9 (284.4–366.7) | 2.44 | 3.92 | 5.65 | 1267 |
| GET, 2 | 685.8 (532.0–706.6) | 2.54 | 3.94 | 5.49 | 5942 |
| GET, 4 | 987.9 (643.8–1090.9) | 3.29 | 4.14 | 6.69 | 11977 |
| GET, 8 | 947.0 (823.4–1061.1) | 3.24 | 4.13 | 6.74 | 27665 |
| mixed 90% GET / 10% PUT, 1 | 364.1 (363.9–368.9) | 2.56 | 3.69 | 5.67 | 397 |
| mixed 90% GET / 10% PUT, 2 | 634.3 (552.6–649.8) | 2.87 | 4.45 | 6.42 | 2132 |
| mixed 90% GET / 10% PUT, 4 | 805.2 (765.7–807.8) | 4.20 | 5.74 | 18.36 | 17329 |
| mixed 90% GET / 10% PUT, 8 | 677.4 (631.1–698.2) | 4.26 | 6.13 | 22.86 | 24582 |
| PUT, 1 | 523.0 (512.2–559.8) | 1.27 | 3.44 | 7.58 | 1091 |
| PUT, 2 | 258.1 (257.2–299.4) | 1.76 | 40.40 | 73.33 | 11159 |
| PUT, 4 | 201.9 (199.3–207.2) | 1.76 | 143.35 | 314.79 | 23218 |
| PUT, 8 | 209.1 (208.5–212.3) | 1.77 | 283.58 | 646.95 | 32496 |



## Durable writes (ext4)

Data under `/home/prateek/strata-test-tmp`. Timer overhead included in every latency: median 18 ns, p99 20 ns.

#### Durable writes (`SyncPolicy::Always`)

2000 PUTs of 100-byte values per thread; every write calls `fdatasync`. The first row is the same storage without the engine: append 143 bytes to a file and `fdatasync`. 3 run(s).

| workload | thousand ops/s | p50 µs | p95 µs | p99 µs | max µs |
|---|---:|---:|---:|---:|---:|
| raw append + fdatasync, 1 thread | 0.4 (0.3–0.4) | 2388.19 | 3231.49 | 5758.38 | 75135 |
| PUT, 1 thread(s) | 0.4 (0.2–0.4) | 2349.98 | 3084.55 | 3717.22 | 68713 |
| PUT, 4 thread(s) | 0.3 (0.3–0.4) | 2409.75 | 3297.07 | 61820.25 | 3810737 |



## Flush, compaction and recovery (ext4, short run)

Data under `/home/prateek/strata-test-tmp`. Timer overhead included in every latency: median 18 ns, p99 21 ns.

#### Flush and compaction latency

100-byte values, random keys, `SyncPolicy::Never` for the writes; flushes and compactions fsync as always. 3 repetitions.

| operation | data | time ms, median (min–max) | MiB/s, median |
|---|---:|---:|---:|
| flush | 1 MiB of keys and values | 34.2 (29.5–41.7) | 34 |
| flush | 4 MiB of keys and values | 65.3 (57.9–72.0) | 71 |
| compaction | 1 MiB in 4+ tables | 21.8 (20.2–24.5) | 54 |
| compaction | 4 MiB in 4+ tables | 42.0 (40.9–43.8) | 111 |

#### Recovery time

Time of `StrataKV::open`, 3 consecutive opens of the same directory after one warm-up; data in the page cache. 100-byte values.

| state on disk | log bytes | tables | open ms, median (min–max) |
|---|---:|---:|---:|
| 0 records in the log | 0 | 0 | 8.98 (8.97–9.19) |
| 10000 records in the log | 1470000 | 0 | 16.88 (16.68–17.51) |
| 200000 keys in 10 table(s), empty log | 0 | 10 | 41.83 (12.90–42.81) |



## Memory and file sizes

##### Heap allocations per operation (17-byte keys; query keys are prepared beforehand)

| keys | value bytes | operation | allocations/op | bytes allocated/op |
|---:|---:|---|---:|---:|
| 100000 | 16 | put | 5.14 | 218 |
| 100000 | 16 | get, in MemTable | 2.00 | 33 |
| 100000 | 16 | get, in a table | 3.00 | 4140 |
| 100000 | 16 | get, absent | 1.01 | 57 |
| 100000 | 100 | put | 5.14 | 470 |
| 100000 | 100 | get, in MemTable | 2.00 | 117 |
| 100000 | 100 | get, in a table | 3.00 | 4279 |
| 100000 | 100 | get, absent | 1.01 | 57 |
| 50000 | 1024 | put | 5.15 | 3251 |
| 50000 | 1024 | get, in MemTable | 2.00 | 1041 |
| 50000 | 1024 | get, in a table | 3.00 | 5281 |
| 50000 | 1024 | get, absent | 1.01 | 58 |
| 4000 | 16384 | put | 5.14 | 49323 |
| 4000 | 16384 | get, in MemTable | 2.00 | 16401 |
| 4000 | 16384 | get, in a table | 3.00 | 32827 |
| 4000 | 16384 | get, absent | 1.01 | 144 |

##### MemTable memory: the engine's estimate against measured heap

| keys | value bytes | key+value MiB | estimate MiB | measured heap MiB | measured / estimate |
|---:|---:|---:|---:|---:|---:|
| 100000 | 16 | 3.1 | 9.3 | 11.7 | 1.26 |
| 100000 | 100 | 11.2 | 17.3 | 19.7 | 1.14 |
| 50000 | 1024 | 49.6 | 52.7 | 54.3 | 1.03 |
| 4000 | 16384 | 62.6 | 62.8 | 62.9 | 1.00 |

##### Flush and compaction: file sizes and heap

| keys | value bytes | operation | table MiB written | peak extra heap MiB | filter bytes | index bytes | file / key+value | filter bytes/key | index bytes/key |
|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|
| 100000 | 16 | flush | 4.9 | 1.3 | 119814 | 69540 | 1.6 | 1.20 | 0.70 |
| 100000 | 16 | compaction of 9.9 MiB | 4.9 | 1.3 | | | 4.9 temporary table bytes (MiB) | | |
| 100000 | 100 | flush | 13.0 | 1.4 | 119814 | 183882 | 1.2 | 1.20 | 1.84 |
| 100000 | 100 | compaction of 26.0 MiB | 13.0 | 1.4 | | | 13.0 temporary table bytes (MiB) | | |
| 50000 | 1024 | flush | 51.0 | 2.1 | 59907 | 712500 | 1.0 | 1.20 | 14.25 |
| 50000 | 1024 | compaction of 102.0 MiB | 51.0 | 2.1 | | | 51.0 temporary table bytes (MiB) | | |
| 4000 | 16384 | flush | 62.8 | 0.5 | 4793 | 228000 | 1.0 | 1.20 | 57.00 |
| 4000 | 16384 | compaction of 125.6 MiB | 62.8 | 0.5 | | | 62.8 temporary table bytes (MiB) | | |


## Read path

200000 keys of 17 bytes, 100-byte values; 20000 lookups per pass; median (min–max) of 7 passes after one warm-up. Data under `/tmp`.

#### 1. False-positive probability (20 overlapping tables, 4 KiB blocks)

| target | workload | µs/get | block reads/get | observed FP rate | filter memory (bytes) | bits/key | table files (bytes) | storage bytes read |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| off | present, uniform | 20.86 (20.14–23.80) | 10.430 | n/a | 0 | 0.00 | 27067620 | 0 |
| off | absent, inside key range | 40.95 (40.06–43.24) | 19.996 | n/a | 0 | 0.00 | 27067620 | 0 |
| 0.1 | present, uniform | 4.88 (4.64–7.81) | 1.957 | 0.10144 | 119820 | 4.79 | 27188000 | 0 |
| 0.1 | absent, inside key range | 5.44 (5.38–5.99) | 2.031 | 0.10155 | 119820 | 4.79 | 27188000 | 0 |
| 0.01 | present, uniform | 3.04 (2.98–3.71) | 1.092 | 0.00973 | 239640 | 9.59 | 27307820 | 0 |
| 0.01 | absent, inside key range | 1.79 (1.73–3.45) | 0.201 | 0.01007 | 239640 | 9.59 | 27307820 | 0 |
| 0.001 | present, uniform | 2.92 (2.89–3.03) | 1.009 | 0.00099 | 359440 | 14.38 | 27427620 | 0 |
| 0.001 | absent, inside key range | 1.34 (1.32–1.38) | 0.019 | 0.00097 | 359440 | 14.38 | 27427620 | 0 |
| 0.0001 | present, uniform | 2.97 (2.87–3.02) | 1.001 | 0.00009 | 479260 | 19.17 | 27547440 | 0 |
| 0.0001 | absent, inside key range | 1.29 (1.26–2.15) | 0.001 | 0.00007 | 479260 | 19.17 | 27547440 | 0 |

#### 2. Key distributions (20 tables, 4 KiB blocks)

| insert order | lookups | filter | µs/get | tables consulted/get | rejected by range/get | skipped by filter/get | block reads/get |
|---|---|---|---:|---:|---:|---:|---:|
| random | present, uniform | off | 21.36 (20.80–26.43) | 10.43 | 0.00 | 0.00 | 10.430 |
| random | present, skewed | off | 21.75 (21.05–30.38) | 10.97 | 0.00 | 0.00 | 10.963 |
| random | absent, inside key range | off | 45.23 (40.56–55.31) | 20.00 | 0.00 | 0.00 | 19.996 |
| random | absent, outside key range | off | 0.37 (0.37–0.39) | 20.00 | 20.00 | 0.00 | 0.000 |
| random | present, uniform | 0.01 | 3.02 (2.99–3.22) | 10.43 | 0.00 | 9.34 | 1.092 |
| random | present, skewed | 0.01 | 2.79 (2.72–2.86) | 10.97 | 0.00 | 9.90 | 1.060 |
| random | absent, inside key range | 0.01 | 1.76 (1.71–1.84) | 20.00 | 0.00 | 19.79 | 0.201 |
| random | absent, outside key range | 0.01 | 0.36 (0.36–0.37) | 20.00 | 20.00 | 0.00 | 0.000 |
| sequential | present, uniform | off | 2.17 (2.16–2.38) | 10.46 | 9.46 | 0.00 | 1.000 |
| sequential | present, skewed | off | 2.03 (1.99–2.25) | 10.67 | 9.67 | 0.00 | 1.000 |
| sequential | absent, inside key range | off | 2.36 (2.31–3.74) | 20.00 | 19.00 | 0.00 | 1.000 |
| sequential | absent, outside key range | off | 0.38 (0.37–0.39) | 20.00 | 20.00 | 0.00 | 0.000 |
| sequential | present, uniform | 0.01 | 2.28 (2.24–2.37) | 10.46 | 9.46 | 0.00 | 1.000 |
| sequential | present, skewed | 0.01 | 2.16 (2.09–3.99) | 10.67 | 9.67 | 0.00 | 1.000 |
| sequential | absent, inside key range | 0.01 | 0.46 (0.46–0.47) | 20.00 | 19.00 | 0.99 | 0.011 |
| sequential | absent, outside key range | 0.01 | 0.41 (0.41–0.51) | 20.00 | 20.00 | 0.00 | 0.000 |

#### 3. SSTable size (random insert order, same total data)

| tables | keys/table | bytes/table | filter | lookups | µs/get | block reads/get | index memory (bytes) | filter memory (bytes) |
|---:|---:|---:|---|---|---:|---:|---:|---:|
| 2 | 100000 | 13532404 | off | present, uniform | 2.99 (2.93–3.08) | 1.499 | 367764 | 0 |
| 2 | 100000 | 13532404 | off | absent, inside key range | 3.92 (3.90–4.02) | 2.000 | 367764 | 0 |
| 2 | 100000 | 13652246 | 0.01 | present, uniform | 2.14 (2.12–2.19) | 1.005 | 367764 | 239628 |
| 2 | 100000 | 13652246 | 0.01 | absent, inside key range | 0.20 (0.20–0.20) | 0.021 | 367764 | 239628 |
| 10 | 20000 | 2706624 | off | present, uniform | 11.21 (10.98–14.00) | 5.468 | 368220 | 0 |
| 10 | 20000 | 2706624 | off | absent, inside key range | 22.58 (21.29–23.70) | 9.999 | 368220 | 0 |
| 10 | 20000 | 2730615 | 0.01 | present, uniform | 2.62 (2.61–2.82) | 1.046 | 368220 | 239630 |
| 10 | 20000 | 2730615 | 0.01 | absent, inside key range | 0.88 (0.87–0.98) | 0.099 | 368220 | 239630 |
| 40 | 5000 | 676780 | off | present, uniform | 44.76 (42.33–52.19) | 20.353 | 369360 | 0 |
| 40 | 5000 | 676780 | off | absent, inside key range | 88.40 (85.60–94.20) | 39.984 | 369360 | 0 |
| 40 | 5000 | 682799 | 0.01 | present, uniform | 4.21 (3.96–6.27) | 1.193 | 369360 | 239640 |
| 40 | 5000 | 682799 | 0.01 | absent, inside key range | 3.46 (3.40–3.62) | 0.396 | 369360 | 239640 |

#### 4. Block size / index density (20 tables, filter 0.01)

| block target (bytes) | index memory (bytes) | index bytes/key | lookups | µs/get | bytes requested/get |
|---:|---:|---:|---|---:|---:|
| 256 | 5700000 | 28.500 | present, uniform | 2.58 (2.53–3.06) | 301 |
| 256 | 5700000 | 28.500 | absent, inside key range | 2.55 (1.70–3.93) | 56 |
| 1024 | 1425000 | 7.125 | present, uniform | 2.50 (2.46–3.33) | 1179 |
| 1024 | 1425000 | 7.125 | absent, inside key range | 1.65 (1.61–1.74) | 218 |
| 4096 | 368220 | 1.841 | present, uniform | 3.32 (3.09–5.79) | 4540 |
| 4096 | 368220 | 1.841 | absent, inside key range | 1.80 (1.74–1.95) | 837 |
| 16384 | 93480 | 0.467 | present, uniform | 6.61 (6.30–7.17) | 17949 |
| 16384 | 93480 | 0.467 | absent, inside key range | 2.45 (2.39–5.03) | 3308 |
| 65536 | 23940 | 0.120 | present, uniform | 20.20 (19.79–22.32) | 70846 |
| 65536 | 23940 | 0.120 | absent, inside key range | 6.88 (5.48–7.69) | 13060 |


## Compaction

500000 writes of 17-byte keys and 100-byte values; MemTable flush at 1024 KiB; `SyncPolicy::Never`; 5 run(s) per configuration; 20000 lookups per read measurement. Data under `/tmp`.

Byte counts are identical in every run of a configuration; times are median (min–max).

#### Churn: random keys from a space of writes/5, 10 % deletes

##### Write and space amplification

| compaction | live data MiB | WAL MiB | flushed MiB | compaction read MiB | compaction written MiB | write amplification | tables at end | table MiB at end | space amplification |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| none | 10.0 | 65.3 | 60.3 | 0.0 | 0.0 | 2.47 | 82 | 60.3 | 6.05 |
| auto, default | 10.0 | 65.3 | 60.3 | 141.6 | 101.4 | 4.45 | 4 | 20.2 | 2.03 |
| auto, eager (min 2, max 4) | 10.0 | 65.3 | 60.3 | 301.1 | 252.5 | 7.41 | 1 | 11.6 | 1.17 |
| one full compaction at end | 10.0 | 65.3 | 60.3 | 60.3 | 11.6 | 2.70 | 1 | 11.6 | 1.17 |

##### Compaction throughput, stalls and temporary space

| compaction | compactions | compaction time s | input MiB/s | longest single compaction ms | load time s | largest single output MiB | sampled peak directory MiB | peak / final tables |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| none | 0 | n/a | n/a | n/a | 1.53 (1.50–1.95) | 0.0 | 60.7 | 1.01 |
| auto, default | 26 | 0.78 (0.75–0.84) | 181 (168–188) | 123 (112–221) | 2.28 (2.26–2.44) | 11.5 | 41.5 | 2.06 |
| auto, eager (min 2, max 4) | 81 | 1.71 (1.66–1.79) | 176 (168–182) | 139 (84–160) | 3.23 (3.14–3.36) | 11.6 | 29.6 | 2.55 |
| one full compaction at end | 1 | 0.35 (0.33–0.53) | 173 (115–183) | 348 (330–526) | 1.85 (1.78–2.02) | 11.6 | 71.9 | 6.19 |

##### Read amplification

| compaction | filter | lookups | tables consulted/get | block reads/get | µs/get |
|---|---|---|---:|---:|---:|
| none | 0.01 | present | 16.58 | 1.158 | 5.40 (5.27–5.95) |
| none | 0.01 | absent | 82.00 | 0.824 | 9.46 (9.35–12.96) |
| none | off | present | 16.58 | 16.570 | 45.89 (45.89–45.89) |
| none | off | absent | 82.00 | 81.969 | 245.83 (245.83–245.83) |
| auto, default | 0.01 | present | 3.21 | 1.023 | 4.32 (3.85–8.45) |
| auto, default | 0.01 | absent | 4.00 | 0.038 | 1.11 (1.08–1.21) |
| auto, default | off | present | 3.21 | 3.210 | 8.07 (8.07–8.07) |
| auto, default | off | absent | 4.00 | 3.998 | 10.43 (10.43–10.43) |
| auto, eager (min 2, max 4) | 0.01 | present | 1.00 | 1.000 | 3.48 (3.44–3.62) |
| auto, eager (min 2, max 4) | 0.01 | absent | 1.00 | 0.010 | 0.81 (0.79–1.46) |
| auto, eager (min 2, max 4) | off | present | 1.00 | 1.000 | 3.37 (3.37–3.37) |
| auto, eager (min 2, max 4) | off | absent | 1.00 | 1.000 | 3.42 (3.42–3.42) |
| one full compaction at end | 0.01 | present | 1.00 | 1.000 | 3.75 (3.36–4.13) |
| one full compaction at end | 0.01 | absent | 1.00 | 0.010 | 0.83 (0.80–1.14) |
| one full compaction at end | off | present | 1.00 | 1.000 | 7.49 (7.49–7.49) |
| one full compaction at end | off | absent | 1.00 | 1.000 | 3.50 (3.50–3.50) |

#### Unique keys: every write new, random order

##### Write and space amplification

| compaction | live data MiB | WAL MiB | flushed MiB | compaction read MiB | compaction written MiB | write amplification | tables at end | table MiB at end | space amplification |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| none | 55.8 | 70.1 | 65.1 | 0.0 | 0.0 | 2.44 | 87 | 65.1 | 1.17 |
| auto, default | 55.8 | 70.1 | 65.1 | 172.0 | 172.0 | 5.51 | 6 | 65.1 | 1.17 |
| auto, eager (min 2, max 4) | 55.8 | 70.1 | 65.1 | 344.2 | 344.2 | 8.59 | 4 | 65.1 | 1.17 |
| one full compaction at end | 55.8 | 70.1 | 65.1 | 65.1 | 65.1 | 3.60 | 1 | 65.1 | 1.17 |

##### Compaction throughput, stalls and temporary space

| compaction | compactions | compaction time s | input MiB/s | longest single compaction ms | load time s | largest single output MiB | sampled peak directory MiB | peak / final tables |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| none | 0 | n/a | n/a | n/a | 1.76 (1.75–2.41) | 0.0 | 65.7 | 1.01 |
| auto, default | 27 | 0.98 (0.97–1.07) | 176 (161–178) | 270 (263–278) | 2.72 (2.65–2.99) | 48.3 | 96.6 | 1.48 |
| auto, eager (min 2, max 4) | 83 | 1.97 (1.88–2.59) | 175 (133–183) | 258 (221–386) | 3.67 (3.63–4.77) | 41.5 | 83.0 | 1.27 |
| one full compaction at end | 1 | 0.91 (0.67–0.99) | 71 (66–97) | 913 (668–991) | 2.86 (2.56–3.52) | 65.1 | 130.2 | 2.00 |

##### Read amplification

| compaction | filter | lookups | tables consulted/get | block reads/get | µs/get |
|---|---|---|---:|---:|---:|
| none | 0.01 | present | 44.15 | 1.429 | 10.21 (9.52–12.71) |
| none | 0.01 | absent | 87.00 | 0.874 | 10.72 (10.47–17.22) |
| none | off | present | 44.15 | 44.136 | 218.40 (218.40–218.40) |
| none | off | absent | 87.00 | 86.978 | 266.65 (266.65–266.65) |
| auto, default | 0.01 | present | 5.61 | 1.047 | 5.28 (5.20–7.63) |
| auto, default | 0.01 | absent | 6.00 | 0.060 | 1.92 (1.86–2.14) |
| auto, default | off | present | 5.61 | 5.612 | 16.08 (16.08–16.08) |
| auto, default | off | absent | 6.00 | 5.999 | 16.35 (16.35–16.35) |
| auto, eager (min 2, max 4) | 0.01 | present | 3.48 | 1.025 | 5.65 (5.07–6.57) |
| auto, eager (min 2, max 4) | 0.01 | absent | 4.00 | 0.043 | 1.84 (1.76–2.39) |
| auto, eager (min 2, max 4) | off | present | 3.48 | 3.483 | 12.51 (12.51–12.51) |
| auto, eager (min 2, max 4) | off | absent | 4.00 | 4.000 | 19.19 (19.19–19.19) |
| one full compaction at end | 0.01 | present | 1.00 | 1.000 | 6.54 (4.85–8.86) |
| one full compaction at end | 0.01 | absent | 1.00 | 0.011 | 1.75 (1.46–2.75) |
| one full compaction at end | off | present | 1.00 | 1.000 | 5.96 (5.96–5.96) |
| one full compaction at end | off | absent | 1.00 | 1.000 | 4.86 (4.86–4.86) |


