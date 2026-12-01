# Concurrency

A `StrataKV` handle is `Send + Sync`. Any number of threads may call `get`, `put`, `delete`, `flush`, `compact` and `compact_all` on it at the same time. One process may hold a database directory (`LOCK` file).

The design uses only the standard library's locks and threads, with no `unsafe` code and no lock-free structures.

## Threads

| Thread | Exists when | Does |
|---|---|---|
| Callers | always | reads, writes; flush and compaction unless background work is on |
| `strata-flush` | `Options::background_work` | writes immutable MemTables to tables |
| `strata-compaction` | `Options::background_work` | runs the automatic policy when `auto_compaction` is on |

## Shared state and lock ownership

| Lock | Protects | Held during disk I/O? |
|---|---|---|
| `writer` (mutex) | active WAL segment, next sequence number | yes: WAL append and sync; segment rotation (file creation, manifest publication) |
| `flush_lock` (mutex) | the right to flush | yes: the whole table write |
| `compaction_lock` (mutex) | the right to compact | yes: the whole merge |
| `manifest` (mutex) | the on-disk manifest; changes to the table list | yes: manifest publication only |
| `state` (read-write lock) | active MemTable, pointer to the current `Version` | **never** |
| `stats` (mutex) | storage counters | never |
| `signals` (mutex + condition variable) | background requests, progress, errors | never |

Without locks: the next file number, the `poisoned`, `shutting_down` and `compaction_suspended` flags, and the read counters (atomics). Immutable MemTables, `Version`s and tables are never modified after they are shared.

**Lock order**, outermost first:

```text
writer -> flush_lock | compaction_lock -> manifest -> state -> stats -> signals
```

`flush_lock` and `compaction_lock` are never held together. A thread takes locks only left to right and may skip any, so no cycle of waiting threads can form. `signals` is innermost: nothing is acquired while it is held, and waiting on its condition variable releases it. The condition variable is waited on only by background workers and `wait_for_background`.

## The read view

```text
state (RwLock)
  active MemTable          changes in place, under the write side of the lock
  Arc<Version>             never changes; replaced as a whole
    immutable MemTables    newest first
    tables                 newest first
```

A read locks `state` for reading, looks in the active MemTable, clones the `Arc<Version>`, unlocks, and searches the rest without any engine lock. Because both are captured in one acquisition, the view is complete: a flush moving data from a MemTable to a table happens entirely before or entirely after it.

## WAL synchronization

Writers are serialized by `writer`. Under it a write takes the next sequence number, appends one record, syncs it according to the policy, and inserts it into the active MemTable. So for all writes:

**WAL order = sequence order = the order in which they become visible.**

There is no group commit: under `SyncPolicy::Always` each write performs its own `fdatasync`, and concurrent writers queue behind it.

## MemTable synchronization and rotation

Inserts take the write side of `state` briefly. When the active MemTable reaches its threshold, the writer that filled it **rotates**, still holding `writer`:

1. If the queue of immutable MemTables is full, help flush the oldest (backpressure).
2. Under `SyncPolicy::Never`, sync the segment being closed. Only the last segment may end torn.
3. Create the next WAL segment and publish a manifest that lists it. Nothing is written to an unlisted segment.
4. Move the MemTable into a new `Version` and switch the writer to the new segment.

## Flush coordination

Immutable MemTables are flushed strictly oldest first by whoever holds `flush_lock`: a background worker, a writer, or a `flush()` caller. This keeps table sequence ranges in age order. The table is written holding only `flush_lock`; then, under `manifest`, it is published and swapped into the read view.

Without background work, the writer that rotated releases `writer` and flushes on its own thread, so **other writers continue** meanwhile. They stall only when the queue is full.

Memory held by MemTables is bounded by roughly `(max_immutable_memtables + 2) x memtable_flush_bytes` while flushing works. If flushing keeps failing, the queue stays full, and each further write commits, returns `FlushFailed` and grows the active MemTable.

## Compaction coordination

One compaction at a time (`compaction_lock`). Its run is chosen under `manifest`, merged without it, and published under it again. Meanwhile flushes may append newer tables; only compaction removes tables, so the chosen run is still there and still contiguous (checked before publishing).

An input file is deleted when the last `Arc` to it is dropped, so a reader holding an older `Version` keeps using it. On Unix the reader's open file stays valid in any case.

## Reader visibility guarantees

1. A write is visible to every read that **starts after the write returned**.
2. A read concurrent with a write returns the value before or after it, never anything else.
3. Reads of one key never go backwards: after observing a write, a later read does not observe an older one.
4. A write is never visible before it is in the WAL (and synced, under `Always`). It can be visible shortly **before** its `put` returns, for example while that call goes on to flush.
5. A write that failed is never visible on that handle. If it failed after reaching the WAL, it may appear after reopening (see [recovery.md](recovery.md)), and the handle accepts no further writes. (`FlushFailed` and `CompactionFailed` are different: they report a **committed**, visible write whose follow-up work failed.)
6. Flush and compaction never change what a read returns.

There are **no multi-key snapshots or transactions**: two `get` calls may observe different points in history.

## Failures

| Failure | Effect |
|---|---|
| WAL append or sync | handle poisoned; reads continue |
| Manifest publication (rotation, flush or compaction) | handle poisoned. Writes already running against the active segment are safe: every manifest version in question lists it |
| Table write during flush | data stays in the MemTable and WAL; retried at the next request |
| Background failure | no write fails because of it, until the flush queue is full; see `background_error()` |
| Corrupt compaction input | automatic compaction suspended until reopen; the error stays reported |
| A thread panics holding a lock | operations needing that lock return `LockPoisoned` |

A failed background flush is not retried on a timer. The next rotation, `flush()` call or stalled writer retries it.

## Shutdown

`close` and dropping the handle both require exclusive ownership, so no call can still be running. They set `shutting_down`, wake the workers and join them. A flush in progress completes. A compaction in progress is abandoned at the next entry and its output removed. Queued work is not started: the data is in the WAL and is replayed at the next open. `close` then syncs the WAL; dropping does not.

With `Arc<StrataKV>`, whichever thread drops the last reference performs the shutdown, and may block for it.

## Fairness and limits

- The standard library's locks promise no fairness. A thread can in principle be starved.
- Compaction has no backpressure: with background work, writers can create tables faster than they are merged.
- Writers share one lock. Write throughput does not scale: it fell from 523k to 202k puts/s going from 1 to 4 threads, with p99 rising from 7.6 to 315 µs (no syncs; see [benchmarks.md](benchmarks.md)). Reads scaled 2.7× on 4 logical CPUs.
- Rotation performs several fsyncs while holding the writer lock.
- On non-Unix platforms, reads of the same table are serialized.
- Read counters are shared atomics, so heavily concurrent reads contend on them.

## How this is tested

| Concern | Tests |
|---|---|
| Visibility rules 1–3 | `concurrency`: `reads_are_never_stale_or_early_while_writes_flush_and_compact`, `visibility_holds_with_competing_flush_and_compaction_calls` |
| Unique, gapless, ordered sequences | `concurrency`: `concurrent_writers_get_unique_gapless_sequences_and_keep_their_own_order` |
| Mixed operations | `concurrency`: `random_operations_from_many_threads_match_their_models`, `many_readers_see_stable_data_in_every_layer` |
| Which locks an operation needs | `db`: `reads_need_neither_the_writer_nor_the_disk_side_locks`, `writes_continue_while_a_flush_is_in_progress`, `writes_and_flushes_continue_while_a_compaction_is_in_progress`, `a_compaction_needs_neither_the_writer_nor_the_flush_lock`, `a_full_flush_queue_makes_the_writer_wait` |
| Files in use during compaction | `db`: `a_compacted_table_lives_until_its_last_reader_lets_go` |
| Shutdown | `concurrency`: `closing_with_background_work_outstanding_loses_nothing`, `the_last_owner_may_drop_the_database_from_any_thread`, `only_one_of_many_concurrent_opens_succeeds` |
| Failures | `concurrency`: `failing_background_flushes_are_reported_bounded_and_recoverable`, `a_corrupt_table_found_in_the_background_is_reported_and_stays_reported`, `readers_are_not_disturbed_by_writes_to_a_poisoned_database` |
| Crashes with background threads | `recovery_tests`: `background_*`, `power_loss_with_several_segments_waiting_to_be_flushed`; `process_crash`: `killing_the_process_during_background_work_loses_nothing_acknowledged` |

Every `concurrency` test runs under a watchdog that aborts if it stops finishing. `STRATA_STRESS=N` multiplies most of the work.

```bash
cargo test --test concurrency
STRATA_STRESS=10 cargo test --release --test concurrency
# ThreadSanitizer (nightly with rust-src; Linux). Instrumented tests are many
# times slower, so raise the watchdog limit.
STRATA_WATCHDOG_SECONDS=1500 RUSTFLAGS="-Zsanitizer=thread" \
    cargo +nightly test -Zbuild-std \
    --target x86_64-unknown-linux-gnu --lib --tests
```

Testing finds races and deadlocks in the interleavings that happen to occur. It does not prove their absence. There is no exhaustive model checking of interleavings.
