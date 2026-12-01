#![no_main]

use libfuzzer_sys::fuzz_target;
use strata_kv::sstable::BloomFilter;
use strata_kv_fuzz::{mode, reseal_trailing};

fuzz_target!(|input: &[u8]| {
    let Some((reseal, mut data)) = mode(input) else {
        return;
    };
    if reseal {
        reseal_trailing(&mut data, b"STKB");
    }
    if let Ok(mut filter) = BloomFilter::decode(&data) {
        assert_eq!(filter.encode(), data);
        filter.may_contain(&data[..data.len().min(32)]);
        filter.insert(b"added");
        assert!(filter.may_contain(b"added"));
        let _ = filter.theoretical_false_positive_rate();
    }
});
