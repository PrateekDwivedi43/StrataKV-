#![no_main]

use std::path::Path;

use libfuzzer_sys::fuzz_target;
use strata_kv::manifest::Manifest;
use strata_kv_fuzz::{mode, reseal_trailing};

fuzz_target!(|input: &[u8]| {
    let Some((reseal, mut data)) = mode(input) else {
        return;
    };
    if reseal {
        reseal_trailing(&mut data, b"STKM");
    }
    if let Ok(manifest) = Manifest::decode(&data, Path::new("MANIFEST")) {
        // Accepted means canonical: it encodes back to the same bytes.
        assert_eq!(manifest.encode(), data);
    }
});
