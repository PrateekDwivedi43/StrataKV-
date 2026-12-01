# Strata KV

An educational persistent key-value storage engine built incrementally to explore database internals.

## Current milestone

**Phase 6: concurrent access.** `StrataKV` supports `open`, `put`, `get`, `delete`, `flush`, `compact`, `compact_all` and `close` over byte keys and values, from any number of threads. Writes go to a checksummed write-ahead log and an in-memory `BTreeMap` MemTable. A full MemTable becomes immutable and is written to a checksummed SSTable with a Bloom filter and a sparse block index, published through an atomically replaced `MANIFEST`, after which its WAL segment is deleted. Reads search the MemTables, then tables from newest to oldest. Compaction merges neighbouring tables, discarding superseded versions. Flush and compaction can run on background threads.

Not implemented yet: block cache, multi-key snapshots, transactions, iterators/range scans, group commit.

```rust
use strata_kv::{Options, StrataKV};

let db = StrataKV::open("./data", Options::default())?;
db.put(b"user:1", b"alice")?;
assert_eq!(db.get(b"user:1")?, Some(b"alice".to_vec()));
db.delete(b"user:1")?;
db.flush()?; // MemTable -> SSTable
db.close()?;
# Ok::<(), strata_kv::Error>(())
```

## Durability guarantees (what is actually promised)

| Policy | `put`/`delete` returns `Ok` when | Survives process crash | Survives OS crash / power loss |
|---|---|---|---|
| `SyncPolicy::Always` (default) | record written **and** `fdatasync` succeeded | yes | yes (given honest hardware) |
| `SyncPolicy::Never` | OS accepted the write (page cache) | yes | **not guaranteed**; recent writes may be lost |

- No user-space write buffer: each WAL record is a single `write` before the call returns.
- `Ok` is the commit point. A write that returned an **error** may or may not be recovered, and the handle then rejects further writes (`Error::WalPoisoned`) until reopened. A failed `fsync` is never retried.
- **Exception:** `Error::FlushFailed` means the write *was* committed and only the automatic flush after it failed. The database stays consistent and retries on the next write or `flush()`.
- **SSTables and the manifest are always fsynced**, whatever the policy. `SyncPolicy` only governs per-write WAL syncs, because a manifest pointing at an unsynced table could let a power loss damage data that was acknowledged long ago.
- `flush()` writes the MemTable to a new SSTable (fsync, rename, directory fsync), replaces the manifest, and retires the old WAL. With an empty MemTable it only syncs the WAL. `close()` syncs the WAL but does **not** flush to a table (the WAL already makes the data recoverable); dropping a handle does not sync.
- Directory fsync (making file creation/rename durable) is performed on Unix only; elsewhere it is a no-op.
- One handle per directory (`LOCK` file, `Error::Locked`).

## On-disk layout

```text
<db>/LOCK            advisory lock held while open
<db>/MANIFEST        live tables and WAL segments, last_sequence, file counter (atomic replace)
<db>/NNNNNN.wal      write-ahead log(s)
<db>/NNNNNN.sst      immutable sorted tables (published by rename from NNNNNN.sst.tmp)
```

## Flush and recovery

Flush: a writer that fills the MemTable creates the next WAL segment, lists it in the manifest and freezes the MemTable (briefly, under the writer lock). The frozen MemTable is then written without blocking other writers: `NNNNNN.sst.tmp`, fsync, rename, fsync dir, re-open and validate, **replace MANIFEST (commit point)**, switch readers to the table, delete the covered segments.

On open:

1. **Inspect, changing nothing:** load `MANIFEST` (a directory without one is adopted only if it has no tables; a missing `MANIFEST` next to `.sst` files is **corruption**).
2. Open and validate every listed table against its manifest record. Every listed WAL segment must exist; an unlisted segment must be older than the listed ones or empty.
3. Replay the listed segments; sequence numbers must continue from the manifest's `last_sequence` with no gap.
4. An **incomplete final record** (or trailing zeros) of the **last** segment is a torn write. **Anything else is corruption** (`Error::Corruption { file, offset, .. }`) and the open changes no data file.
5. **Commit:** delete `*.tmp`; rewrite each live segment's valid prefix into a fresh fsynced file; republish the manifest; only then delete unlisted tables and obsolete segments.

The full contract, invariants, tests, filesystem assumptions and limits are in [docs/recovery.md](docs/recovery.md).

A damaged data block inside a table is detected when it is read: `get` returns `Err(Corruption)`, never "not found".

## Read path

For each table, newest first: reject the key if it is outside the table's key range; otherwise ask the Bloom filter; otherwise binary-search the sparse index and read and verify one data block. The first version found wins and a tombstone ends the search.

| Option | Default | Effect (new tables only) |
|---|---|---|
| `bloom_false_positive_rate` | `Some(0.01)` | about 9.6 bits per key at 1 %; `None` writes no filter |
| `table_block_bytes` | 4096 | smaller blocks: faster in-memory lookups, larger index |

`StrataKV::metrics()` counts lookups, filter checks, positives, negatives and false positives, index searches and data block read requests. Block reads are requests to the operating system, **not** physical disk I/O. `StrataKV::table_memory()` reports index and filter memory.

In a 20-table benchmark with everything in memory, a 1 % filter cut block reads for absent keys by 99 % and made those lookups about 46 times faster. Method, full results, limits and trade-offs: [docs/benchmarks.md](docs/benchmarks.md).

## Compaction

Size-tiered compaction of age-adjacent tables. **Off by default:** set `Options::auto_compaction`, or call `compact()` (one policy-selected merge) or `compact_all()` (merge everything). Reads, writes and flushes continue while it runs. Inputs are deleted only after a manifest naming the output is durable and no reader holds them. Tombstones are discarded only when the merge includes the oldest table.

In an overwrite-heavy in-memory benchmark the default policy cut space amplification from 6.05 to 2.03 and raised write amplification from 2.47 to 4.45. Design, failure behaviour, limits and full measurements: [docs/compaction.md](docs/compaction.md).

## Concurrency

Share one handle (`Arc<StrataKV>`) between threads. Writes are serialized; WAL order, sequence order and visibility order are the same. A write is visible to every read that starts after it returns. Reads never wait for disk writes, flushes or compactions. There are no multi-key snapshots.

| Option | Default | Effect |
|---|---|---|
| `background_work` | `false` | flush and compact on two background threads; check `background_error()` |
| `max_immutable_memtables` | 2 | when this many wait to be flushed, a writer flushes one itself |
| `auto_compaction` | `false` | compact after flushes |

Locks, ordering, guarantees, failure behaviour and tests: [docs/concurrency.md](docs/concurrency.md).

## Formats

- **WAL record v2**: [src/record.rs](src/record.rs). Adds a header checksum so a corrupted length field is corruption, not a torn tail.
- **SSTable v2**: specified field by field in [src/sstable/mod.rs](src/sstable/mod.rs): 12-byte header, CRC'd data blocks of sorted `(key asc, sequence desc)` entries, optional Bloom filter block ([format](src/sstable/bloom.rs)), meta block, index block (first key per block, held in memory), 48-byte footer. Every byte of a table is covered by a CRC32C. Version 1 tables (no filter) remain readable; builds before this one cannot read version 2.
- **MANIFEST, database format version 2**: specified in [src/manifest.rs](src/manifest.rs). Tracks each table's id, file name, level, size, entry count, key and sequence ranges, plus the active WAL segments. Directories written by the unreleased version-1 manifest are rejected.

All integers are little-endian and written explicitly; no struct layout is persisted.

## Known limitations

- **Writers share one lock**, held through each WAL write and sync; there is no group commit. A writer also waits when the flush queue is full, and without `background_work` the writer that fills a MemTable writes the table itself.
- **Compaction** needs temporary space for its output and produces one table per merge (no maximum table size). It does not slow writers down, so with `background_work` tables can accumulate faster than they are merged. Without compaction (the default) tables and superseded data accumulate.
- No block cache: every lookup that reaches a table reads and decodes a whole block again.
- A filter is validated (checksum and parameters) when a table is opened, but not re-checked against the table's keys.
- On non-Unix platforms, concurrent reads of the same table are serialized.
- WAL replay and manifest/table validation read whole files into memory / open every table at startup.
- A `Delete` of a missing key still writes a tombstone.
- A failed manifest publish poisons the handle (reopen to recover).
- Directory fsync is Unix-only; behavior on native Windows is untested (tests were run on Linux/WSL).
- Truncating or zeroing the end of the last WAL segment is indistinguishable from a torn write, and a torn final record that keeps its full length but has garbled content makes the open fail (see [docs/recovery.md](docs/recovery.md), L2 and L3).
- Every open rewrites the live WAL segment, so it needs that much free disk space.
- `snapshot()` shows only the active MemTable.

## Requirements and checks

Rust stable (developed with 1.100.0 on Linux/WSL).

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
```

## Invariants

1. A Put with an empty value differs from Delete; empty keys are allowed.
2. Sequence numbers are assigned by the database under the writer lock; WAL order equals sequence order.
3. A record or block is valid only after its checksum passes.
4. Published SSTables are never modified; every table holds strictly newer sequences than all older tables.
5. Unknown versions and malformed lengths fail closed.
6. Deletes are tombstone versions. Only a compaction that includes the oldest table removes them, together with every older version of the key.

## Modules

Concurrency: [docs/concurrency.md](docs/concurrency.md).

`record` WAL codec, `wal` log files, `memtable` (trait + `BTreeMemTable`), `sstable` (builder, reader, Bloom filter, format), `manifest`, `compaction` (selection and merge), `db` (`StrataKV`), `metrics`, `options`, `error`; internal: `fsutil` (all disk mutations), `fault` (test-only fault injection). Benchmarks: `examples/read_bench.rs`, `examples/compaction_bench.rs`.

## Planned milestones

1. WAL record codec (done).
2. WAL files, MemTable, `StrataKV`, recovery (done: Phase 1).
3. SSTables, manifest, flush (done: Phase 2).
   Crash recovery hardening and fault injection (done: Phase 3).
4. Bloom filters, read metrics, read benchmarks (done: Phase 4).
5. Compaction and tombstone removal (done: Phase 5).
   Concurrent access and background flush/compaction (done: Phase 6).
6. Snapshots and iterators.
