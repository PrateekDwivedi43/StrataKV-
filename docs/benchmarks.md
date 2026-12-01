# Read-path benchmarks

Point lookups with Bloom filters and the sparse index. Raw output of one run of `examples/read_bench.rs` is reproduced below, unedited apart from heading levels.

## Environment

| Item | Value |
|---|---|
| Date | 2026-11-27 |
| CPU | Intel Core i3-1005G1 @ 1.20 GHz, 4 logical CPUs |
| System | WSL 2 Ubuntu on a Windows laptop, 9.6 GiB visible to WSL |
| Rust | 1.100.0, `--release` |
| Storage | `/tmp`, a tmpfs (RAM) |

```bash
cargo run --release --example read_bench              # full run
cargo run --release --example read_bench -- --quick   # smoke run
cargo run --release --example read_bench -- --dir PATH
```

## How to read these numbers

- **All data was in memory.** The kernel reported 0 bytes read from storage. Times cover CPU work, system calls and memory copies. **Disk latency was not measured**, and no cold-cache run was made.
- One thread, one run, on a laptop. The same configuration (20 random-order tables, filter 0.01, present keys) measured 8.04 and 7.64 µs in two sections, and some passes were more than twice the median. Treat differences under roughly 30 % as noise.
- "block reads" are read requests the engine issued, not physical I/O.
- Only lookups were timed. The cost of building filters during flush, and of loading them at open, was not measured.

## Findings

**Filters on overlapping tables (section 1, 20 tables).**

| Target rate | Observed rate | Filter bits/key | Absent key: µs, block reads | Present key: µs, block reads |
|---|---:|---:|---|---|
| off | n/a | 0 | 148.91, 19.996 | 65.23, 10.430 |
| 0.1 | 0.101 | 4.79 | 15.96, 2.031 | 14.75, 1.957 |
| 0.01 | 0.0097 | 9.59 | 3.24, 0.201 | 8.04, 1.092 |
| 0.001 | 0.00099 | 14.38 | 2.13, 0.019 | 8.87, 1.009 |
| 0.0001 | 0.00009 | 19.17 | 1.85, 0.001 | 7.65, 1.001 |

- At 0.01, absent-key lookups issued 99 % fewer block reads and ran about 46 times faster; present-key lookups issued about 90 % fewer and ran about 8 times faster.
- The observed false-positive rate matched the target at every setting.
- Below 0.01, present-key time did not improve measurably: almost all of it is already the one necessary block. Absent-key time still fell.

**Key distribution (section 2).** What matters is how table key ranges overlap, which follows insertion order.

- Random order: ranges overlap, the range check rejects nothing, and filters do the work.
- Sequential order: ranges are disjoint, the range check alone limits a present lookup to one block, and filters add nothing for present keys. They still help absent keys inside a range (1.000 to 0.011 block reads).
- Keys outside every range cost about 0.7 µs with or without filters.
- Skewed (roughly Zipfian) lookups behaved like uniform ones. There is no block cache, so popularity cannot be exploited beyond the OS page cache.

**Table size (section 3).** Without filters, cost grows with the number of overlapping tables (an absent key went from 10.66 µs at 2 tables to 221.19 µs at 40). With filters it grows far more slowly (0.34 to 5.35 µs), but still grows: every table's filter is probed, and at 1 % per table, 40 tables give about 0.4 wasted block reads per absent lookup. Filters do not replace compaction.

**Block size (section 4).** Each lookup reads and decodes one whole block, so large blocks are expensive; small blocks cost index memory.

| Block target | Index bytes/key | Present key µs |
|---:|---:|---:|
| 256 | 28.50 | 4.78 |
| 1024 | 7.13 | 4.03 |
| 4096 (default) | 1.84 | 6.75 |
| 16384 | 0.47 | 20.24 |
| 65536 | 0.12 | 66.89 |

1 KiB blocks were faster than the 4 KiB default here at about four times the index memory. The default was left at 4 KiB: this run says nothing about real disks, where reads happen in pages of about 4 KiB. Measure on the target storage before changing it.

## Memory trade-offs

Held per open table, as reported by `StrataKV::table_memory`:

- **Filter:** `-ln p / (ln 2)^2` bits per key: about 4.8 bits at 10 %, 9.6 at 1 %, 14.4 at 0.1 %, 19.2 at 0.01 %. At 1 %, one million keys need about 1.2 MB. It is stored in the file too (here under 1 % of table size).
- **Index:** one entry per block, a fixed part plus the block's first key. It depends on block size and key length, not on the filter.
- With this workload (17-byte keys, 100-byte values) the defaults cost about 3 bytes of memory per key in total.
- While building a table, the writer also holds 8 bytes per distinct key until the filter is sized.
- A key present in several tables is counted in each.

## Raw output

200000 keys of 17 bytes, 100-byte values; 20000 lookups per pass; median (min–max) of 7 passes after one warm-up. Data under `/tmp`.

### 1. False-positive probability (20 overlapping tables, 4 KiB blocks)

| target | workload | µs/get | block reads/get | observed FP rate | filter memory (bytes) | bits/key | table files (bytes) | storage bytes read |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| off | present, uniform | 65.23 (60.27–73.23) | 10.430 | n/a | 0 | 0.00 | 27067620 | 0 |
| off | absent, inside key range | 148.91 (132.24–288.54) | 19.996 | n/a | 0 | 0.00 | 27067620 | 0 |
| 0.1 | present, uniform | 14.75 (13.26–18.47) | 1.957 | 0.10144 | 119820 | 4.79 | 27188000 | 0 |
| 0.1 | absent, inside key range | 15.96 (14.24–23.40) | 2.031 | 0.10155 | 119820 | 4.79 | 27188000 | 0 |
| 0.01 | present, uniform | 8.04 (6.83–12.01) | 1.092 | 0.00973 | 239640 | 9.59 | 27307820 | 0 |
| 0.01 | absent, inside key range | 3.24 (2.99–5.97) | 0.201 | 0.01007 | 239640 | 9.59 | 27307820 | 0 |
| 0.001 | present, uniform | 8.87 (7.43–10.18) | 1.009 | 0.00099 | 359440 | 14.38 | 27427620 | 0 |
| 0.001 | absent, inside key range | 2.13 (1.81–2.64) | 0.019 | 0.00097 | 359440 | 14.38 | 27427620 | 0 |
| 0.0001 | present, uniform | 7.65 (7.42–10.21) | 1.001 | 0.00009 | 479260 | 19.17 | 27547440 | 0 |
| 0.0001 | absent, inside key range | 1.85 (1.75–2.34) | 0.001 | 0.00007 | 479260 | 19.17 | 27547440 | 0 |

### 2. Key distributions (20 tables, 4 KiB blocks)

| insert order | lookups | filter | µs/get | tables consulted/get | rejected by range/get | skipped by filter/get | block reads/get |
|---|---|---|---:|---:|---:|---:|---:|
| random | present, uniform | off | 67.39 (64.10–77.65) | 10.43 | 0.00 | 0.00 | 10.430 |
| random | present, skewed | off | 74.30 (57.68–84.67) | 10.97 | 0.00 | 0.00 | 10.963 |
| random | absent, inside key range | off | 120.97 (113.73–134.99) | 20.00 | 0.00 | 0.00 | 19.996 |
| random | absent, outside key range | off | 0.67 (0.63–0.75) | 20.00 | 20.00 | 0.00 | 0.000 |
| random | present, uniform | 0.01 | 7.64 (7.30–8.59) | 10.43 | 0.00 | 9.34 | 1.092 |
| random | present, skewed | 0.01 | 7.45 (7.11–8.98) | 10.97 | 0.00 | 9.90 | 1.060 |
| random | absent, inside key range | 0.01 | 3.17 (3.02–4.53) | 20.00 | 0.00 | 19.79 | 0.201 |
| random | absent, outside key range | 0.01 | 0.72 (0.62–0.79) | 20.00 | 20.00 | 0.00 | 0.000 |
| sequential | present, uniform | off | 6.67 (5.55–7.78) | 10.46 | 9.46 | 0.00 | 1.000 |
| sequential | present, skewed | off | 5.53 (5.30–7.43) | 10.67 | 9.67 | 0.00 | 1.000 |
| sequential | absent, inside key range | off | 6.40 (5.99–7.32) | 20.00 | 19.00 | 0.00 | 1.000 |
| sequential | absent, outside key range | off | 0.65 (0.62–0.70) | 20.00 | 20.00 | 0.00 | 0.000 |
| sequential | present, uniform | 0.01 | 6.36 (5.84–7.33) | 10.46 | 9.46 | 0.00 | 1.000 |
| sequential | present, skewed | 0.01 | 5.61 (5.30–6.73) | 10.67 | 9.67 | 0.00 | 1.000 |
| sequential | absent, inside key range | 0.01 | 0.77 (0.73–1.11) | 20.00 | 19.00 | 0.99 | 0.011 |
| sequential | absent, outside key range | 0.01 | 0.64 (0.62–0.67) | 20.00 | 20.00 | 0.00 | 0.000 |

### 3. SSTable size (random insert order, same total data)

| tables | keys/table | bytes/table | filter | lookups | µs/get | block reads/get | index memory (bytes) | filter memory (bytes) |
|---:|---:|---:|---|---|---:|---:|---:|---:|
| 2 | 100000 | 13532404 | off | present, uniform | 7.48 (7.05–13.92) | 1.499 | 367764 | 0 |
| 2 | 100000 | 13532404 | off | absent, inside key range | 10.66 (9.69–12.37) | 2.000 | 367764 | 0 |
| 2 | 100000 | 13652246 | 0.01 | present, uniform | 5.32 (5.15–7.05) | 1.005 | 367764 | 239628 |
| 2 | 100000 | 13652246 | 0.01 | absent, inside key range | 0.34 (0.28–0.46) | 0.021 | 367764 | 239628 |
| 10 | 20000 | 2706624 | off | present, uniform | 32.00 (28.12–57.80) | 5.468 | 368220 | 0 |
| 10 | 20000 | 2706624 | off | absent, inside key range | 90.62 (67.05–127.27) | 9.999 | 368220 | 0 |
| 10 | 20000 | 2730615 | 0.01 | present, uniform | 8.78 (6.73–20.56) | 1.046 | 368220 | 239630 |
| 10 | 20000 | 2730615 | 0.01 | absent, inside key range | 1.61 (1.46–2.25) | 0.099 | 368220 | 239630 |
| 40 | 5000 | 676780 | off | present, uniform | 128.69 (116.81–146.28) | 20.353 | 369360 | 0 |
| 40 | 5000 | 676780 | off | absent, inside key range | 221.19 (205.92–250.03) | 39.984 | 369360 | 0 |
| 40 | 5000 | 682799 | 0.01 | present, uniform | 9.32 (8.14–13.49) | 1.193 | 369360 | 239640 |
| 40 | 5000 | 682799 | 0.01 | absent, inside key range | 5.35 (5.33–5.62) | 0.396 | 369360 | 239640 |

### 4. Block size / index density (20 tables, filter 0.01)

| block target (bytes) | index memory (bytes) | index bytes/key | lookups | µs/get | bytes requested/get |
|---:|---:|---:|---|---:|---:|
| 256 | 5700000 | 28.500 | present, uniform | 4.78 (3.89–5.97) | 301 |
| 256 | 5700000 | 28.500 | absent, inside key range | 2.36 (2.13–2.65) | 56 |
| 1024 | 1425000 | 7.125 | present, uniform | 4.03 (3.68–5.76) | 1179 |
| 1024 | 1425000 | 7.125 | absent, inside key range | 2.22 (2.14–2.57) | 218 |
| 4096 | 368220 | 1.841 | present, uniform | 6.75 (6.44–7.78) | 4540 |
| 4096 | 368220 | 1.841 | absent, inside key range | 2.70 (2.65–3.24) | 837 |
| 16384 | 93480 | 0.467 | present, uniform | 20.24 (18.15–22.66) | 17949 |
| 16384 | 93480 | 0.467 | absent, inside key range | 4.79 (4.74–5.15) | 3308 |
| 65536 | 23940 | 0.120 | present, uniform | 66.89 (66.37–70.22) | 70846 |
| 65536 | 23940 | 0.120 | absent, inside key range | 14.17 (13.06–15.58) | 13060 |
