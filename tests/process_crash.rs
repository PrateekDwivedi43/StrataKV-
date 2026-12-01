//! Real process termination: a child process writes and compacts until the parent
//! kills it (`SIGKILL` on Unix) at an arbitrary moment.
//!
//! This is a process crash, **not** a power loss: the operating system survives
//! and keeps everything the child had written. Power loss is covered by the
//! simulation in `src/recovery_tests.rs`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use strata_kv::{CompactionOptions, Options, StrataKV};

const DIR_VARIABLE: &str = "STRATA_CRASH_CHILD_DIR";
const BACKGROUND_VARIABLE: &str = "STRATA_CRASH_CHILD_BACKGROUND";
const ROUNDS: u64 = 40;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn options(background_work: bool) -> Options {
    Options {
        background_work,
        memtable_flush_bytes: 1500,
        auto_compaction: true,
        compaction: CompactionOptions {
            min_tables: 3,
            max_tables_per_compaction: 4,
            size_ratio: 2.0,
            small_table_bytes: 4096,
            max_tables: 5,
        },
        ..Options::default()
    }
}

fn key(sequence: u64) -> Vec<u8> {
    format!("key{:03}", (sequence * 7919) % 61).into_bytes()
}

/// The value written by operation `sequence`; `None` for a delete.
fn value(sequence: u64) -> Option<Vec<u8>> {
    (!sequence.is_multiple_of(4))
        .then(|| format!("value-{sequence}-{}", "x".repeat(30)).into_bytes())
}

fn apply(db: &StrataKV, sequence: u64) {
    match value(sequence) {
        Some(v) => db.put(&key(sequence), &v).unwrap(),
        None => db.delete(&key(sequence)).unwrap(),
    }
}

fn model_after(sequence: u64) -> Model {
    let mut model = Model::new();
    for s in 1..=sequence {
        match value(s) {
            Some(v) => model.insert(key(s), v),
            None => model.remove(&key(s)),
        };
    }
    model
}

fn contents(db: &StrataKV) -> Model {
    (0..61)
        .map(|k| format!("key{k:03}").into_bytes())
        .filter_map(|k| db.get(&k).unwrap().map(|v| (k, v)))
        .collect()
}

/// Does nothing in a normal test run; the parent test starts it as a child.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var(DIR_VARIABLE) else {
        return;
    };
    let background = std::env::var_os(BACKGROUND_VARIABLE).is_some();
    let db = StrataKV::open(dir, options(background)).unwrap();
    let start = db.last_sequence().unwrap().unwrap_or(0);
    for sequence in start + 1..start + 1_000_000 {
        apply(&db, sequence);
        // Acknowledge to the parent only after the engine acknowledged.
        println!("ack {sequence}");
        if sequence.is_multiple_of(150) {
            db.compact_all().unwrap();
        }
    }
}

#[test]
fn killing_the_process_during_writes_and_compaction_loses_nothing_acknowledged() {
    kill_repeatedly(false);
}

#[test]
fn killing_the_process_during_background_work_loses_nothing_acknowledged() {
    kill_repeatedly(true);
}

fn kill_repeatedly(background: bool) {
    let dir = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    let mut recovered = 0u64;
    let mut interrupted_file_operations = 0usize;
    let mut random = 0x2545_f491_4f6c_dd1du64;

    // The same directory throughout, so crashes accumulate.
    for round in 0..ROUNDS {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let mut command = Command::new(&executable);
        command
            .args(["crash_child", "--exact", "--nocapture", "--test-threads=1"])
            .env(DIR_VARIABLE, dir.path())
            .stdout(Stdio::piped());
        if background {
            command.env(BACKGROUND_VARIABLE, "1");
        }
        let mut child = command.spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        // The harness may print on the same line before the first message.
        let parse = |line: &str| -> Option<u64> {
            line.rsplit_once("ack ")
                .and_then(|(_, n)| n.trim().parse().ok())
        };
        let target = recovered + 1 + random % 400;
        let mut acknowledged = recovered;
        while acknowledged < target {
            let line = lines.next().expect("child ended early").unwrap();
            acknowledged = parse(&line).unwrap_or(acknowledged);
        }
        thread::sleep(Duration::from_micros(random % 4000));
        child.kill().unwrap();
        // Messages already in the pipe were acknowledged too.
        for line in lines.map_while(Result::ok) {
            acknowledged = parse(&line).unwrap_or(acknowledged);
        }
        child.wait().unwrap();

        let db = StrataKV::open(dir.path(), options(background))
            .unwrap_or_else(|e| panic!("round {round}: recovery failed: {e}"));
        let sequence = db.last_sequence().unwrap().unwrap_or(0);
        // At most the one operation in progress may exist beyond the last ack.
        assert!(
            sequence == acknowledged || sequence == acknowledged + 1,
            "round {round}: acknowledged {acknowledged}, recovered {sequence}"
        );
        assert_eq!(contents(&db), model_after(sequence), "round {round}");
        let info = db.recovery_info();
        interrupted_file_operations += info.orphan_files_removed + info.obsolete_wal_files_removed;
        recovered = sequence;
    }
    println!(
        "background={background}: {ROUNDS} kills, {recovered} writes recovered, \
         {interrupted_file_operations} leftover files cleaned up"
    );
}
