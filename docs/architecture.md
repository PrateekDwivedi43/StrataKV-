# StrataKV Architecture (proposed — Phase 0, pending approval)

Status: **proposal**. Nothing here except `src/record.rs` is implemented. Decisions and their alternatives are in [technical-decisions.md](technical-decisions.md); sequencing is in [implementation-roadmap.md](implementation-roadmap.md). This document builds on, and does not replace, [DESIGN-NOTES.md](DESIGN-NOTES.md).

## 1. Scope

Single-process, embedded, byte-keyed LSM-tree store (per DESIGN-NOTES: no replication, SQL, transactions, or network). One process owns a database directory at a time (enforced by a `LOCK` file).

## 2. Component diagram

```text
                       Db  (public API: put / get / delete, later iter / snapshot)
                        |
        +---------------+-----------------------------+
        | write path                                  | read path
        v                                             v
  [write mutex] -- assign seq --> WAL append (+sync)   get(key, snapshot_seq)
        |                              |                 |
        v                              |        1. active MemTable
  Active MemTable (BTreeMap)           |        2. immutable MemTable (if any)
        |  size >= threshold           |        3. current Version -> L0 files (newest first)
        v                              |        4. L1..Ln (one candidate file/level, bloom + index)
  Immutable MemTable  <-- WAL rotate --+
        |
        v   (background flush thread)
  SSTable builder -> NNNNNN.sst (tmp -> fsync -> rename -> fsync dir)
        |
        v
  Manifest update (atomic snapshot: tmp -> fsync -> rename -> fsync dir)
        |
        v
  Version (immutable, Arc) swapped in --> old WAL deleted
        |
        v   (background compaction thread)
  Compaction: merge inputs -> new SSTs -> Manifest update -> obsolete files deleted when last Version ref drops
```

## 3. On-disk layout

```text
<db_dir>/
  LOCK               advisory exclusive lock, held for the Db lifetime
  MANIFEST           atomically replaced snapshot of live files + counters
  000007.wal         one WAL per memtable generation
  000005.sst         immutable sorted tables
  *.tmp              in-progress files; always safe to delete on open
```

File numbers come from one monotonically increasing counter persisted in the manifest.

## 4. Formats

### 4.1 WAL record (exists today: `src/record.rs`, v1)

`magic "STKV"(4) | ver(1) | kind(1) | seq(8) | key_len(4) | val_len(4) | key | value | crc32c(4)`, little-endian, CRC over everything before it. Kind 1 = Put, 2 = Delete (Delete has `val_len == 0`; an empty Put is distinct).

Proposed change (needs approval — see TD-01 / risk R1): v2 adds a 4-byte CRC over the fixed header so a corrupted length field is detected as corruption rather than looking like a torn tail. No data in this format exists in the wild, so the change is free now and costly later.

### 4.2 SSTable (proposed, Phase 3)

```text
[data block 0][data block 1] ... [filter block][index block][footer]
block   = entries... | crc32c(4)
entry   = key_len(varint) | seq(8) | kind(1) | val_len(varint) | user_key | value
index   = per data block: last_user_key, offset, length
filter  = Bloom filter over user keys (k hashes + bits), crc-protected
footer  = fixed 48 bytes: filter handle, index handle, entry count, min/max seq,
          format version, magic, crc32c
```

Entries are sorted by `(user_key ASC, seq DESC)`. Target data block ~4 KiB. No prefix compression in the first version (can be added behind a format-version bump).

### 4.3 Manifest (proposed, Phase 4)

A single CRC-protected snapshot: format version, `next_file_number`, `last_sequence`, `log_number` (WALs numbered below this are fully flushed), and per-file `{number, level, size, min_key, max_key, min_seq, max_seq}`. Replaced atomically by tmp + fsync + rename + directory fsync.

## 5. Semantics

- **Sequence numbers**: `u64`, assigned by `Db` under the write mutex, strictly increasing, assigned in the same order records hit the WAL. Codec never assigns them (README invariant 2). Recovered next sequence = `max(manifest.last_sequence, max WAL seq) + 1`.
- **Internal key ordering**: `(user_key ASC, seq DESC)`, so the first match for a user key at or below a read sequence is the visible version.
- **Tombstones**: Delete is a record with kind Delete. It shadows older Puts at any level. Compaction may drop a tombstone only when it is compacting into the bottommost level containing that key range (no older data below) and no live snapshot can still see older versions.
- **Empty value** is a valid Put and is not a delete.
- **Reads** consult sources newest to oldest and stop at the first entry for the key at or below the read sequence; a Delete entry means "not found".

## 6. Lifecycles

### Write
1. Take write mutex. 2. `seq = next_seq++`. 3. Append record to WAL; `sync_data` per policy. 4. Insert into active memtable. 5. Release. Ack only after step 3 satisfies the sync policy. If WAL append or sync fails, the WAL writer is **poisoned** and all further writes return an error (never retry fsync).

### Flush
1. Under write mutex: freeze active memtable (becomes immutable), open new WAL `N+1`, new active memtable.
2. Background: write immutable memtable to `tmp`, fsync, rename to `NNNNNN.sst`, fsync directory.
3. Write new manifest listing the SST and `log_number = N+1`; fsync; rename; fsync directory.
4. Install new Version; drop immutable memtable; delete WAL `<= N`.
A crash between any two steps is recoverable (see below).

### Recovery (on open)
1. Create dir if absent; take `LOCK`; delete `*.tmp`.
2. Load `MANIFEST` (absent = empty database; present but invalid = fail, never silently reset).
3. Delete SST files not referenced by the manifest (orphans from an interrupted flush/compaction). Fail if a referenced SST is missing.
4. Replay WALs with number `>= log_number`, in order, into a memtable. Enforce strictly increasing sequences. Only an incomplete **final** record of the **last** WAL may be a torn tail (truncate to last valid offset, then fsync). Any other invalid record is a hard error.
5. Delete WALs below `log_number`; start a fresh WAL; resume sequence numbering.

### Compaction (Phase 5)
Leveled. L0 files may overlap; L1+ are sorted and non-overlapping. Start with L0 -> L1 full-range merge, then size-triggered Ln -> Ln+1. A k-way merge emits, per user key, the newest version plus anything a live snapshot still needs; drops shadowed versions and eligible tombstones. Outputs are installed via a manifest update; inputs are deleted only after no `Version` references them.

## 7. Concurrency model

- One writer at a time (a mutex around seq assignment + WAL append + memtable insert). Group commit is a later optimization within the same lock structure.
- Many readers; each read pins `(Arc<MemTable>, Option<Arc<MemTable>>, Arc<Version>)`. Memtable behind `RwLock`; `Version` is immutable.
- One background thread for flush and one for compaction (or one combined), coordinated with `Mutex` + `Condvar`. Standard library only; no async runtime.
- Obsolete files are deleted when the last `Arc<Version>` using them drops (required on Windows, where open files cannot be deleted).
- Backpressure: if an immutable memtable is still unflushed when the active one fills, writers wait.

## 8. Proposed module structure

Existing files stay as they are. New modules are added **only in the phase that implements them** (no empty stubs).

```text
src/
  lib.rs          existing; gains `pub mod` lines per phase
  record.rs       EXISTING  WAL record codec (v1; possibly v2, see TD-01)
  error.rs        Phase 1   crate Error / Result (Io, Corruption{file,offset}, InvalidArgument, ...)
  wal.rs          Phase 1   WalWriter (append, sync policy, poison), WalReader (replay, torn-tail report)
  memtable.rs     Phase 2   BTreeMap<(key, Reverse<seq>), Entry>, size accounting
  db.rs           Phase 2   Db: open, put/get/delete, recovery orchestration, seq allocation
  options.rs      Phase 2   Options { sync_policy, memtable_bytes, ... }
  sstable/        Phase 3   mod.rs, block.rs, bloom.rs, builder.rs, reader.rs
  manifest.rs     Phase 4   snapshot encode/decode/atomic replace
  version.rs      Phase 4   immutable file set per level, lookup helpers
  flush.rs        Phase 4   memtable -> L0 SST + manifest install
  compaction.rs   Phase 5   picker, k-way merge iterator, tombstone GC
  fsutil.rs       Phase 1/4 sync_dir, atomic_replace, platform differences (see R8)
tests/            integration tests per phase (crash/torn-tail/corruption)
```

`WalReader`/`WalWriter` live in a single `wal.rs` until they outgrow it; splitting later is a mechanical move.

## 9. What this deliberately omits

Snapshots/iterators (Phase 6), batches (atomic multi-key writes need a batch record type; single-record ops only until then), compression, block cache, multi-process access, encryption.
