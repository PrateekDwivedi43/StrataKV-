# Strata KV

An educational persistent key-value storage engine built incrementally to explore database internals.

## Current milestone

**Phase 3: crash recovery and storage correctness** (on top of SSTables). `StrataKV` supports `open`, `put`, `get`, `delete`, `flush` and `close` over byte keys and values. Writes go to a checksummed write-ahead log and an in-memory `BTreeMap` MemTable. When the MemTable reaches `Options::memtable_flush_bytes` (default 4 MiB) it is written to an immutable, checksummed SSTable, published through an atomically replaced `MANIFEST`, and the WAL it covered is deleted. Reads search the MemTable, then tables from newest to oldest.

Not implemented yet: compaction (tables accumulate), Bloom filters, block cache, snapshots, iterators/range scans, background threads.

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

Flush (under the writer lock, so no write can fall between snapshot and swap): snapshot MemTable, write `NNNNNN.sst.tmp`, fsync, rename, fsync dir, re-open and validate, create the next WAL segment, **replace MANIFEST (commit point)**, swap in an empty MemTable and add the table to the read path, delete older segments.

On open:

1. **Inspect, changing nothing:** load `MANIFEST` (a directory without one is adopted only if it has no tables; a missing `MANIFEST` next to `.sst` files is **corruption**).
2. Open and validate every listed table against its manifest record. Every listed WAL segment must exist; an unlisted segment must be older than the listed ones or empty.
3. Replay the listed segments; sequence numbers must continue from the manifest's `last_sequence` with no gap.
4. An **incomplete final record** (or trailing zeros) of the **last** segment is a torn write. **Anything else is corruption** (`Error::Corruption { file, offset, .. }`) and the open changes no data file.
5. **Commit:** delete `*.tmp`; rewrite each live segment's valid prefix into a fresh fsynced file; republish the manifest; only then delete unlisted tables and obsolete segments.

The full contract, invariants, tests, filesystem assumptions and limits are in [docs/recovery.md](docs/recovery.md).

A damaged data block inside a table is detected when it is read: `get` returns `Err(Corruption)`, never "not found".

## Formats

- **WAL record v2**: [src/record.rs](src/record.rs). Adds a header checksum so a corrupted length field is corruption, not a torn tail.
- **SSTable v1**: fully specified, field by field, in [src/sstable/mod.rs](src/sstable/mod.rs): 12-byte header, ~4 KiB CRC'd data blocks of sorted `(key asc, sequence desc)` entries, meta block, index block (first key per block, held in memory), 36-byte footer. Every byte of a table is covered by a CRC32C. All versions of a key sit in one block.
- **MANIFEST, database format version 2**: specified in [src/manifest.rs](src/manifest.rs). Tracks each table's id, file name, level, size, entry count, key and sequence ranges, plus the active WAL segments. Directories written by the unreleased version-1 manifest are rejected.

All integers are little-endian and written explicitly; no struct layout is persisted.

## Known limitations

- **Writers stall during a flush** (it runs under the writer lock); there is no background flush and no separate immutable MemTable. Readers are not blocked.
- **No compaction**: every flush adds a table, so reads slow down and space is never reclaimed; tombstones and old versions are kept forever. Lookups probe every table whose key range contains the key (no Bloom filter).
- A table's file handle sits behind a mutex, so concurrent reads of the *same* table serialize their disk I/O.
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
6. Deletes are tombstone versions, never physical removal.

## Modules

`record` WAL codec, `wal` log files, `memtable` (trait + `BTreeMemTable`), `sstable` (builder, reader, format), `manifest`, `db` (`StrataKV`), `options`, `error`; internal: `fsutil` (all disk mutations), `fault` (test-only fault injection).

## Planned milestones

1. WAL record codec (done).
2. WAL files, MemTable, `StrataKV`, recovery (done: Phase 1).
3. SSTables, manifest, flush (done: Phase 2).
   Crash recovery hardening and fault injection (done: Phase 3).
4. Compaction, tombstone GC, Bloom filters.
5. Snapshots, iterators, background flush/compaction threads, benchmarks.
