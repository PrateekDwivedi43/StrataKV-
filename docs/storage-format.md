# Storage format

Database format version **2**. All integers are little-endian and written field by field; no in-memory layout is persisted. Every structure is covered by CRC32C. Unknown versions and inconsistent lengths are rejected.

## Directory

| File | Contents | Created by | Removed when |
|---|---|---|---|
| `LOCK` | nothing; holds the advisory lock | first open | never |
| `MANIFEST` | the live view | atomic replacement | never |
| `NNNNNN.wal` | log segment | rotation, first open | its writes are in a listed table |
| `NNNNNN.sst` | table | flush, compaction | no longer listed and unread |
| `MANIFEST.tmp`, `NNNNNN.sst.tmp`, `NNNNNN.wal.tmp` | files being built | | at the next open |

Table and log numbers come from one counter, are never reused, and must be below 2⁶³. A file is part of the database only if the manifest names it.

## Log record (version 2)

| Field | Bytes | Meaning |
|---|---:|---|
| magic | 4 | `STKV` |
| version | 1 | `2` |
| kind | 1 | `1` put, `2` delete |
| sequence | 8 | strictly increasing, gapless across segments |
| key_len | 4 | at most 1 MiB |
| value_len | 4 | at most 64 MiB; `0` for delete |
| header_crc | 4 | of the 22 bytes above |
| key, value | variable | |
| crc | 4 | of every preceding byte of the record |

A segment is a sequence of records. The header checksum lets a reader trust the lengths before concluding that a record is merely incomplete.

## Table (SSTable version 2)

```text
header(12) | data block ... | filter block (optional) | meta block | index block | footer(48)
```

| Structure | Fields |
|---|---|
| header | `STKT`, version u16, reserved u16, crc of those 8 bytes |
| data block | entry_count u32, entries, crc |
| entry | key_len u32, sequence u64, kind u8, value_len u32, key, value |
| meta block | entry_count u64, min_sequence u64, max_sequence u64, min_key (u32 + bytes), max_key (u32 + bytes), crc |
| index block | block_count u32, then per block first_key (u32 + bytes), offset u64, length u32; crc |
| footer | filter_offset u64, filter_len u32, meta_offset u64, meta_len u32, index_offset u64, index_len u32, version u16, reserved u16, `STKF`, crc of the 44 bytes above |

Entries are ordered by key ascending, then sequence descending; all versions of a key share one block; blocks close at the first key boundary past the target size (default 4 KiB). Regions are contiguous and must account for every byte. Version 1 has no filter fields (36-byte footer) and remains readable. Full description: `src/sstable/mod.rs`.

## Bloom filter block

| Field | Bytes |
|---|---:|
| `STKB` | 4 |
| version `1`, hash scheme `1`, hash count (1–30), reserved `0` | 4 |
| bit count (multiple of 8, 64 to 2³²) | 8 |
| keys inserted | 8 |
| bit array | bits / 8 |
| crc | 4 |

Hash: FNV-1a 64 then the SplitMix64 finalizer, `h1`; `h2 = finalize(h1 xor 0x9E3779B97F4A7C15) | 1`; probe `i` sets bit `(h1 + i·h2) mod bits`, bit `b` being bit `b mod 8` of byte `b div 8`. Every distinct key is inserted, including deleted ones. Details: `src/sstable/bloom.rs`.

## Manifest

| Field | Bytes |
|---|---:|
| `STKM` | 4 |
| database format version `2` | 4 |
| next_file_number | 8 |
| last_sequence (highest in the listed tables) | 8 |
| log segment count, then each number (ascending) | 4 + 8·n |
| table count | 4 |
| per table: number u64, level u32 (`0`), name (u16 + bytes), file_size, entry_count, min_sequence, max_sequence (u64 each), min_key, max_key (u32 + bytes) | |
| crc | 4 |

Tables are listed oldest data first; sequence ranges must be disjoint and increasing (file numbers need not be). Details: `src/manifest.rs`.

## Compatibility

| Written by | Read by this build |
|---|---|
| table version 1 or 2 | yes |
| log record version 2 | yes |
| manifest version 2 | yes |
| record version 1, manifest version 1 (unreleased development formats) | no |

There is no migration tool, and no compatibility promise before a 1.0 release.
