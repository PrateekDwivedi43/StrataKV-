# StrataKV Technical Decisions (Phase 0 — proposed, pending approval)

Each entry: decision, alternatives, trade-offs. Status is **Proposed** unless marked **Existing** (already in code). Nothing here is binding until approved.

## TD-01 WAL record format and durability
- **Existing**: v1 record (magic, version, kind, seq, lengths, payload, CRC32C over all prior bytes). Strict-per-write `sync_data` is the documented first policy (DESIGN-NOTES).
- **Proposed**: keep framing; add a header CRC (v2) so length-field corruption is distinguishable from a torn tail. Sync policies: `Always` (default; `sync_data` per write) and `Never`/OS-buffered for tests and benchmarks; group commit later.
- **Alternatives**: (a) keep v1 unchanged and accept R1; (b) block-framed log like LevelDB (32 KiB blocks, record fragments) which resynchronizes after corruption; (c) trailing-length footer.
- **Trade-offs**: header CRC costs 4 bytes/record and a format bump, but costs nothing now (no persisted data). Block framing resyncs but is much more complex and enables silent skipping, which DESIGN-NOTES forbids. Keeping v1 leaves a silent-data-loss path (R1).

## TD-02 MemTable
- **Proposed**: `BTreeMap<(Vec<u8>, Reverse<u64>), Entry>` where `Entry = Put(Vec<u8>) | Delete`, behind `RwLock`, with approximate byte accounting for the flush threshold. Point lookup: `range((key, Reverse(read_seq))..).next()` and compare the user key.
- **Alternatives**: skip list (lock-free reads, much more code, needs `unsafe` or a dependency); `BTreeMap<Vec<u8>, Vec<(seq, Entry)>>` (simple, but per-key vector allocation and awkward range scans).
- **Trade-offs**: BTreeMap is std-only, safe, and ordered; readers contend on the `RwLock` with the single writer. Acceptable for an educational engine; revisit with benchmarks in Phase 7.

## TD-03 Sequence numbers
- **Proposed**: `u64`, assigned under the write mutex immediately before the WAL append, so WAL order == sequence order. Replay verifies strict increase. Next sequence after recovery = max(manifest.last_sequence, WAL max) + 1. Reserve `u64::MAX` as invalid; return an error rather than wrap.
- **Alternatives**: atomic counter outside the lock (WAL order may differ from seq order, breaking replay checks); per-key versions; timestamps.
- **Trade-offs**: the lock serializes writers, which the single-writer model already requires.

## TD-04 SSTable format
- **Proposed**: see architecture.md 4.2. Sorted `(user_key ASC, seq DESC)`, ~4 KiB CRC-protected blocks, index block, Bloom filter block, fixed footer with magic and version. Whole-file reads verify per-block CRC on every block read.
- **Alternatives**: one block per file with in-memory index (simple, not scalable); prefix-compressed restart-point blocks (smaller, more code); Parquet-style columnar (wrong access pattern).
- **Trade-offs**: no prefix compression first keeps the reader auditable; format version in footer allows adding it later.

## TD-05 Manifest and metadata
- **Proposed**: single atomically replaced CRC-protected snapshot file.
- **Alternatives**: LevelDB-style append-only manifest log of version edits plus `CURRENT` pointer.
- **Trade-offs**: snapshot rewrite is O(live files) per flush/compaction, negligible at this scale and trivially atomic (one rename). The edit log scales better but needs its own torn-tail handling. Revisit only if file counts reach tens of thousands.

## TD-06 Recovery
- **Proposed**: see architecture.md section 6. Torn tail = incomplete final record of the last WAL only; truncate then fsync. Any other invalid record fails open with file and offset. Orphan SSTs deleted; referenced-but-missing SSTs fail open. No automatic "repair and continue" mode in v1 (a separate explicit tool may come later).
- **Alternatives**: tolerant recovery that skips bad records (higher availability, silent loss, contradicts DESIGN-NOTES).
- **Open question (Q3)**: whether an all-zero tail on the last WAL (filesystem-extended file after a crash) counts as torn. Currently it would be reported as `BadMagic`.

## TD-07 Tombstone semantics
- **Existing** (DESIGN-NOTES): deletes are tombstones, not physical removal.
- **Proposed**: tombstones are dropped only in compaction into the bottommost relevant level, and only below the oldest live snapshot. Delete and empty-value Put remain distinct on disk (kind byte).
- **Trade-offs**: delayed space reclamation vs. correctness (resurrecting deleted keys is the classic LSM bug).

## TD-08 Flush lifecycle
- **Proposed**: one active + at most one immutable memtable; WAL rotates when freezing; SST written to temp, fsynced, renamed, directory fsynced, only then manifest updated, only then old WAL deleted. Writers stall if the immutable slot is still occupied.
- **Alternatives**: multiple immutable memtables (smoother throughput, more memory/complexity); flush synchronously in the writer (simplest; stalls all writes). Phase 4 may start synchronous and move to a background thread in Phase 6.

## TD-09 Compaction strategy
- **Proposed**: leveled (L0 overlapping, L1+ non-overlapping, ~10x size ratio).
- **Alternatives**: size-tiered (lower write amplification, higher read/space amplification, simpler picking); FIFO/time-window (wrong for general KV).
- **Trade-offs**: leveled gives predictable reads (one candidate file per level), at the cost of more write amplification and a more complex picker.

## TD-10 Concurrency model
- **Proposed**: single writer, many readers, immutable `Arc<Version>`, background threads with `std::thread` + `Mutex`/`Condvar`; no async, no extra crates.
- **Alternatives**: lock-free memtable; async runtime; sharding by key range.
- **Trade-offs**: simple and verifiable; limited write scalability, acceptable for scope.

## TD-11 Error handling
- **Proposed**: hand-written `Error` enum (consistent with existing `EncodeError`/`DecodeError`, no `thiserror`), with `Corruption` carrying file and offset. `DecodeError`/`EncodeError` convert into it.
- **Alternatives**: `thiserror`/`anyhow` (convenience, extra dependencies).

## TD-12 Platform and filesystem durability
- Starter `target/` shows a Linux x86_64 build; the current machine is Windows 11. Directory fsync (needed after create/rename) works via `File::open(dir)` + `sync_all` on Unix but needs `FILE_FLAG_BACKUP_SEMANTICS` on Windows, and open files cannot be deleted/renamed over on Windows.
- **Proposed**: isolate in `fsutil.rs`; treat Linux as the durability-reference platform; on Windows, make directory sync a documented best-effort no-op or implement via the Win32 flag (needs `unsafe`/a dependency — decision required, Q2).
- **Alternatives**: Linux-only (use WSL for development); implement Windows properly.

## TD-13 Dependencies
- Keep `crc32c = "0.6"` (hardware-accelerated CRC32C; its transitive build deps `rustc_version` and `semver` are unavoidable with this crate). Alternative `crc32fast` computes plain CRC32, not CRC32C, and would change the on-disk format.
- No new runtime dependencies are proposed. Bloom hashing, varints, and the LOCK file (std `File::try_lock`, stable in current Rust) can be done with std.
- One optional **dev-dependency**: `tempfile` for test directories (alternative: a ~20-line in-tree helper). Not added without approval (Q1).

## TD-14 Project hygiene (not applied; needs approval)
- Add `.gitignore` (`/target`), `rust-version` in Cargo.toml, `#![forbid(unsafe_code)]` in `lib.rs`, and CI running fmt/test/clippy. The directory is not currently a git repository.

## Risk register (from the Phase 0 audit)

Existing code (`src/record.rs`) — findings from reading it; **not** from running it (no toolchain available).

| ID | Severity | Risk |
|---|---|---|
| R1 | High | `decode` returns `Ok(None)` whenever fewer than `total_len` bytes remain, and `total_len` comes from unchecksummed length fields. A bit flip in a mid-log record's length field makes it look like a torn tail; a replay that truncates on `Ok(None)` would silently discard all later valid records. Mitigation: header CRC (TD-01), plus replay rule that only the last WAL may have a torn tail. |
| R2 | Low | Input of 1–3 bytes that are not a prefix of `STKV` returns `Ok(None)` (the magic is only compared once 4 bytes exist), so short garbage is treated as torn rather than corrupt. Fix with a prefix comparison. |
| R3 | Medium | A crash can leave a zero-filled tail; zeros decode as `BadMagic` and would fail recovery rather than truncate (Q3). |
| R4 | Medium | Codec does not (and should not) enforce sequence monotonicity; replay must, or reordered/duplicated records are accepted. |
| R5 | Low | `1 * 1024 * 1024` in `MAX_KEY_LEN` will likely trip `clippy::identity_op` under the README's `-D warnings` command. Unverified. |
| R6 | Low | `Record` has public fields, so `Record { kind: Put, value: None }` is constructible; `encode` rejects it, which is adequate. |

Planned-design risks:

| ID | Severity | Risk |
|---|---|---|
| R7 | High | Fsync failure semantics: after a failed `fsync` the page cache state is undefined; retrying can falsely succeed. WAL writer must poison itself. |
| R8 | High | Directory fsync after create/rename is required for durable file creation; Windows needs a different mechanism and forbids deleting/renaming over open files (TD-12). |
| R9 | High | Flush ordering: manifest must reference an SST only after the SST and its directory entry are durable; old WAL deleted only after the manifest is durable. |
| R10 | High | Tombstone dropped too early resurrects deleted keys (TD-07). |
| R11 | Medium | Version/file lifetime: deleting an SST still referenced by a reader (use `Arc<Version>` drop-based deletion). |
| R12 | Medium | Two processes opening one directory corrupt it; `LOCK` file required before any recovery work. |
| R13 | Medium | Unbounded memory if flush falls behind (backpressure needed, TD-08). |
| R14 | Info | Repo hygiene: not a git repository, no `.gitignore`, and `target/` was built on Linux (`/home/prateek/...`, rustc 1.100.0) and is not reusable on this Windows machine. |

## Phase 1 outcomes (implemented)

Phase 1 was scoped by the user as WAL + MemTable + `StrataKV` API + recovery (this merges the roadmap's original Phase 1 and Phase 2).

| Item | Outcome |
|---|---|
| TD-01 WAL format | **Record v2 adopted** (header CRC) because R1 was a concrete silent-data-loss flaw. Existing v1 tests were updated only where the format change required it (oversized-length test re-seals the header). `Always` is the default sync policy; `Never` is available. |
| R2 | Fixed: short non-magic prefixes now return `BadMagic`. |
| R3 / Q3 | All-zero tail on the **last** WAL is treated as torn; any other non-torn garbage is corruption. |
| R4 | Replay enforces strictly increasing sequences across files; `u64::MAX` is reserved. |
| R5 | Fixed (`1024 * 1024`). Confirmed beforehand by running clippy. |
| R7 | WAL writer poisons itself on write/sync failure; fsync is not retried (tested with an injected `LogFile`). |
| R12 | `LOCK` file with `File::try_lock`. |
| R13 | Interim guard `Options::max_memtable_bytes` returns `MemTableFull`; real backpressure arrives with flush. |
| TD-02 MemTable | `BTreeMap<(key, Reverse<seq>), Entry>` behind the `MemTable` trait; all versions retained. |
| TD-11 Errors | Hand-written `Error` enum (Io, Corruption, InvalidConfig, Serialization, Locked, WalPoisoned, MemTableFull, SequenceExhausted, LockPoisoned). |
| Q1 | `tempfile` added as a dev-dependency (requested). |
| Q2 | Linux is the durability reference platform; directory fsync is a no-op elsewhere (documented). Not yet exercised on native Windows. |
| Q5 | **Not applied**: `.gitignore`, `rust-version`, `forbid(unsafe_code)`, `git init`. |

`flush()` semantics in Phase 1: sync the WAL only. No SSTables exist, so nothing is moved out of the MemTable.

Known limits: the WAL is read fully into memory during replay; WAL files are never rotated or deleted (no flush yet); a failed `put` may still be recovered after restart (standard acknowledged-or-unknown ambiguity, documented in `db.rs`); `sync_dir` is Unix-only.

## Phase 2 outcomes (implemented: SSTables, manifest, flush)

| Item | Outcome |
|---|---|
| TD-04 SSTable | Implemented as specified in `src/sstable/mod.rs`, with one refinement: all versions of a user key are kept in a single data block (blocks are cut only at key boundaries), so a point lookup reads one block. A meta block (entry count, sequence range, min/max key) was added for range rejection and manifest cross-checks. No Bloom filter yet. |
| TD-05 Manifest | Atomically replaced snapshot file, as proposed. Created for new or Phase-1 directories. A missing manifest next to `.sst` files is corruption (a silent reset would delete all data as "orphans"). |
| TD-08 Flush | **Synchronous, under the writer lock.** Because writers are excluded, the MemTable cannot change during a flush, so no second (immutable) MemTable is needed and no write can be lost; readers capture `(MemTable lookup, table list)` under one lock acquisition and so always see a consistent view. Trade-off: writers stall during flush. Background flush is deferred. |
| Flush ordering (R9) | table fsync+rename+dir fsync, then new WAL, then manifest replace (commit point), then in-memory swap, then WAL deletion. Crash-tested by simulating each leftover state. |
| Sync policy for tables | The spec said "sync according to the durability policy". Tables and manifest are **always** fsynced: with `Never`, an unsynced table referenced by a durable manifest plus a deleted WAL could lose long-acknowledged data. `Never` only affects per-write WAL syncs. |
| Failure handling | Failure before the manifest is replaced: files deleted, state unchanged, `FlushFailed` returned (write already committed). Failure *of* the manifest replace: handle poisoned (the rename may have happened, making the old WAL obsolete on disk). |
| Options | `max_memtable_bytes` (Phase 1 hard cap, `MemTableFull`) replaced by `memtable_flush_bytes` (flush threshold, default 4 MiB). The cap only existed because flush did not. |
| Sequence safety | Manifest `last_sequence` keeps sequence numbers monotonic when the WAL is empty after a flush. Recovery checks each table's sequence range is strictly above all older tables' and that WAL records exceed `last_sequence`; the read path relies on this ("first table hit wins"). |
| Not done | Compaction, Bloom filters, block cache, tombstone GC, iterators, background threads, positional reads (table handle is mutex-guarded), Windows directory sync. |

## Phase 3 outcomes (implemented: recovery and storage correctness)

Full contract and test map: [recovery.md](recovery.md).

### Defects found in the Phase 2 code and fixed

| Defect | Fix |
|---|---|
| `flush()` after a failed WAL append or sync installed a new WAL writer, silently lifting the poisoning. Found by fault injection. | Flush refuses when the current writer is poisoned. |
| A deleted or lost live WAL was replaced silently by a new empty one. | The manifest lists active segments; each must exist. |
| Sequence gaps (lost records or segments) were accepted. | Recovery requires gapless continuation from `last_sequence`. |
| Recovery deleted files before it had finished validating. | Two stages: read-only inspection, then commit. |
| Recovered WAL bytes might exist only in the page cache (failed fsync, or `Never`), so later acknowledged writes could sit behind a hole after power loss. | Live segments are rewritten into fresh fsynced files at open. |
| The manifest just read might not be durable when old segments were deleted on its authority. | It is republished before any deletion. |
| Only the immediate parent of a new database directory was synced. | Every newly created level is synced, and the parent on every open. |

### Decisions

| Item | Decision and trade-off |
|---|---|
| Manifest v2 (database format version) | Adds levels, file names, key ranges, entry counts and active WAL segments; replaces `log_number`. v1 is rejected rather than migrated: it was never committed or released. |
| Rewrite vs. in-place truncate | Rewrite. Costs one WAL-sized write per open; in exchange recovery does not depend on the history of fsync calls on the old file. `wal::truncate_to` remains as a public utility but the database no longer calls it. |
| Fault injection | Thread-local simulator behind the filesystem helpers, active only in Unix unit tests; no feature flag and no public API. Alternative (a filesystem trait threaded through every type) is more invasive. |
| Property tests | `proptest` added as a dev-dependency (shrinking, case generation). Crash testing stays exhaustive and deterministic rather than random. |
| TD-12 (platform) | Unchanged: Linux is the reference platform; Windows durability is not provided or tested. |

## Phase 4 outcomes (implemented: Bloom filters and read optimization)

Measurements: [benchmarks.md](benchmarks.md).

| Item | Decision and trade-off |
|---|---|
| Filter | One per table, over distinct user keys **including tombstoned ones** (otherwise a delete would be skipped and an older value would reappear). Default target 1 %. Alternatives: per-block filters (finer, more format complexity), blocked or ribbon filters (faster or smaller, more code). |
| Hashing | In-tree FNV-1a 64 + SplitMix64 finalizer with double hashing; part of the file format and pinned by reference values. `std`'s hasher is not stable across releases; a hashing crate would add a dependency. Not resistant to adversarial keys. |
| Sizing | Hashes are collected while building (8 bytes per key) so the filter is sized for the exact key count. `BloomFilter::new(expected_keys, rate)` remains usable with an estimate. |
| SSTable v2 | Adds the filter block and a 48-byte footer. The reader keeps v1 support (tested against a table written by the previous build); the writer emits only v2, so older builds cannot read new tables. The manifest format is unchanged. |
| Sparse index | The existing one-key-per-block index already met the requirement and was kept. New: configurable block size, inspection of its entries, and memory reporting. |
| Metrics | Relaxed atomic counters shared per database. They count engine events only; physical I/O is not claimed. Cost: a few uncontended atomic increments per lookup, shared cache lines under concurrent reads (not measured). |
| Benchmark harness | A dependency-free example binary instead of `criterion`: simpler and reproducible, but without statistical analysis. |
| Defaults | 4 KiB blocks kept although 1 KiB was faster in memory; no disk measurement exists to justify a change. |
| Not done | Block cache, early-exit block decoding, positional reads without the per-table mutex, compaction. |

## Phase 5 outcomes (implemented: compaction)

Design and measurements: [compaction.md](compaction.md).

| Item | Decision and trade-off |
|---|---|
| TD-09 revised | **Size-tiered over age-adjacent tables**, not the leveled strategy proposed in Phase 0. It keeps the disjoint, age-ordered sequence ranges that reads depend on, so neither the read path nor the manifest layout changes. Leveled would give better read and space amplification at the cost of a new layout. |
| One output per merge | Splitting by key would interleave sequence ranges. Tables therefore have no maximum size. |
| Tombstones | Removed only when the run includes the oldest table. Range- or filter-based proofs would remove more but add risk. |
| Scheduling | On the calling thread under the writer lock. Simple to reason about; writers stall. A background thread is future work. |
| Default | Automatic compaction is **off**, so upgrading changes nothing on disk unasked. |
| Output check | The new table is fully read back (entry count, filter membership) before inputs can be deleted. Costs one extra read of the output. |
| Retirement | An input is deleted when its last in-memory reference drops, after the manifest is durable. |
| Corrupt input | Abort, delete nothing, suspend automatic compaction until reopen. |
| Manifest compatibility | Same format and version. The rule "file numbers ascend with age" was replaced by "sequence ranges ascend". A Phase 4 build rejects a manifest in which they differ, and reads one in which they happen to agree correctly. |
| API additions | `Error::CompactionFailed`, new fields in `Options` (breaking exhaustive struct literals). |

## Phase 6 outcomes (implemented: concurrent access)

Full description: [concurrency.md](concurrency.md).

| Item | Decision and trade-off |
|---|---|
| TD-10 refined | Standard-library locks and threads only; several narrow locks with a fixed order instead of one writer lock held through flush and compaction. No lock-free structures, no `unsafe`. |
| Read view | `RwLock` around the active MemTable and an `Arc<Version>` of immutable MemTables and tables. Readers clone the `Arc`. Alternative: `arc-swap` or a concurrent skip list (extra dependencies; unnecessary so far). |
| Rotation | Publishes a manifest listing the new segment before any write goes into it, keeping the rule that unlisted segments hold no data. Costs several fsyncs under the writer lock per MemTable. Alternative: let recovery accept unlisted newer segments (cheaper, weaker detection of lost files). |
| Immutable MemTables | A bounded queue, default 2. A writer that finds it full flushes the oldest itself: no separate stall protocol that could deadlock or hide errors. |
| Background work | Opt-in, so behaviour and error reporting are unchanged by default. Two threads, so a long compaction does not delay flushing. |
| Background errors | Recorded and exposed; retried at the next request, never in a busy loop. |
| Table reads | Positional reads on Unix instead of a per-table mutex; other platforms keep the mutex. |
| Group commit | Not implemented. |
| Compatibility | No format change. A manifest may now list several WAL segments, which earlier builds since Phase 3 already replay. API: new `Options` fields, `Error::ShuttingDown`. |

## Phase 7 outcomes (implemented: command-line interface)

Reference: [cli.md](cli.md).

| Item | Decision and trade-off |
|---|---|
| Placement | A binary target in `src/bin/stratakv/`, using only the public API. Parsing, argument handling and command execution are separate files with unit tests. |
| No new dependencies | Argument parsing and the line reader are hand-written. No line editing or history (would need a crate such as `rustyline`). |
| Ctrl+C | Not intercepted: it would need a signal-handling dependency, and abrupt termination is already safe under crash recovery. `EXIT` and end of input close cleanly. |
| Scripts fail fast | A script stops at the first failure unless `--keep-going`, so later commands never run on a wrong assumption. |
| Syntax | Bare words literal; quoted strings with escapes. Extra arguments are an error rather than joined, so a forgotten quote cannot store the wrong value. |
| Output safety | Values are printed quoted with control and direction-changing characters escaped. |
| `COMPACT` | Merges all tables, which is what a person typing it expects; `COMPACT STEP` uses the policy. |
| Engine fix found here | Recovery deleted every `*.tmp` file in the directory, including unrelated ones. It now removes only its own three name patterns. |

## Phase 8 outcomes (performance, stress testing and hardening)

Measurements: [benchmarks.md](benchmarks.md). Limitations: [limitations.md](limitations.md).

| Item | Decision and trade-off |
|---|---|
| Benchmark framework | Criterion for component benchmarks (added as a dev-dependency, default features off); purpose-built programs for workloads and latency percentiles, which Criterion does not report. |
| Optimization 1 | Allocation-free block scan for lookups, keeping full block validation. 2.2–3.4× faster table lookups. |
| Optimization 2 | `MemTable::for_each` (with a default implementation) so flush does not copy the MemTable. |
| Not optimized | Group commit, block cache, writer contention: larger changes to correctness-critical code. |
| Fuzzing | cargo-fuzz in `fuzz/`, seven targets, half the inputs with checksums re-applied. Found an overflow in `BloomFilter::insert` on a decoded filter. |
| Defect: absurd file numbers | A file or manifest number near 2⁶⁴ was accepted and would overflow later. Numbers of 2⁶³ or more are now corruption. |
| Hardening | `#![forbid(unsafe_code)]` in the library and CLI; `#[non_exhaustive]` on `Error`, `RecoveryInfo`, `ReadMetrics`, `StorageMetrics`, `CompactionReport` (breaking for exhaustive matches or literals). |
| Dependencies | Runtime: `crc32c` only. Development: `criterion`, `proptest`, `tempfile`. Fuzzing (separate crate): `libfuzzer-sys`. No vulnerability audit was run. |
