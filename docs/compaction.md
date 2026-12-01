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

Full method and output: [benchmarks.md](benchmarks.md). In a 500,000-write run with many overwrites (data in RAM):

| | none | auto, default | auto, eager | one full at end |
|---|---:|---:|---:|---:|
| Write amplification | 2.47 | 4.45 | 7.41 | 2.70 |
| Space amplification | 6.05 | 2.03 | 1.17 | 1.17 |
| Tables at end | 82 | 4 | 1 | 1 |
| Absent key, filter on: µs | 9.46 | 1.11 | 0.81 | 0.83 |
| Absent key, filter off: µs | 245.83 | 10.43 | 3.42 | 3.50 |
| Longest single compaction: ms | none | 123 | 139 | 348 |

With unique keys nothing can be reclaimed: space amplification stays 1.17 while write amplification rises from 2.44 to 5.51 (default) and 8.59 (eager). A full compaction of that data took a median 913 ms and needed twice its size on disk while running.
