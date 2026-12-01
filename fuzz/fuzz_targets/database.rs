#![no_main]
//! A whole database directory made from the input: a manifest, a log and a
//! table. Opening must succeed or fail cleanly, and an opened database must
//! survive being used.

use libfuzzer_sys::fuzz_target;
use strata_kv::{Options, StrataKV, SyncPolicy};
use strata_kv_fuzz::{mode, reseal_log, reseal_table, reseal_trailing, scratch};

fuzz_target!(|input: &[u8]| {
    let Some((reseal, data)) = mode(input) else {
        return;
    };
    // Two 2-byte lengths split the rest into manifest, log and table.
    let [a, b, c, d, rest @ ..] = data.as_slice() else {
        return;
    };
    let manifest_len = usize::from(u16::from_le_bytes([*a, *b])).min(rest.len());
    let (manifest, rest) = rest.split_at(manifest_len);
    let log_len = usize::from(u16::from_le_bytes([*c, *d])).min(rest.len());
    let (log, table) = rest.split_at(log_len);
    let (mut manifest, mut log, mut table) = (manifest.to_vec(), log.to_vec(), table.to_vec());
    if reseal {
        reseal_trailing(&mut manifest, b"STKM");
        reseal_log(&mut log);
        reseal_table(&mut table);
    }

    let (_guard, dir) = scratch();
    std::fs::write(dir.join("MANIFEST"), manifest).expect("write");
    std::fs::write(dir.join("000001.wal"), log).expect("write");
    if !table.is_empty() {
        std::fs::write(dir.join("000002.sst"), table).expect("write");
    }
    let options = Options {
        sync_policy: SyncPolicy::Never,
        ..Options::default()
    };
    let Ok(db) = StrataKV::open(&dir, options) else {
        return;
    };
    let _ = db.get(b"");
    let _ = db.get(b"apple");
    let _ = db.put(b"apple", b"fuzzed");
    let _ = db.flush();
    let _ = db.compact_all();
    let _ = db.get(b"apple");
});
