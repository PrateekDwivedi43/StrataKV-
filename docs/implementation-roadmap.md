# StrataKV Implementation Roadmap

> **Status update:** Phase 1 (scoped by the user as WAL + MemTable + `StrataKV` API + recovery) is **implemented**; see "Phase 1 outcomes" in [technical-decisions.md](technical-decisions.md). It absorbed the original Phase 2, so the remaining phases below shift down by one: SSTables are next. The detailed "Phase 1 — exact plan" section further down is the original Phase 0 proposal, kept for history.

Phases map onto the README "Planned milestones". Each phase ends with fmt, tests, and clippy green **on a machine with a Rust toolchain** (none is installed on the Phase 0 machine; see Prerequisites).

| Phase | README milestone | Deliverable |
|---|---|---|
| 0 | — | This audit and these documents (no code) |
| 1 | 2 | WAL file writer/reader: append, sync policy, replay, torn-tail handling |
| 2 | 3 | MemTable, sequence allocation, `Db` over WAL only (durable, no SSTables yet) |
| 3 | 4 | SSTable builder/reader, block index, Bloom filter (standalone, unit-tested) |
| 4 | 5 | Manifest, Version, flush (memtable -> L0), full recovery |
| 5 | 6 (part) | Leveled compaction, tombstone GC |
| 6 | 6 (part) | Background threads, snapshots, iterators, concurrency tests |
| 7 | 6 (part) | Fault injection, fuzzing of decoders, benchmarks |

Phase 2 is intentionally a complete durable store (WAL + memtable, unbounded memory) so crash recovery is testable before any SSTable code exists.

## Prerequisites before Phase 1 (blocking)

1. Install a Rust stable toolchain (rustup) on this machine, or confirm development happens elsewhere (e.g. WSL). Today `rustc`, `cargo` and `rustup` are not found in PowerShell or Git Bash, so no test, fmt or clippy result exists for the current code.
2. Answer the open questions below.

## Open questions (need your decision)

- **Q1** Add `tempfile` as a dev-dependency, or use an in-tree temp-dir helper? (Recommended: `tempfile`.)
- **Q2** Platform target: Linux-reference with best-effort Windows directory sync, full Windows support, or Linux/WSL only?
- **Q3** Is an all-zero tail on the last WAL a torn tail? (Recommended: yes, only if every remaining byte is zero.)
- **Q4** Approve WAL record **v2** (adds header CRC; fixes R1)? (Recommended: yes; no persisted data exists.)
- **Q5** Approve project hygiene changes (TD-14: `.gitignore`, `rust-version`, `forbid(unsafe_code)`)? They modify configuration, so they are not applied silently.

## Phase 1 — exact plan: WAL file I/O and replay

**Goal**: durable, append-only WAL files with a defined sync policy, and a replay routine that is strict about corruption. No memtable, no `Db`.

**Steps** (in order; each step compiles and passes tests before the next):

1. *(if Q4 approved)* `src/record.rs`: bump to format v2 by adding a header CRC; update existing tests accordingly; add tests that a corrupted length field yields `Err`, never `Ok(None)`, when enough header bytes are present. Fix `1 * 1024 * 1024` (likely `clippy::identity_op`). If Q4 is declined, skip the format change and record R1 as accepted risk in technical-decisions.md.
2. `src/error.rs`: `Error`/`Result`; `From<io::Error>`, `From<DecodeError>`, `From<EncodeError>`; `Corruption { file, offset, detail }`.
3. `src/wal.rs`, writer:
   - `WalWriter::create(path, SyncPolicy)` uses `create_new`, then fsyncs the parent directory.
   - `append(&Record) -> Result<()>`: encode, single `write_all`, then `sync_data` when policy is `Always`.
   - `sync()`; `len()`.
   - On any write or sync failure the writer is poisoned: later calls return an error and never retry fsync.
4. `src/wal.rs`, reader:
   - `replay(path) -> Result<Replay { records, valid_len, tail }>` with `tail = Clean | Torn { discarded_bytes }`.
   - Incomplete final record -> `Torn`; any `Err` from `decode`, or incomplete data followed by more complete data, -> `Corruption` with offset.
   - Enforces strictly increasing sequence numbers.
   - Does not modify the file. A separate `truncate_to(path, valid_len)` performs the repair, followed by fsync, and is called only by recovery code in a later phase.
5. `tests/wal_files.rs` (integration):
   - write N records, replay equals input;
   - truncate the file at every byte offset inside the last record -> `Torn`, earlier records intact;
   - flip every byte (sampled) in a non-final record -> `Corruption`;
   - non-monotonic sequence -> error;
   - empty file -> clean, zero records;
   - reopen/append after `truncate_to` -> replay returns old + new records;
   - writer refuses writes after an injected failure (test via a small `Write` abstraction, or a read-only file handle).
6. Update `README.md` milestone status; keep the "does not yet implement" list accurate.

**Files created**: `src/error.rs`, `src/wal.rs`, `tests/wal_files.rs`.
**Files modified**: `src/lib.rs` (add `pub mod error; pub mod wal;`), `README.md` (status), `src/record.rs` (only if Q4 approved), `Cargo.toml` (only if Q1 approved: `[dev-dependencies] tempfile`), `docs/technical-decisions.md` (record outcomes of Q1–Q4).
**Files untouched**: `Cargo.lock` changes only as a side effect of Q1.

**Exit criteria** (to be actually run, not assumed): `cargo fmt --all -- --check`, `cargo test`, `cargo clippy --all-targets --all-features -- -D warnings` all succeed.

## Later phases (outline)

- **Phase 2**: `memtable.rs`, `options.rs`, `db.rs`: open creates/locks dir, replays WAL into memtable, `put/get/delete` through WAL+memtable, sequence recovery, `KvStore` trait from DESIGN-NOTES. Tests: crash-simulated reopen, delete vs empty value, overwrite ordering.
- **Phase 3**: `sstable/*` standalone. Tests: round trip, every-block corruption, bloom false-negative = 0, footer/magic/version rejection, key-range lookup edge cases.
- **Phase 4**: `manifest.rs`, `version.rs`, `flush.rs`; recovery handles orphan SSTs and missing files; crash-point tests between each flush step (inject failure after each fsync/rename).
- **Phase 5**: `compaction.rs`; property test comparing the engine against a `BTreeMap` model under random put/delete/flush/compact/reopen sequences.
- **Phase 6**: background threads, snapshots, iterators, concurrent stress tests.
- **Phase 7**: fault-injecting filesystem, decoder fuzzing, benchmarks.

## Status after Phase 2

Phase 2 (SSTable writer/reader, manifest, synchronous flush, multi-table reads, recovery) is implemented; see "Phase 2 outcomes" in [technical-decisions.md](technical-decisions.md). Next: compaction and tombstone GC (with Bloom filters as a read-path improvement), then background threads, snapshots and iterators.

## Status after Phase 3

Crash recovery and storage correctness are implemented and described in [recovery.md](recovery.md). Fault injection, originally listed under the final hardening phase, was brought forward; decoder fuzzing and benchmarks remain. Compaction is next and must keep the rules at the end of recovery.md.

## Status after Phase 4

Bloom filters, read metrics and read benchmarks are implemented (SSTable format 2); see [benchmarks.md](benchmarks.md). Next: compaction and tombstone GC, following the rules at the end of [recovery.md](recovery.md).

## Status after Phase 5

Compaction and tombstone removal are implemented; see [compaction.md](compaction.md). Not yet done: background flush and compaction, snapshots, iterators, decoder fuzzing, block cache.

## Status after Phase 6

Concurrent reads and writes, immutable MemTables and optional background flush and compaction are implemented; see [concurrency.md](concurrency.md). Not yet done: snapshots, iterators, group commit, block cache, decoder fuzzing, performance measurements under concurrency.
