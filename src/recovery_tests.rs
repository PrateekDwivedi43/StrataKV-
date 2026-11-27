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
use crate::{Error, Options, StrataKV, SyncPolicy};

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
fn run(dir: &Path, policy: SyncPolicy, keep_going: bool) -> Run {
    let mut run = Run {
        states: vec![Model::new()],
        in_flight: None,
        synced_floor: 0,
    };
    let open = || {
        StrataKV::open(dir, options(policy)).or_else(|err| {
            if keep_going {
                StrataKV::open(dir, options(policy))
            } else {
                Err(err)
            }
        })
    };
    let Ok(mut db) = open() else { return run };

    for (index, step) in workload().into_iter().enumerate() {
        match step {
            Step::Put(k) | Step::Delete(k) => {
                let mut next = run.states[run.states.len() - 1].clone();
                let tables_before = db.table_count().unwrap();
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
                        if db.table_count().unwrap() > tables_before {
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
                // Whatever just happened, the live handle must not serve a value
                // that was never written.
                let live = db.get(&key(k)).unwrap();
                let acknowledged = run.states[run.states.len() - 1].get(&key(k));
                let in_flight = run.in_flight.as_ref().map(|m| m.get(&key(k)));
                assert!(
                    live.as_ref() == acknowledged || in_flight == Some(live.as_ref()),
                    "live read returned unexpected data"
                );
            }
            Step::Flush => match db.flush() {
                Ok(()) => run.synced_floor = run.states.len() - 1,
                Err(_) if keep_going => {}
                Err(_) => return run,
            },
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
    let tables: Vec<String> = manifest.tables.iter().map(|t| t.file_name()).collect();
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
fn operations(policy: SyncPolicy) -> Vec<(Op, String)> {
    let (_tmp, dir) = database_dir();
    let _sim = fault::install(&dir);
    let result = run(&dir, policy, false);
    assert!(result.in_flight.is_none());
    let writes = workload()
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
    let total = operations(policy).len();
    let lossy = policy == SyncPolicy::Never && matches!(after, After::PowerLoss(_));
    for index in 0..total {
        let (_tmp, dir) = database_dir();
        let _sim = fault::install(&dir);
        fault::arm(index, fault);
        let result = run(&dir, policy, fault == Fault::Error);
        let tripped = fault::events().get(index).cloned();
        restart(after);
        let context = format!("{policy:?} {fault:?} {after:?} at op {index} {tripped:?}");
        verify(&dir, policy, &result.allowed(lossy), &context);
    }
}

#[test]
fn workload_reaches_every_required_fault_point() {
    let events = operations(SyncPolicy::Always);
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
    let policy = SyncPolicy::Always;
    let total = operations(policy).len();
    for index in 0..total {
        for recovery_index in 0.. {
            let (_tmp, dir) = database_dir();
            let _sim = fault::install(&dir);
            fault::arm(index, Fault::Crash);
            let result = run(&dir, policy, false);
            restart(first);

            fault::arm(recovery_index, Fault::Crash);
            let finished = StrataKV::open(&dir, options(policy)).is_ok();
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
