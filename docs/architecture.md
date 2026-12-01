# Architecture

StrataKV as built. The original Phase 0 proposal differed in places (leveled compaction, in-place log truncation); the reasons are in [technical-decisions.md](technical-decisions.md).

Related: [storage format](storage-format.md), [recovery](recovery.md), [concurrency](concurrency.md), [compaction](compaction.md), [benchmarks](benchmarks.md), [limitations](limitations.md).

## Scope

An embedded, single-process, byte-keyed log-structured merge-tree store, written for learning database internals. No replication, transactions, query language or network protocol.

## Overview

```text
                 stratakv (CLI)            your program
                        \                    /
                         StrataKV public API  (put / get / delete / flush / compact / close)
                                      |
        write                         |                          read
          v                           |                            v
  writer lock: sequence number        |          active MemTable          (state read lock)
          |                           |                 |
  WAL append (+ fdatasync)            |          immutable MemTables  \
          |                           |                 |            }  one immutable Version
  active MemTable  ----- full ----->  immutable    SSTables, newest  /
          |               rotate:     MemTable     first: key range -> Bloom filter
          |               new WAL         |        -> sparse index -> one block
          |                               | flush (caller or background thread)
          |                               v
          |                    NNNNNN.sst  (tmp, fsync, rename, fsync dir)
          |                               |
          +--------------------> MANIFEST (atomic replacement = commit point)
                                          |
                        compaction: merge neighbouring tables -> new table
                        -> MANIFEST -> delete inputs when the last reader lets go
```

## Components

| Module | Responsibility |
|---|---|
| `record` | WAL record encoding with two checksums |
| `wal` | log files: append with a sync policy, replay, torn-tail detection, poisoning |
| `memtable` | `MemTable` trait and the `BTreeMap` implementation keeping every version |
| `sstable` | table builder and reader, sparse block index, Bloom filter |
| `manifest` | the atomically replaced list of live tables and log segments |
| `compaction` | choosing tables and merging them |
| `db` | `StrataKV`: write, read, rotation, flush, compaction, recovery, background threads |
| `metrics`, `options`, `error` | counters, configuration, errors |
| `fsutil` (internal) | every disk mutation, so that faults can be injected |
| `fault` (internal, tests) | deterministic fault injection and a power-loss model |
| `src/bin/stratakv` | the command-line program; uses only the public API |

## Invariants

1. A write is acknowledged only after its record is in the log (and synced, by default).
2. Sequence numbers are assigned under the writer lock. The log is gapless, and log order, sequence order and visibility order are the same.
3. Files are made durable **before** a manifest names them and deleted only **after** a durable manifest no longer does.
4. Live tables are ordered by age with disjoint, increasing sequence ranges, so the first table that knows a key has its newest version. Flush appends the newest range; compaction replaces a contiguous run with one table.
5. A tombstone is discarded only by a merge that includes the oldest table.
6. Published tables, immutable MemTables and `Version`s are never modified.
7. Damaged data is reported as an error, never returned or skipped. The one exception is the end of the last log segment, where damage cannot be told from an interrupted write.
8. After any failure that leaves disk state uncertain, the handle refuses writes until reopened.

## Life of a write

Writer lock → next sequence number → append record → sync → insert into the active MemTable → unlock. If the MemTable reached its threshold, the writer first *rotates* (new log segment listed in the manifest, MemTable frozen), then either flushes it itself or wakes the flush thread.

## Life of a read

Look in the active MemTable under the state read lock and clone the current `Version`; unlock. Search immutable MemTables, then tables newest first. A table is skipped by key range, then by Bloom filter; otherwise binary search of the in-memory index picks one block, which is read, checksum-verified and scanned in place.

## Recovery

Inspect everything without changing it (manifest, every table, every listed log segment, sequence continuity); only then rewrite the live log, republish the manifest and remove unreferenced files. Details and the failure model: [recovery.md](recovery.md).

## Deliberately absent

Block cache, snapshots, iterators and range scans, multi-key atomic writes, group commit, leveled compaction, compression, repair tools. See [limitations.md](limitations.md) and the [roadmap](implementation-roadmap.md).
