#![no_main]

use libfuzzer_sys::fuzz_target;
use strata_kv::record::decode;
use strata_kv_fuzz::{mode, reseal_log};

fuzz_target!(|input: &[u8]| {
    let Some((reseal, mut data)) = mode(input) else {
        return;
    };
    if reseal {
        reseal_log(&mut data);
    }
    if let Ok(Some((record, used))) = decode(&data) {
        assert!(used <= data.len());
        // An accepted record re-encodes to exactly the bytes it came from.
        assert_eq!(record.encode().expect("re-encode"), data[..used]);
        // Every proper prefix of it is "incomplete", never an error.
        for end in [0, used / 2, used - 1] {
            assert_eq!(decode(&data[..end]), Ok(None));
        }
    }
});
