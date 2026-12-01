# Compaction

Compaction merges SSTables so that superseded versions and unneeded tombstones are discarded and reads have fewer tables to consult. It is off by default (`Options::auto_compaction`); `StrataKV::compact` and `StrataKV::compact_all` run it explicitly.

## Why size-tiered over neighbours

The existing layout is a list of tables ordered by age whose sequence ranges are disjoint and increasing. Reads depend on it: the first table that knows a key holds its newest version.

| Option | Fit with the current layout |
|---|---|
| **Merge a contiguous run into one table (chosen)** | The output takes the run's place, and its sequence range lies inside the run's. The invariant, read path and manifest layout are unchanged. |
| Classic size-tiered (any similar-sized tables) | Merging non-neighbours interleaves sequence ranges, so "first table wins" breaks. |
| Leveled | Needs levels, key-partitioned tables, a different read path and manifest rules. More code to get right, in exchange for better read and space amplification. |

## Table selection

`CompactionOptions::pick` looks only at file sizes, oldest first.

1. A *run* is a maximal stretch of neighbours whose largest size is at most `size_ratio` times its smallest, where sizes below `small_table_bytes` count as that value. It is cut at `max_tables_per_compaction`.
2. Among runs with at least `min_tables` members, the one with the fewest total bytes is chosen; the oldest on a tie.
3. If there is none and more than `max_tables` tables exist, the `min_tables` neighbours with the fewest total bytes are merged regardless of similarity. Without this, alternating sizes could accumulate forever.

| Setting | Default | Meaning |
|---|---:|---|
| `min_tables` | 4 | fewest tables in a size-tiered merge |
| `max_tables_per_compaction` | 10 | most inputs; bounds merge memory |
| `size_ratio` | 2.0 | similarity threshold |
| `small_table_bytes` | 1 MiB | floor used when comparing sizes |
| `max_tables` | 12 | above this, a merge is forced |

`compact_all` ignores the policy and merges every table.

## Key ranges and overlap

Selection does not consider key ranges. Tables may overlap arbitrarily; the merge handles it, and each compaction produces **at most one** table spanning the union of its inputs. The output cannot be split by key: two outputs would have interleaved sequence ranges. Consequences: output files grow with the data, and a large compaction rewrites everything in its run even where ranges do not overlap.

## Merge

A heap over one iterator per input yields entries by key ascending, then sequence descending. The first entry seen for a key is its newest and is kept; the rest are dropped. There are no snapshots, so no older version is ever needed. Memory is one decoded block per input plus the output's index and 8 bytes per distinct key for its filter; no input is loaded whole.

The merge fails with `Corruption` on: a block checksum mismatch, entries out of order (also across blocks), an entry count differing from the table's record, or two inputs holding the same key at the same sequence.

## Tombstones

A tombstone is discarded **only when the run includes the oldest table**. Then nothing older than the inputs exists, and the merge removes every older version of the key together with the tombstone. Newer tables and the MemTable hold only newer sequences.

In every other case the tombstone is copied to the output. This is deliberately conservative: older tables whose key range or filter exclude the key would also make removal safe, but that refinement is not implemented. Under the automatic policy a tombstone therefore survives until a merge reaches the oldest table; `compact_all` always removes them.

## Publication and retirement

| Step | If the process stops or the step fails |
|---|---|
| 1. Merge into `N.sst.tmp`, fsync, rename to `N.sst`, fsync directory | inputs authoritative; partial or unlisted output removed |
| 2. Re-open the output, read every block, check entry count and that the filter accepts every key | same |
| 3. Atomically replace `MANIFEST`, output in the inputs' place (**commit point**) | old or new manifest, each complete; the handle refuses writes until reopened |
| 4. Switch readers to the new list | recovery uses the manifest |
| 5. Delete each input when its last reader releases it; fsync directory | recovery removes unlisted tables |

Recovery republishes the manifest before deleting any unlisted table, so inputs are never removed on the authority of a manifest that might not be durable.

## Scheduling and concurrency

One compaction runs at a time. The merge holds no lock that reads, writes or flushes need; only publishing its manifest briefly excludes other publications. Without `background_work`, compaction runs on the calling thread: with `auto_compaction`, the thread whose write filled the MemTable flushes it and then compacts, **so that one call waits**, while other writers continue. With `background_work` a dedicated thread does it. See [concurrency.md](concurrency.md).

| Failure | Behaviour |
|---|---|
| Explicit `compact`/`compact_all` fails | error returned; no data lost |
| Automatic compaction fails after a write or flush | `Error::CompactionFailed`: the write or flush **was** committed |
| Background compaction fails | reported by `background_error()` |
| The database is closed during a compaction | the merge is abandoned and its output removed |
| An input is corrupt | nothing is deleted or published; automatic compaction stays off until reopen; the damaged file remains for inspection |
| Publishing the manifest fails | handle poisoned until reopened |

## Limits

- Compaction time grows with the data in the run. There is no backpressure when writes outpace it.
- Temporary space: inputs and output exist together. `compact_all` can need roughly as much again as the live tables.
- No free-space check is made beforehand; running out aborts the compaction and removes the output.
- One output per compaction, so there is no maximum table size.
- A corrupt table stops automatic compaction; there is no repair tool.
- Selection ignores tombstone density and key overlap.
- Snapshots, if added, will require the merge to retain older versions.

## Measurements

One run of `cargo run --release --example compaction_bench` on 2026-11-27: Intel Core i3-1005G1, WSL 2 Ubuntu, Rust 1.100.0, data on `/tmp` (tmpfs, RAM).

These measurements were taken with the Phase 5 engine, in which compaction blocked all writers; the "stall" figures describe that design. They have not been repeated since concurrent access was added.

How to read them:

- **No disk was involved.** Throughput, stall and latency figures cover CPU and memory work; fsync costs nothing on tmpfs. Real storage will be slower.
- Byte counts are exact and repeatable. Times come from a laptop and vary widely (for example 61–111 MiB/s for one configuration).
- Timings with filters are medians of 5 runs; "filter off" rows are single runs.
- Write amplification is engine-issued bytes (WAL, flushes, compaction outputs, manifests) over key and value bytes. Device-level amplification is not measured.
- Space amplification is table bytes over live key and value bytes at the end. About 1.17 is the floor here: it is the format's own overhead.
- "Tables consulted" counts tables a lookup visited, including those rejected by key range or filter.
- The sampled peak is the largest directory size seen by a thread polling every 0.5 ms (WAL included). A shorter spike could be missed.

### Findings

| Churn workload | none | auto, default | auto, eager | one full at end |
|---|---:|---:|---:|---:|
| Write amplification | 2.47 | 4.45 | 7.41 | 2.70 |
| Space amplification | 6.05 | 2.03 | 1.17 | 1.17 |
| Tables at end | 82 | 4 | 1 | 1 |
| Absent key, filter on: µs | 20.50 | 1.84 | 1.21 | 1.05 |
| Absent key, filter off: µs | 1043.69 | 68.16 | 11.56 | 11.43 |
| Present key, filter on: µs | 15.38 | 10.78 | 10.40 | 9.27 |
| Longest writer stall: ms | none | 236 | 190 | 457 |
| Sampled peak directory MiB | 60.7 | 41.5 | 29.6 | 71.9 |

- Compaction buys read and space efficiency with extra writing: eager settings wrote about three times as much as no compaction to reach one table.
- With unique keys there is nothing to reclaim: space amplification stays at 1.17 in every mode, while write amplification rises from 2.43 to 5.51 (default) and 8.59 (eager). The gain is in reads only.
- Median merge throughput was 81–135 MiB/s of input across configurations.
- **Writes stall for the whole compaction:** up to a median 348 ms under the default policy and 804 ms for a full compaction of 65 MiB.
- **Temporary space:** a full compaction of non-reclaimable data peaked at twice the final size (130.2 MiB for 65.1 MiB).

### Raw output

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
| none | 0 | n/a | n/a | n/a | 2.02 (1.98–2.44) | 0.0 | 60.7 | 1.01 |
| auto, default | 26 | 1.37 (1.27–2.30) | 103 (61–111) | 236 (186–275) | 3.53 (3.40–6.39) | 11.5 | 41.5 | 2.06 |
| auto, eager (min 2, max 4) | 81 | 3.09 (2.68–3.19) | 97 (94–112) | 190 (145–372) | 5.57 (4.82–5.63) | 11.6 | 29.6 | 2.55 |
| one full compaction at end | 1 | 0.46 (0.44–0.67) | 132 (91–138) | 457 (437–666) | 2.26 (2.25–2.57) | 11.6 | 71.9 | 6.19 |

##### Read amplification

| compaction | filter | lookups | tables consulted/get | block reads/get | µs/get |
|---|---|---|---:|---:|---:|
| none | 0.01 | present | 16.58 | 1.158 | 15.38 (13.09–16.40) |
| none | 0.01 | absent | 82.00 | 0.824 | 20.50 (19.67–23.51) |
| none | off | present | 16.58 | 16.570 | 175.20 (175.20–175.20) |
| none | off | absent | 82.00 | 81.969 | 1043.69 (1043.69–1043.69) |
| auto, default | 0.01 | present | 3.21 | 1.023 | 10.78 (9.91–11.28) |
| auto, default | 0.01 | absent | 4.00 | 0.038 | 1.84 (1.56–2.39) |
| auto, default | off | present | 3.21 | 3.210 | 39.86 (39.86–39.86) |
| auto, default | off | absent | 4.00 | 3.998 | 68.16 (68.16–68.16) |
| auto, eager (min 2, max 4) | 0.01 | present | 1.00 | 1.000 | 10.40 (8.89–16.50) |
| auto, eager (min 2, max 4) | 0.01 | absent | 1.00 | 0.010 | 1.21 (0.94–2.69) |
| auto, eager (min 2, max 4) | off | present | 1.00 | 1.000 | 11.64 (11.64–11.64) |
| auto, eager (min 2, max 4) | off | absent | 1.00 | 1.000 | 11.56 (11.56–11.56) |
| one full compaction at end | 0.01 | present | 1.00 | 1.000 | 9.27 (9.11–10.75) |
| one full compaction at end | 0.01 | absent | 1.00 | 0.010 | 1.05 (0.95–1.18) |
| one full compaction at end | off | present | 1.00 | 1.000 | 15.33 (15.33–15.33) |
| one full compaction at end | off | absent | 1.00 | 1.000 | 11.43 (11.43–11.43) |

#### Unique keys: every write new, random order

##### Write and space amplification

| compaction | live data MiB | WAL MiB | flushed MiB | compaction read MiB | compaction written MiB | write amplification | tables at end | table MiB at end | space amplification |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| none | 55.8 | 70.1 | 65.1 | 0.0 | 0.0 | 2.43 | 87 | 65.1 | 1.17 |
| auto, default | 55.8 | 70.1 | 65.1 | 172.0 | 172.0 | 5.51 | 6 | 65.1 | 1.17 |
| auto, eager (min 2, max 4) | 55.8 | 70.1 | 65.1 | 344.2 | 344.2 | 8.59 | 4 | 65.1 | 1.17 |
| one full compaction at end | 55.8 | 70.1 | 65.1 | 65.1 | 65.1 | 3.60 | 1 | 65.1 | 1.17 |

##### Compaction throughput, stalls and temporary space

| compaction | compactions | compaction time s | input MiB/s | longest single compaction ms | load time s | largest single output MiB | sampled peak directory MiB | peak / final tables |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| none | 0 | n/a | n/a | n/a | 2.18 (2.04–2.67) | 0.0 | 65.7 | 1.01 |
| auto, default | 27 | 1.27 (1.21–1.57) | 135 (109–142) | 348 (325–352) | 3.41 (3.23–4.30) | 48.3 | 96.6 | 1.48 |
| auto, eager (min 2, max 4) | 83 | 2.96 (2.44–3.30) | 116 (104–141) | 293 (276–541) | 5.23 (4.59–6.01) | 41.5 | 83.0 | 1.27 |
| one full compaction at end | 1 | 0.80 (0.70–0.96) | 81 (68–93) | 804 (703–964) | 2.93 (2.78–3.09) | 65.1 | 130.2 | 2.00 |

##### Read amplification

| compaction | filter | lookups | tables consulted/get | block reads/get | µs/get |
|---|---|---|---:|---:|---:|
| none | 0.01 | present | 44.15 | 1.429 | 25.11 (17.91–37.95) |
| none | 0.01 | absent | 87.00 | 0.874 | 28.08 (24.48–38.72) |
| none | off | present | 44.15 | 44.136 | 388.38 (388.38–388.38) |
| none | off | absent | 87.00 | 86.978 | 1122.52 (1122.52–1122.52) |
| auto, default | 0.01 | present | 5.61 | 1.047 | 14.68 (10.03–17.66) |
| auto, default | 0.01 | absent | 6.00 | 0.060 | 3.31 (2.67–5.23) |
| auto, default | off | present | 5.61 | 5.612 | 52.63 (52.63–52.63) |
| auto, default | off | absent | 6.00 | 5.999 | 74.41 (74.41–74.41) |
| auto, eager (min 2, max 4) | 0.01 | present | 3.48 | 1.025 | 14.52 (10.97–20.29) |
| auto, eager (min 2, max 4) | 0.01 | absent | 4.00 | 0.043 | 3.59 (2.38–4.46) |
| auto, eager (min 2, max 4) | off | present | 3.48 | 3.483 | 28.65 (28.65–28.65) |
| auto, eager (min 2, max 4) | off | absent | 4.00 | 4.000 | 45.85 (45.85–45.85) |
| one full compaction at end | 0.01 | present | 1.00 | 1.000 | 11.24 (10.28–15.79) |
| one full compaction at end | 0.01 | absent | 1.00 | 0.011 | 1.81 (1.73–1.88) |
| one full compaction at end | off | present | 1.00 | 1.000 | 14.59 (14.59–14.59) |
| one full compaction at end | off | absent | 1.00 | 1.000 | 15.89 (15.89–15.89) |
