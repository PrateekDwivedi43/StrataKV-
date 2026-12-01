//! Opening a directory must never delete files StrataKV did not create.

use std::fs;

use strata_kv::{Options, StrataKV};

#[test]
fn unrelated_files_survive_opening_and_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let unrelated = [
        "notes.txt",
        "report.tmp",
        "download.zip.tmp",
        "backup.sst.tmp",
        "old.wal.tmp",
        "MANIFEST.old.tmp",
        ".tmp",
        "data.sst",
        "journal.wal",
    ];
    for name in unrelated {
        fs::write(dir.path().join(name), name).unwrap();
    }

    for round in 0..3 {
        let db = StrataKV::open(dir.path(), Options::default()).unwrap();
        db.put(b"k", b"v").unwrap();
        db.flush().unwrap();
        for name in unrelated {
            assert_eq!(
                fs::read_to_string(dir.path().join(name)).ok().as_deref(),
                Some(name),
                "{name} was changed or removed in round {round}"
            );
        }
    }
}

#[test]
fn the_engines_own_leftover_temporary_files_are_still_removed() {
    let dir = tempfile::tempdir().unwrap();
    drop(StrataKV::open(dir.path(), Options::default()).unwrap());
    let leftovers = ["000007.sst.tmp", "000008.wal.tmp", "MANIFEST.tmp"];
    for name in leftovers {
        fs::write(dir.path().join(name), "partial").unwrap();
    }
    let db = StrataKV::open(dir.path(), Options::default()).unwrap();
    assert_eq!(db.recovery_info().orphan_files_removed, leftovers.len());
    for name in leftovers {
        assert!(!dir.path().join(name).exists(), "{name}");
    }
}
