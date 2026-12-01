# Recovery and storage correctness

This document states what StrataKV guarantees after a failure, which tests check each guarantee, what is assumed about the filesystem, and what the tests do **not** prove.

## Durability contract

| Situation | `SyncPolicy::Always` (default) | `SyncPolicy::Never` |
|---|---|---|
| Write returned `Ok` or `FlushFailed`, then **process crash** | recovered | recovered |
| Write returned `Ok`, then **power loss** | recovered | may be lost; what survives is a prefix of the history, no older than the last successful `flush()`/`close()`/automatic flush |
| Write returned another error | may or may not be recovered; the handle refuses further writes | same |

A process crash and a power loss are different failures. After a process crash the operating system still holds everything written; after a power loss only what was explicitly fsynced is guaranteed. They are tested separately.

## Update protocols

**Write.** Append to the active WAL segment; `fdatasync` (under `Always`); apply to the MemTable; return.

**Flush.** Rotation, under the writer lock: sync the segment being closed (under `Never`), create segment `M` (fsync, directory fsync), publish a manifest listing it, freeze the MemTable. Then, without that lock: (1) build `N.sst.tmp`, fsync, rename, directory fsync; (2) publish a manifest listing table `N` and no longer the covered segments (temporary file, fsync, rename, directory fsync): **commit point**; (3) switch readers to the table; (4) delete the covered segments. Several segments can be live at once; recovery replays them in order. See [concurrency.md](concurrency.md).

**Recovery.** Stage 1 reads and validates everything and changes nothing: manifest, every listed table, every listed WAL segment, sequence continuity. Stage 2: delete the engine's own temporary files (`MANIFEST.tmp`, `NNNNNN.sst.tmp`, `NNNNNN.wal.tmp`; never other files); rewrite each live segment's valid prefix into a fresh file; republish the manifest; only then delete unlisted tables and obsolete segments.

Why stage 2 rewrites the log: after a failed fsync, Linux may discard the dirty pages while reads still return them. A later fsync of the same file then succeeds without persisting them, and writes acknowledged afterwards would sit behind a hole in the log. Writing the bytes into a new file and fsyncing that removes the doubt.

(The one thing stage 1 may create is the database directory itself and the empty `LOCK` file.)

## Invariants and their tests

Test files: `recovery_tests` = `src/recovery_tests.rs` (fault injection), `recovery` = `tests/recovery.rs`, `properties` = `tests/properties.rs`.

| # | Invariant | Tests |
|---|---|---|
| I1 | No acknowledged write disappears after power loss (`Always`) | `recovery_tests`: `power_loss_at_every_operation_sync_always`, `power_loss_keeping_part_of_unsynced_data_sync_always`, `manifest_rename_persisted_before_other_directory_changes`, `torn_writes_followed_by_power_loss`, `one_failed_operation_then_power_loss`, `power_loss_during_recovery_*` |
| I2 | No acknowledged write disappears after a process crash (both policies) | `process_crash_at_every_operation_sync_always`/`never`, `torn_writes_followed_by_process_restart`, `one_failed_operation_then_process_restart`, `process_crash_during_recovery` |
| I3 | Under `Never`, power loss leaves a prefix no older than the last sync point | `power_loss_at_every_operation_sync_never_keeps_a_prefix` |
| I4 | Sequence numbers are unique; the log is gapless; recovery restores the next number; numbers never wrap. (Compaction leaves gaps in tables, where superseded versions were.) | `recovery`: `every_write_keeps_a_unique_gapless_sequence_across_flushes_and_restarts`, `a_gap_between_wal_segments_is_corruption`, `a_non_final_segment_cut_at_a_record_boundary_is_detected`, `history_that_does_not_start_where_the_tables_end_is_corruption`, `sequence_numbers_stop_before_wrapping_around`; `compaction`: `compacting_away_everything_leaves_a_working_database`; every injection run checks the recovered sequence matches the recovered contents |
| I5 | An older version never overrides a newer one | `tables`: `reads_return_the_newest_version_across_tables_and_tombstones_shadow_older_data`; `manifest`: `inconsistent_contents_are_rejected_even_with_a_valid_checksum` (overlap); `properties`: `engine_matches_the_model_after_every_operation` |
| I6 | A deleted key never reappears; a tombstone is removed only when no older version can exist | `recovery`: `deleted_keys_stay_deleted_through_every_flush_and_restart_boundary` (16 orderings), `tombstones_are_persisted_and_never_discarded` (without compaction); `compaction`: `a_run_without_the_oldest_table_keeps_tombstones`, `inputs_left_behind_after_publication_cannot_resurrect_deleted_keys`, `compaction_never_changes_what_is_read` |
| I7 | Invalid or damaged data is reported, not returned (see limits L2, L3) | `record`: `every_byte_flip_is_detected`; `sstable`: `flipping_any_single_byte_is_detected`, `every_truncation_is_rejected`; `manifest`: `any_flipped_byte_or_truncation_is_rejected`; `db`: `corruption_in_the_middle_of_the_wal_fails_open_and_leaves_file_untouched`; `recovery`: `missing_active_wal_segment_*`, `unlisted_wal_holding_data_*`; `properties`: `a_damaged_byte_never_produces_wrong_data` |
| I8 | A partially published table is never treated as valid | `recovery`: `a_partially_published_table_is_never_read`; `sstable`: `table_is_only_visible_after_finish_and_unfinished_builds_vanish`; `tables`: `files_from_an_interrupted_flush_are_cleaned_up_on_open` |
| I9 | Recovery is repeatable, survives being interrupted, and a failed validation changes no data file | `recovery`: `repeated_recovery_changes_neither_contents_nor_bytes`, `a_failed_open_changes_nothing_on_disk`; every injection run recovers twice; `*_during_recovery*` |
| I13 | Absurd file numbers (crafted or foreign files) are corruption, not overflow | `stress`: `absurd_file_numbers_are_corruption_not_a_crash` |
| I14 | Any single damaged byte or truncation of any file is refused or read correctly | `stress`: `every_single_byte_of_every_file_can_be_damaged_safely`, `every_truncation_of_every_file_is_safe` |
| I12 | Opening never deletes a file the engine did not create | `foreign_files`: `unrelated_files_survive_opening_and_reopening`, `the_engines_own_leftover_temporary_files_are_still_removed` |
| I10 | After an ambiguous failure no further write succeeds on that handle | `wal`: `failed_sync_poisons_the_writer`; the `one_failed_operation_*` runs assert it at every operation |
| I11 | Recovered state is durable before new writes are acknowledged on top of it | `data_whose_fsync_failed_is_made_durable_before_new_writes_build_on_it`, `every_newly_created_directory_level_is_made_durable`; every injection run writes after recovery and then cuts power |

## How fault injection works

Every disk mutation goes through `src/fsutil.rs`, which calls hooks in `src/fault.rs`. In normal builds the hooks are empty. In unit tests on Unix a thread-local simulator can, at the *n*-th operation: crash, tear a write (keep 0, 1/4, 1/2 or 3/4 of it), or fail that one operation. A 17-step workload with automatic and explicit flushes and two reopens is run once per operation index, and the result is compared with a `BTreeMap` reference model. Named crash points cover the gaps between disk operations: `wal:appended`, `sst:finalized`, `manifest:published`, `wal:before-retire`, and for compaction `compaction:output-finalized`, `compaction:published`, `compaction:before-retire`. A second, 28-step workload exercises compaction the same way, and is also run with background threads that share the simulator: those runs interleave differently each time, so they check the contract over many interleavings but are not reproducible operation for operation.

Power loss is modelled by rewinding the directory to its durable state: file contents up to the last successful fsync, directory entries as of the last directory fsync.

## Running out of space

A full disk fails the write, flush or compaction in progress; nothing acknowledged is lost, a failed log write poisons the handle, and reopening after space is freed recovers. Tested two ways: a simulation that starts failing at every disk operation in turn (`recovery_tests`: `disk_full_*`), and a real test on 2, 3 and 8 MiB filesystems (`scripts/disk-full.sh`, Linux with unprivileged user namespaces).

Opening needs free space, because it rewrites the live log: a database on a completely full disk cannot be opened until space is freed.

## Filesystem assumptions

- `rename` within a directory atomically replaces the destination.
- `fsync`/`fdatasync` on a file persists its data and length; `fsync` on a directory persists creations, renames and removals in it.
- Storage hardware and any virtualization layer honor flushes.

These are the usual expectations of local Linux filesystems (ext4, XFS). They are not verified for network filesystems or 9p (`/mnt/*` in WSL). Non-Unix platforms get no directory fsync, so power-loss guarantees for file creation and renaming do **not** hold there.

## What is not proven (limits)

- **L1. The power-loss model is a simulation.** No real power was cut. It keeps none or half of unsynced appended data, and for directory changes models "all unsynced lost" plus one reordering (the manifest rename persisting first). It does not model arbitrary reordering, sector-level garbage, or hardware that ignores flushes.
- **L2. Damage at the end of the last WAL segment can look like a torn write.** Truncating it at a record boundary, or zeroing its tail, silently drops the affected records, acknowledged or not. Nothing outside the segment records how long it should be.
- **L3. A torn final record that keeps its full length but has garbled content fails the open** with `Corruption`, although only an unacknowledged write is affected. This is the deliberate fail-closed choice: it cannot be told apart from damage to an acknowledged record. No repair tool exists.
- **L4. Table data blocks are verified when read, not at open.** A damaged block is reported by `get` as an error; it is not found earlier. After a flush the old WAL is deleted on the strength of a successful write and fsync, not a full read-back.
- **L5. Total loss of metadata is undetectable.** If the manifest, all tables and all WAL segments are gone, the directory looks new. A missing manifest is detected only when tables exist or the remaining log does not start at sequence 1.
- **L6.** A failed directory fsync of an SSTable rename is covered by the later directory fsync before publication; the tests cannot show that the earlier one is needed (it is kept as defence in depth).
- **L7.** Opening a database needs free disk space for a copy of the live WAL, and read permission on the parent directory.
- **L8.** A Bloom filter is trusted once its checksum and parameters verify. A filter wrongly built (a software defect, not disk damage) would hide keys; this is guarded by tests, not by a check at run time.

## Compaction invariants

The protocol is described in [compaction.md](compaction.md). Test files: `compaction` = `tests/compaction.rs`.

| # | Invariant | Tests |
|---|---|---|
| C1 | Compaction never changes what is read | `compaction`: `compaction_never_changes_what_is_read`, `full_compaction_keeps_exactly_the_live_data`, `readers_are_correct_while_tables_are_compacted_underneath_them`; `recovery_tests`: every compaction step checks the live contents |
| C2 | No data is lost when compaction is interrupted | `recovery_tests`: `compaction_process_crash_*`, `compaction_power_loss_*`, `compaction_manifest_rename_persisted_first`, `compaction_torn_writes`, `compaction_one_failed_operation_*`, `compaction_interrupted_then_recovery_interrupted`; `process_crash`: real `SIGKILL` |
| C3 | Inputs are retired only after the replacement is durable and no reader holds them | `recovery_tests` as above; `db`: `a_compacted_table_lives_until_its_last_reader_lets_go` |
| C4 | A corrupt input aborts the merge and nothing is deleted | `compaction`: `a_corrupt_input_aborts_compaction_and_nothing_is_deleted`, `automatic_compaction_reports_corruption_once_then_stays_off` |
| C5 | A failed compaction leaves no output behind and, if publication failed, accepts no more writes | `recovery_tests`: `a_failure_after_the_output_is_finished_removes_it_at_once`; `compaction`: `failure_to_create_the_output_changes_nothing`, `failed_manifest_publication_poisons_the_handle_and_loses_nothing` |
| C6 | Table sequence ranges stay disjoint and ordered by age | `compaction`: `a_new_file_number_takes_the_old_tables_place`; `manifest` validation on every open |

The process-kill test covers a process crash only. Power loss remains simulated (limit L1).
