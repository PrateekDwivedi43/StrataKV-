# Strata KV

An educational persistent key-value storage engine built incrementally to explore database internals.

## Current milestone

**Phase 1: WAL + MemTable + database with crash recovery.** `StrataKV` supports `open`, `put`, `get`, `delete`, `flush` and `close` over byte keys and values. Every write goes to an append-only, checksummed write-ahead log before it is applied to an in-memory `BTreeMap` MemTable. Opening a database replays the WAL.

It does **not** yet implement SSTables, a manifest, compaction, background threads, snapshots or iterators. All data lives in the WAL and the MemTable, so the whole WAL is replayed on every open and memory use is capped by `Options::max_memtable_bytes` (writes fail with `Error::MemTableFull` beyond it).

```rust
use strata_kv::{Options, StrataKV};

let db = StrataKV::open("./data", Options::default())?;
db.put(b"user:1", b"alice")?;
assert_eq!(db.get(b"user:1")?, Some(b"alice".to_vec()));
db.delete(b"user:1")?;
db.close()?;
# Ok::<(), strata_kv::Error>(())
```

## Durability guarantees (what is actually promised)

| Policy | `put`/`delete` returns `Ok` when | Survives process crash | Survives OS crash / power loss |
|---|---|---|---|
| `SyncPolicy::Always` (default) | record written **and** `fdatasync` succeeded | yes | yes (given honest hardware) |
| `SyncPolicy::Never` | OS accepted the write (page cache) | yes | **not guaranteed**; recent writes may be lost |

- There is no user-space write buffer: each record is a single `write` before the call returns.
- `Ok` is the commit point. After a crash an acknowledged write is recovered. A write that returned an **error** may or may not be recovered, and the handle then rejects further writes (`Error::WalPoisoned`) until reopened. A failed `fsync` is never retried.
- `flush()` forces a sync of the WAL regardless of policy. **It does not write SSTables** (they do not exist yet) and does not shrink the WAL or MemTable. `close()` = `flush()` + release the lock; merely dropping a handle does not sync.
- Creating the WAL file is made durable with a directory `fsync` on Unix only; on other platforms directory sync is a no-op, so a crash right after creating a database may lose the (empty) file.
- Only one handle may open a directory at a time (`LOCK` file, `Error::Locked`).

## Recovery policy

On open, `NNNNNN.wal` files are replayed in numeric order and the next sequence number is restored.

- An **incomplete final record** (or trailing zero bytes) of the **last** WAL is a torn write that was never acknowledged under `Always`. It is truncated away and reported in `recovery_info().torn_tail_bytes_discarded`.
- **Anything else is corruption** and aborts the open with `Error::Corruption { file, offset, .. }`: checksum failure in any record (including a complete but damaged last record), bad magic/version, invalid lengths, an incomplete record in a non-final file, or sequence numbers that do not strictly increase. Nothing is skipped and the damaged file is left untouched.

## Requirements

- Rust stable toolchain, Cargo (developed and tested with 1.100.0 on Linux/WSL)

## Run

```bash
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
```

## WAL record format v2

All integer fields are little-endian:

| Field | Size | Meaning |
|---|---:|---|
| Magic | 4 bytes | `STKV` |
| Version | 1 byte | `2` |
| Kind | 1 byte | `1` = Put, `2` = Delete |
| Sequence | 8 bytes | Strictly increasing operation sequence |
| Key length | 4 bytes | Key byte count |
| Value length | 4 bytes | Value byte count; zero for Delete |
| Header checksum | 4 bytes | CRC32C of the 22 bytes above |
| Payload | variable | Key followed by value (Put only) |
| Checksum | 4 bytes | CRC32C over all preceding record bytes |

v2 (vs. the earlier unreleased v1) adds the header checksum. Without it a corrupted length field looked like an incomplete record, which replay would treat as a torn tail and truncate, silently discarding every later record. Now the lengths are only trusted once the header verifies, so such damage is reported as corruption. v1 files are rejected (`UnsupportedVersion`); none were ever written by this code.

## Invariants

1. A Put with an empty value is different from Delete; empty keys are allowed.
2. Sequence numbers are assigned by the database layer under the write lock, so WAL order equals sequence order; the codec never assigns them.
3. A record is valid only after its checksums pass.
4. Decoding one record reports the exact number of bytes consumed.
5. Unknown versions and malformed lengths fail closed.
6. Deletes are tombstone versions, never physical removal.

## Modules

- `record`: WAL record codec. `wal`: file writer, replay, truncation. `memtable`: `MemTable` trait and `BTreeMemTable`. `db`: `StrataKV`. `options`, `error`.

## Planned milestones

1. WAL record codec (done).
2. WAL files, replay, MemTable, `StrataKV` API, recovery (done: Phase 1).
3. SSTable writer/reader, block index, and Bloom filter.
4. Manifest, flush orchestration (MemTable to SSTable), full recovery.
5. Compaction, tombstone GC.
6. Snapshots, iterators, background threads, benchmarks.
