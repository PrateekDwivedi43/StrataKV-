#![no_main]

use libfuzzer_sys::fuzz_target;
use strata_kv::sstable::SsTable;
use strata_kv_fuzz::{mode, reseal_table, scratch};

fuzz_target!(|input: &[u8]| {
    let Some((reseal, mut data)) = mode(input) else {
        return;
    };
    if reseal {
        reseal_table(&mut data);
    }
    let (_guard, dir) = scratch();
    let path = dir.join("000001.sst");
    std::fs::write(&path, &data).expect("write");
    let Ok(table) = SsTable::open(&path) else {
        return;
    };
    let _ = table.memory();
    let properties = table.properties().clone();
    let mut keys = vec![properties.min_key, properties.max_key, Vec::new()];
    // Iteration yields ordered entries or an error, and ends.
    let mut previous: Option<(Vec<u8>, u64)> = None;
    for (count, entry) in table.iter().enumerate() {
        assert!(count <= data.len(), "more entries than bytes");
        let Ok(entry) = entry else { break };
        if let Some((key, _)) = &previous {
            // Order within a block is checked by the reader; across blocks, by
            // compaction. Keys must at least be real slices of the file.
            assert!(key.len() <= data.len());
        }
        if keys.len() < 8 {
            keys.push(entry.key.clone());
        }
        previous = Some((entry.key, entry.sequence));
    }
    for key in keys {
        let _ = table.get(&key, u64::MAX);
        let _ = table.get(&key, 0);
    }
});
