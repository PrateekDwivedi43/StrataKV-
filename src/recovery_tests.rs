//! Exhaustive fault injection against a reference model.
//!
//! A fixed workload is run once to count its disk operations, then once per
//! operation with a fault injected exactly there. After every run the database is
//! reopened and compared with what the durability contract allows.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::fault::{self, Fault, Op, Unsynced};
use crate::manifest::Manifest;
use crate::{CompactionOptions, Error, Options, StrataKV, SyncPolicy};

/// The reference model.
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

const KEYS: u8 = 5;
/// Small enough that the workload flushes automatically several times.
const FLUSH_BYTES: usize = 260;

#[derive(Debug, Clone, Copy)]
enum Step {
    Put(u8),
    Delete(u8),
    Flush,
    Reopen,
    Compact,
    CompactAll,
}

/// Which workload to run, and with which engine configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    /// Writes, flushes and reopens; no compaction.
    Basic,
    /// Adds automatic and explicit compaction.
    Compaction,
    /// The compaction workload with background threads racing the writer.
    Background,
    /// The same, waiting for the background threads after every step.
    BackgroundSettled,
}

fn compaction_workload() -> Vec<Step> {
    use Step::{Compact, CompactAll, Delete, Flush, Put, Reopen};
    vec![
        Put(0),
        Put(1),
        Flush,
        Put(0),
        Delete(1),
        Flush,
        Put(2),
        Put(3),
        Flush, // third table: automatic compaction includes the oldest
        Delete(0),
        Put(4),
        Flush,
        Delete(2),
        Flush,
        Compact,
        Reopen,
        Delete(3),
        Put(1),
        Flush,
        CompactAll,
        Reopen,
        Delete(4),
        Put(2),
        Flush,
        Delete(1),
        Flush,
        CompactAll,
        Put(0),
    ]
}

impl Scenario {
    fn steps(self) -> Vec<Step> {
        match self {
            Self::Basic => workload(),
            Self::Compaction | Self::Background | Self::BackgroundSettled => compaction_workload(),
        }
    }

    fn options(self, policy: SyncPolicy) -> Options {
        Options {
            auto_compaction: self != Self::Basic,
            background_work: matches!(self, Self::Background | Self::BackgroundSettled),
            // The smallest queue, so that backpressure is exercised too.
            max_immutable_memtables: 1,
            compaction: CompactionOptions {
                min_tables: 3,
                max_tables_per_compaction: 4,
                size_ratio: 4.0,
                small_table_bytes: 1024 * 1024,
                max_tables: 4,
            },
            ..options(policy)
        }
    }
}

fn workload() -> Vec<Step> {
    use Step::{Delete, Flush, Put, Reopen};
    vec![
        Put(0),
        Put(1),
        Put(2),
        Put(0),
        Delete(1), // deletes a key that is by now in a table
        Put(3),
        Flush,
        Delete(0),
        Reopen,
        Put(4),
        Put(1),
        Flush,
        Delete(2),
        Delete(4),
        Reopen,
        Put(2),
        Delete(3),
    ]
}

fn key(k: u8) -> Vec<u8> {
    vec![b'k', b'0' + k]
}

fn options(policy: SyncPolicy) -> Options {
    Options {
        sync_policy: policy,
        memtable_flush_bytes: FLUSH_BYTES,
        ..Options::default()
    }
}

/// What a run was told by the engine.
struct Run {
    /// `states[n]` is the model after the write with sequence `n`.
    states: Vec<Model>,
    /// A write that returned an error: it may or may not have happened.
    in_flight: Option<Model>,
    /// Writes up to this index are known to be synced even under `Never`.
    synced_floor: usize,
}

impl Run {
    /// The `(sequence, contents)` pairs recovery may legitimately produce.
    fn allowed(&self, lost_unsynced_writes_allowed: bool) -> Vec<(u64, Model)> {
        let acknowledged = self.states.len() - 1;
        let oldest = if lost_unsynced_writes_allowed {
            self.synced_floor
        } else {
            acknowledged
        };
        let mut allowed: Vec<(u64, Model)> = (oldest..=acknowledged)
            .map(|n| (n as u64, self.states[n].clone()))
            .collect();
        if let Some(model) = &self.in_flight {
            allowed.push((acknowledged as u64 + 1, model.clone()));
        }
        allowed
    }
}

/// Run the workload until the first failure, or, with `keep_going`, through
/// failures as an application that retries would.
fn run(dir: &Path, scenario: Scenario, policy: SyncPolicy, keep_going: bool) -> Run {
    let mut run = Run {
        states: vec![Model::new()],
        in_flight: None,
        synced_floor: 0,
    };
    let open = || {
        StrataKV::open(dir, scenario.options(policy)).or_else(|err| {
            if keep_going {
                StrataKV::open(dir, scenario.options(policy))
            } else {
                Err(err)
            }
        })
    };
    let Ok(mut db) = open() else { return run };

    for (index, step) in scenario.steps().into_iter().enumerate() {
        if scenario == Scenario::BackgroundSettled {
            db.wait_for_background().unwrap();
        }
        match step {
            Step::Put(k) | Step::Delete(k) => {
                let mut next = run.states[run.states.len() - 1].clone();
                let flushes_before = db.storage_metrics().unwrap().flushes;
                let result = if matches!(step, Step::Put(_)) {
                    let value = format!("v{index:02}").into_bytes();
                    next.insert(key(k), value.clone());
                    db.put(&key(k), &value)
                } else {
                    next.remove(&key(k));
                    db.delete(&key(k))
                };
                match result {
                    Ok(()) => {
                        assert!(
                            run.in_flight.is_none(),
                            "a write succeeded after an ambiguous failure"
                        );
                        run.states.push(next);
                        if db.storage_metrics().unwrap().flushes > flushes_before {
                            run.synced_floor = run.states.len() - 1;
                        }
                    }
                    Err(Error::FlushFailed(_)) => {
                        // Contract: the write itself is committed.
                        run.states.push(next);
                        if !keep_going {
                            return run;
                        }
                    }
                    Err(Error::CompactionFailed(_)) => {
                        // Committed, and the flush before the compaction synced it.
                        run.states.push(next);
                        run.synced_floor = run.states.len() - 1;
                        if !keep_going {
                            return run;
                        }
                    }
                    Err(Error::WalPoisoned) => {
                        // Rejected outright: nothing was written.
                        if !keep_going {
                            return run;
                        }
                    }
                    Err(_) => {
                        assert!(run.in_flight.is_none(), "two ambiguous writes");
                        run.in_flight = Some(next);
                        if !keep_going {
                            return run;
                        }
                    }
                }
                // The live handle serves acknowledged writes only: a write that
                // failed must not be visible, even if it reached the log.
                let live = db.get(&key(k)).unwrap();
                let acknowledged = run.states[run.states.len() - 1].get(&key(k));
                assert_eq!(live.as_ref(), acknowledged, "a failed write became visible");
            }
            Step::Flush => match db.flush() {
                Ok(()) => run.synced_floor = run.states.len() - 1,
                // The flush itself succeeded.
                Err(Error::CompactionFailed(_)) if keep_going => {
                    run.synced_floor = run.states.len() - 1;
                }
                Err(_) if keep_going => {}
                Err(_) => return run,
            },
            Step::Compact | Step::CompactAll => {
                let result = if matches!(step, Step::Compact) {
                    db.compact()
                } else {
                    db.compact_all()
                };
                if result.is_err() && !keep_going {
                    return run;
                }
                // Compaction, successful or not, never changes what is read.
                let live = read_all(&db);
                assert_eq!(
                    live,
                    run.states[run.states.len() - 1],
                    "compaction changed the visible data"
                );
            }
            Step::Reopen => {
                drop(db);
                // After an ambiguous write the application cannot know the state
                // without reading it back, so the run ends here.
                if run.in_flight.is_some() {
                    return run;
                }
                db = match open() {
                    Ok(db) => db,
                    Err(_) => return run,
                };
            }
        }
    }
    run
}

fn read_all(db: &StrataKV) -> Model {
    (0..KEYS)
        .filter_map(|k| db.get(&key(k)).unwrap().map(|v| (key(k), v)))
        .collect()
}

fn files_with_extension(dir: &Path, extension: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(extension))
        .collect();
    names.sort();
    names
}

/// No unpublished or retired file is left after a successful open.
fn assert_directory_matches_manifest(dir: &Path) {
    let manifest = Manifest::load(dir).unwrap().expect("manifest exists");
    let mut tables: Vec<String> = manifest.tables.iter().map(|t| t.file_name()).collect();
    tables.sort();
    let wals: Vec<String> = manifest
        .wal_segments
        .iter()
        .map(|n| format!("{n:06}.wal"))
        .collect();
    assert_eq!(files_with_extension(dir, ".sst"), tables);
    assert_eq!(files_with_extension(dir, ".wal"), wals);
    assert!(files_with_extension(dir, ".tmp").is_empty());
}

/// Recover and check every post-recovery invariant.
fn verify(dir: &Path, policy: SyncPolicy, allowed: &[(u64, Model)], context: &str) {
    let recover = || {
        StrataKV::open(dir, options(policy))
            .unwrap_or_else(|e| panic!("{context}: recovery failed: {e}"))
    };

    let db = recover();
    let sequence = db.last_sequence().unwrap().unwrap_or(0);
    let observed = read_all(&db);
    assert!(
        allowed.contains(&(sequence, observed.clone())),
        "{context}: recovered sequence {sequence} with {observed:?}\nallowed: {allowed:?}"
    );
    assert_directory_matches_manifest(dir);
    drop(db);

    // Recovery is repeatable.
    let db = recover();
    assert_eq!(
        db.last_sequence().unwrap().unwrap_or(0),
        sequence,
        "{context}"
    );
    assert_eq!(
        read_all(&db),
        observed,
        "{context}: second recovery differs"
    );

    // The recovered database takes new writes, numbered after everything
    // recovered, and they survive a power failure along with the recovered data.
    db.put(&key(0), b"probe").unwrap();
    assert_eq!(db.last_sequence().unwrap(), Some(sequence + 1), "{context}");
    db.flush()
        .unwrap_or_else(|e| panic!("{context}: flush: {e}"));
    db.put(&key(1), b"probe2").unwrap();
    db.close().unwrap();
    fault::power_loss(Unsynced::Lost);

    let mut expected = observed;
    expected.insert(key(0), b"probe".to_vec());
    expected.insert(key(1), b"probe2".to_vec());
    let db = recover();
    assert_eq!(read_all(&db), expected, "{context}: after later power loss");
    assert_eq!(db.last_sequence().unwrap(), Some(sequence + 2), "{context}");
}

fn database_dir() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("db");
    (tmp, dir)
}

/// Disk operations performed by an undisturbed run.
fn operations(scenario: Scenario, policy: SyncPolicy) -> Vec<(Op, String)> {
    let (_tmp, dir) = database_dir();
    let _sim = fault::install(&dir);
    let result = run(&dir, scenario, policy, false);
    assert!(result.in_flight.is_none());
    let writes = scenario
        .steps()
        .iter()
        .filter(|s| matches!(s, Step::Put(_) | Step::Delete(_)))
        .count();
    assert_eq!(result.states.len() - 1, writes, "baseline must complete");
    fault::events()
}

#[derive(Debug, Clone, Copy)]
enum After {
    ProcessRestart,
    PowerLoss(Unsynced),
}

fn restart(after: After) {
    match after {
        After::ProcessRestart => fault::revive(),
        After::PowerLoss(unsynced) => fault::power_loss(unsynced),
    }
}

/// Inject `fault` at every operation of the workload, one run per operation.
fn exhaust(policy: SyncPolicy, fault: Fault, after: After) {
    exhaust_scenario(Scenario::Basic, policy, fault, after);
}

fn exhaust_scenario(scenario: Scenario, policy: SyncPolicy, fault: Fault, after: After) {
    let total = operations(scenario, policy).len();
    let lossy = policy == SyncPolicy::Never && matches!(after, After::PowerLoss(_));
    for index in 0..total {
        let (_tmp, dir) = database_dir();
        let _sim = fault::install(&dir);
        fault::arm(index, fault);
        let keep_going = matches!(fault, Fault::Error | Fault::DiskFull);
        let result = run(&dir, scenario, policy, keep_going);
        let tripped = fault::events().get(index).cloned();
        restart(after);
        let context =
            format!("{scenario:?} {policy:?} {fault:?} {after:?} at op {index} {tripped:?}");
        verify(&dir, policy, &result.allowed(lossy), &context);
    }
}

#[test]
fn workload_reaches_every_required_fault_point() {
    let events = operations(Scenario::Basic, SyncPolicy::Always);
    let has =
        |op: Op, matches: &dyn Fn(&str) -> bool| events.iter().any(|(o, t)| *o == op && matches(t));
    let is = |name: &'static str| move |t: &str| t == name;
    let ends = |suffix: &'static str| move |t: &str| t.ends_with(suffix);

    // During and after WAL append.
    assert!(has(Op::Write, &is("wal")));
    assert!(has(Op::Sync, &is("wal")));
    assert!(has(Op::Point, &is("wal:appended")));
    // During SSTable writing and after finalization.
    assert!(has(Op::Create, &ends(".sst.tmp")));
    assert!(has(Op::Write, &is("sst")));
    assert!(has(Op::Sync, &is("sst")));
    assert!(has(Op::Rename, &ends(".sst")));
    assert!(has(Op::Point, &is("sst:finalized")));
    // During metadata publication.
    assert!(has(Op::Create, &is("MANIFEST.tmp")));
    assert!(has(Op::Write, &is("MANIFEST")));
    assert!(has(Op::Sync, &is("MANIFEST")));
    assert!(has(Op::Rename, &is("MANIFEST")));
    assert!(has(Op::SyncDir, &is("db")));
    assert!(has(Op::Point, &is("manifest:published")));
    // During WAL retirement.
    assert!(has(Op::Point, &is("wal:before-retire")));
    assert!(has(Op::Remove, &ends(".wal")));
    // Recovery's own rewrite of the live segment.
    assert!(has(Op::Rename, &ends(".wal")));
}

#[test]
fn process_crash_at_every_operation_sync_always() {
    exhaust(SyncPolicy::Always, Fault::Crash, After::ProcessRestart);
}

#[test]
fn process_crash_at_every_operation_sync_never() {
    exhaust(SyncPolicy::Never, Fault::Crash, After::ProcessRestart);
}

#[test]
fn power_loss_at_every_operation_sync_always() {
    exhaust(
        SyncPolicy::Always,
        Fault::Crash,
        After::PowerLoss(Unsynced::Lost),
    );
}

#[test]
fn power_loss_keeping_part_of_unsynced_data_sync_always() {
    exhaust(
        SyncPolicy::Always,
        Fault::Crash,
        After::PowerLoss(Unsynced::HalfKept),
    );
}

#[test]
fn manifest_rename_persisted_before_other_directory_changes() {
    exhaust(
        SyncPolicy::Always,
        Fault::Crash,
        After::PowerLoss(Unsynced::ManifestRenameKept),
    );
}

#[test]
fn power_loss_at_every_operation_sync_never_keeps_a_prefix() {
    exhaust(
        SyncPolicy::Never,
        Fault::Crash,
        After::PowerLoss(Unsynced::Lost),
    );
    exhaust(
        SyncPolicy::Never,
        Fault::Crash,
        After::PowerLoss(Unsynced::HalfKept),
    );
}

#[test]
fn torn_writes_followed_by_process_restart() {
    for quarters in 0..4 {
        exhaust(
            SyncPolicy::Always,
            Fault::TornWrite(quarters),
            After::ProcessRestart,
        );
    }
}

#[test]
fn torn_writes_followed_by_power_loss() {
    for quarters in 1..4 {
        exhaust(
            SyncPolicy::Always,
            Fault::TornWrite(quarters),
            After::PowerLoss(Unsynced::HalfKept),
        );
    }
}

#[test]
fn one_failed_operation_then_process_restart() {
    exhaust(SyncPolicy::Always, Fault::Error, After::ProcessRestart);
}

#[test]
fn one_failed_operation_then_power_loss() {
    exhaust(
        SyncPolicy::Always,
        Fault::Error,
        After::PowerLoss(Unsynced::Lost),
    );
}

/// Crash the workload, then crash again at every operation of the recovery.
fn exhaust_recovery(first: After, second: After) {
    exhaust_recovery_scenario(Scenario::Basic, first, second);
}

fn exhaust_recovery_scenario(scenario: Scenario, first: After, second: After) {
    let policy = SyncPolicy::Always;
    let total = operations(scenario, policy).len();
    for index in 0..total {
        for recovery_index in 0.. {
            let (_tmp, dir) = database_dir();
            let _sim = fault::install(&dir);
            fault::arm(index, Fault::Crash);
            let result = run(&dir, scenario, policy, false);
            restart(first);

            fault::arm(recovery_index, Fault::Crash);
            let finished = StrataKV::open(&dir, scenario.options(policy)).is_ok();
            restart(second);
            let context = format!(
                "crash at op {index} ({first:?}), again at recovery op {recovery_index} ({second:?})"
            );
            verify(&dir, policy, &result.allowed(false), &context);
            if finished {
                break;
            }
            assert!(recovery_index < 500, "{context}: recovery never finished");
        }
    }
}

#[test]
fn process_crash_during_recovery() {
    exhaust_recovery(After::ProcessRestart, After::ProcessRestart);
}

#[test]
fn power_loss_during_recovery_after_a_process_crash() {
    exhaust_recovery(After::ProcessRestart, After::PowerLoss(Unsynced::Lost));
}

#[test]
fn power_loss_during_recovery_after_a_power_loss() {
    exhaust_recovery(
        After::PowerLoss(Unsynced::HalfKept),
        After::PowerLoss(Unsynced::Lost),
    );
}

#[test]
fn data_whose_fsync_failed_is_made_durable_before_new_writes_build_on_it() {
    let (_tmp, dir) = database_dir();
    let _sim = fault::install(&dir);
    let big = options_without_auto_flush();

    let db = StrataKV::open(&dir, big.clone()).unwrap();
    db.put(b"a", b"1").unwrap();
    // Operations of the next put: WAL write (0), WAL sync (1). Fail the sync.
    fault::arm(1, Fault::Error);
    assert!(db.put(b"b", b"2").is_err());
    assert!(matches!(db.put(b"x", b"y"), Err(Error::WalPoisoned)));
    drop(db);
    fault::revive();

    // The unsynced record is still readable after a mere process restart.
    let db = StrataKV::open(&dir, big.clone()).unwrap();
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    db.put(b"c", b"3").unwrap();
    drop(db);
    fault::power_loss(Unsynced::Lost);

    let db = StrataKV::open(&dir, big).expect("no hole may be left in the WAL");
    for (k, v) in [(b"a", b"1"), (b"b", b"2"), (b"c", b"3")] {
        assert_eq!(db.get(k).unwrap(), Some(v.to_vec()));
    }
}

fn options_without_auto_flush() -> Options {
    Options::default()
}

#[test]
fn every_newly_created_directory_level_is_made_durable() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("a").join("b").join("db");
    let _sim = fault::install(&dir);
    drop(StrataKV::open(&dir, Options::default()).unwrap());

    let synced = fault::synced_dirs();
    for parent in [
        tmp.path().to_path_buf(),
        tmp.path().join("a"),
        tmp.path().join("a").join("b"),
    ] {
        assert!(synced.contains(&parent), "{} not synced", parent.display());
    }
}

#[test]
fn power_loss_model_really_discards_unsynced_data() {
    // Guards the tests above against a simulator that silently keeps everything.
    let (_tmp, dir) = database_dir();
    let _sim = fault::install(&dir);
    let never = Options {
        sync_policy: SyncPolicy::Never,
        ..Options::default()
    };
    let db = StrataKV::open(&dir, never.clone()).unwrap();
    db.put(b"unsynced", b"gone").unwrap();
    drop(db);
    fault::power_loss(Unsynced::Lost);
    let db = StrataKV::open(&dir, never).unwrap();
    assert_eq!(db.get(b"unsynced").unwrap(), None);
}

// ------------------------------------------------------------------ compaction

#[test]
fn compaction_workload_reaches_every_compaction_step() {
    let events = operations(Scenario::Compaction, SyncPolicy::Always);
    let count = |op: Op, matches: &dyn Fn(&str) -> bool| {
        events
            .iter()
            .filter(|(o, t)| *o == op && matches(t))
            .count()
    };
    let point = |name: &'static str| count(Op::Point, &|t| t == name);
    assert!(point("compaction:output-finalized") >= 3);
    assert!(point("compaction:published") >= 3);
    assert!(point("compaction:before-retire") >= 3);
    assert!(
        count(Op::Remove, &|t| t.ends_with(".sst")) >= 6,
        "inputs are retired"
    );
}

fn compaction(fault: Fault, after: After) {
    exhaust_scenario(Scenario::Compaction, SyncPolicy::Always, fault, after);
}

#[test]
fn compaction_process_crash_at_every_operation() {
    compaction(Fault::Crash, After::ProcessRestart);
}

#[test]
fn compaction_power_loss_at_every_operation() {
    compaction(Fault::Crash, After::PowerLoss(Unsynced::Lost));
}

#[test]
fn compaction_power_loss_keeping_part_of_unsynced_data() {
    compaction(Fault::Crash, After::PowerLoss(Unsynced::HalfKept));
}

#[test]
fn compaction_manifest_rename_persisted_first() {
    compaction(Fault::Crash, After::PowerLoss(Unsynced::ManifestRenameKept));
}

#[test]
fn compaction_torn_writes() {
    for quarters in 1..4 {
        compaction(
            Fault::TornWrite(quarters),
            After::PowerLoss(Unsynced::HalfKept),
        );
    }
    compaction(Fault::TornWrite(2), After::ProcessRestart);
}

#[test]
fn compaction_one_failed_operation_then_process_restart() {
    compaction(Fault::Error, After::ProcessRestart);
}

#[test]
fn compaction_one_failed_operation_then_power_loss() {
    compaction(Fault::Error, After::PowerLoss(Unsynced::Lost));
}

#[test]
fn compaction_never_policy_power_loss_keeps_a_prefix() {
    exhaust_scenario(
        Scenario::Compaction,
        SyncPolicy::Never,
        Fault::Crash,
        After::PowerLoss(Unsynced::Lost),
    );
}

#[test]
fn compaction_interrupted_then_recovery_interrupted() {
    exhaust_recovery_scenario(
        Scenario::Compaction,
        After::ProcessRestart,
        After::PowerLoss(Unsynced::Lost),
    );
}

#[test]
fn a_failure_after_the_output_is_finished_removes_it_at_once() {
    // Fail each operation from the output's rename up to the commit point.
    let setup = |dir: &Path| {
        let db = StrataKV::open(dir, Options::default()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"b", b"2").unwrap();
        db.flush().unwrap();
        db
    };
    let (_tmp, dir) = database_dir();
    let _sim = fault::install(&dir);
    let db = setup(&dir);
    fault::revive();
    db.compact_all().unwrap().unwrap();
    let events = fault::events();
    let renamed = events
        .iter()
        .position(|(op, t)| *op == Op::Rename && t.ends_with(".sst"))
        .unwrap();
    let publishing = events
        .iter()
        .position(|(_, t)| t == "MANIFEST.tmp")
        .unwrap();
    drop(db);
    assert!(publishing > renamed + 1);

    for index in renamed..publishing {
        let (_tmp, dir) = database_dir();
        let _sim = fault::install(&dir);
        let db = setup(&dir);
        fault::arm(index, Fault::Error);
        assert!(db.compact_all().is_err(), "operation {index}");
        assert_directory_matches_manifest(&dir);
        assert_eq!(db.table_count().unwrap(), 2);
        db.compact_all().unwrap().unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    }
}

// ------------------------------------------------------------------ background

#[test]
fn background_workload_reaches_flush_and_compaction_on_other_threads() {
    let events = operations(Scenario::BackgroundSettled, SyncPolicy::Always);
    for name in [
        "wal:rotated",
        "manifest:published",
        "wal:before-retire",
        "compaction:published",
    ] {
        assert!(
            events.iter().any(|(op, t)| *op == Op::Point && t == name),
            "{name} was not reached"
        );
    }
}

/// Runs are not deterministic here: threads interleave differently each time.
/// Whatever the interleaving, recovery must satisfy the contract.
fn background(scenario: Scenario, fault: Fault, after: After) {
    exhaust_scenario(scenario, SyncPolicy::Always, fault, after);
}

#[test]
fn background_process_crash_at_every_operation() {
    background(Scenario::Background, Fault::Crash, After::ProcessRestart);
    background(
        Scenario::BackgroundSettled,
        Fault::Crash,
        After::ProcessRestart,
    );
}

#[test]
fn background_power_loss_at_every_operation() {
    for after in [
        After::PowerLoss(Unsynced::Lost),
        After::PowerLoss(Unsynced::HalfKept),
        After::PowerLoss(Unsynced::ManifestRenameKept),
    ] {
        background(Scenario::Background, Fault::Crash, after);
        background(Scenario::BackgroundSettled, Fault::Crash, after);
    }
}

#[test]
fn background_torn_writes_then_power_loss() {
    background(
        Scenario::Background,
        Fault::TornWrite(2),
        After::PowerLoss(Unsynced::HalfKept),
    );
}

#[test]
fn background_one_failed_operation() {
    for scenario in [Scenario::Background, Scenario::BackgroundSettled] {
        background(scenario, Fault::Error, After::ProcessRestart);
        background(scenario, Fault::Error, After::PowerLoss(Unsynced::Lost));
    }
}

#[test]
fn background_never_policy_power_loss_keeps_a_prefix() {
    exhaust_scenario(
        Scenario::Compaction,
        SyncPolicy::Never,
        Fault::Crash,
        After::PowerLoss(Unsynced::HalfKept),
    );
}

/// Several immutable MemTables, each with its own WAL segment, then power loss.
#[test]
fn power_loss_with_several_segments_waiting_to_be_flushed() {
    for policy in [SyncPolicy::Always, SyncPolicy::Never] {
        let (_tmp, dir) = database_dir();
        let _sim = fault::install(&dir);
        let options = Options {
            sync_policy: policy,
            memtable_flush_bytes: 1,
            max_immutable_memtables: 8,
            background_work: true,
            ..Options::default()
        };
        // Every flush fails: a directory occupies each possible table name.
        fs::create_dir_all(&dir).unwrap();
        for n in 1..40 {
            fs::create_dir(dir.join(format!("{n:06}.sst.tmp"))).unwrap();
        }
        let db = StrataKV::open(&dir, options.clone()).unwrap();
        for k in 0..KEYS {
            db.put(&key(k), &[k]).unwrap();
        }
        db.wait_for_background().unwrap();
        assert_eq!(db.immutable_count().unwrap(), usize::from(KEYS));
        assert!(db.background_error().unwrap().is_some());
        drop(db);
        for n in 1..40 {
            fs::remove_dir(dir.join(format!("{n:06}.sst.tmp"))).unwrap();
        }
        fault::power_loss(Unsynced::Lost);

        // Each put filled a MemTable, and rotation syncs the segment it closes,
        // so every write survives even under Never.
        let db = StrataKV::open(&dir, Options::default()).unwrap();
        assert_eq!(db.last_sequence().unwrap(), Some(u64::from(KEYS)));
        for k in 0..KEYS {
            assert_eq!(db.get(&key(k)).unwrap(), Some(vec![k]), "{policy:?}");
        }
    }
}

// ------------------------------------------------------------------ disk full

#[test]
fn disk_full_from_every_operation_then_space_is_freed() {
    for scenario in [Scenario::Basic, Scenario::Compaction] {
        exhaust_scenario(
            scenario,
            SyncPolicy::Always,
            Fault::DiskFull,
            After::ProcessRestart,
        );
        exhaust_scenario(
            scenario,
            SyncPolicy::Always,
            Fault::DiskFull,
            After::PowerLoss(Unsynced::Lost),
        );
    }
}

#[test]
fn disk_full_with_background_work() {
    exhaust_scenario(
        Scenario::Background,
        SyncPolicy::Always,
        Fault::DiskFull,
        After::PowerLoss(Unsynced::HalfKept),
    );
}

#[test]
fn the_disk_full_simulation_really_rejects_writes_until_revived() {
    let (_tmp, dir) = database_dir();
    let _sim = fault::install(&dir);
    let db = StrataKV::open(&dir, Options::default()).unwrap();
    fault::arm(0, Fault::DiskFull);
    let err = db.put(b"k", b"v").unwrap_err();
    assert!(matches!(err, Error::Io { .. }), "{err}");
    assert!(matches!(db.put(b"k", b"v"), Err(Error::WalPoisoned)));
    assert!(db.flush().is_err());
    drop(db);
    assert!(
        StrataKV::open(&dir, Options::default()).is_err(),
        "still full"
    );
    fault::revive();
    let db = StrataKV::open(&dir, Options::default()).unwrap();
    db.put(b"k", b"v").unwrap();
}
