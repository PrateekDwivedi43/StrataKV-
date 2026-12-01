#![no_main]

use libfuzzer_sys::fuzz_target;
use strata_kv::wal::{replay, WalTail};
use strata_kv_fuzz::{mode, reseal_log, scratch};

fuzz_target!(|input: &[u8]| {
    let Some((reseal, mut data)) = mode(input) else {
        return;
    };
    if reseal {
        reseal_log(&mut data);
    }
    let (_guard, dir) = scratch();
    let path = dir.join("000001.wal");
    std::fs::write(&path, &data).expect("write");
    for last_file in [true, false] {
        let Ok(result) = replay(&path, None, last_file) else {
            continue;
        };
        let valid = result.valid_len as usize;
        assert!(valid <= data.len());
        assert!(result.records.windows(2).all(|w| w[0].sequence < w[1].sequence));
        match result.tail {
            WalTail::Clean => assert_eq!(valid, data.len()),
            WalTail::Torn { discarded_bytes } => {
                assert!(last_file);
                assert_eq!(valid + discarded_bytes as usize, data.len());
            }
        }
        // The accepted prefix is exactly the records.
        let encoded: Vec<u8> = result
            .records
            .iter()
            .flat_map(|r| r.encode().expect("re-encode"))
            .collect();
        assert_eq!(encoded, data[..valid]);
    }
});
