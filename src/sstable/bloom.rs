//! Bloom filter over user keys.
//!
//! A filter answers "definitely absent" or "possibly present". It never gives a
//! false negative for an inserted key; it gives false positives at roughly the
//! configured rate when it holds no more keys than it was sized for.
//!
//! # Sizing
//!
//! For `n` expected keys and false-positive probability `p`:
//! `bits = ceil(n * -ln p / (ln 2)^2)` (at least 64, rounded up to whole bytes)
//! and `hashes = round(-log2 p)`. That is about 4.8 bits per key at 10 %, 9.6 at
//! 1 % and 14.4 at 0.1 %.
//!
//! # Hashing
//!
//! Hashing is part of the file format and therefore fixed: 64-bit FNV-1a over the
//! key, then the SplitMix64 finalizer. Probe `i` uses bit
//! `(h1 + i * h2) mod bits`, where `h1` is that hash and `h2` is derived from it
//! and forced odd (double hashing). It does not use `std`'s hasher, whose output
//! may change between releases. The hash is **not** resistant to deliberately
//! chosen keys: an adversary who controls keys can raise the false-positive rate
//! (costing reads, never correctness).
//!
//! # Serialized form (little-endian)
//!
//! | Field | Size | Meaning |
//! |---|---:|---|
//! | magic | 4 | `STKB` |
//! | version | 1 | `1` |
//! | hash | 1 | `1` = the scheme above |
//! | num_hashes | 1 | 1..=30 |
//! | reserved | 1 | `0` |
//! | num_bits | 8 | multiple of 8, at least 64 |
//! | key_count | 8 | insertions performed |
//! | bits | num_bits / 8 | bit `b` is bit `b % 8` of byte `b / 8` |
//! | crc32c | 4 | CRC32C of everything before it |

use std::fmt;

use crate::error::{Error, Result};

const MAGIC: &[u8; 4] = b"STKB";
const VERSION: u8 = 1;
const HASH_FNV1A_SPLITMIX: u8 = 1;
const HEADER_LEN: usize = 4 + 1 + 1 + 1 + 1 + 8 + 8;
const MAX_HASHES: u8 = 30;
const MIN_BITS: u64 = 64;
/// Upper bound on the bit array (512 MiB).
const MAX_BITS: u64 = 1 << 32;

/// Smallest configurable false-positive probability.
pub const MIN_FALSE_POSITIVE_RATE: f64 = 1e-9;
/// Largest configurable false-positive probability.
pub const MAX_FALSE_POSITIVE_RATE: f64 = 0.5;

/// A serialized filter that cannot be accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilterDecodeError(&'static str);

impl fmt::Display for FilterDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid Bloom filter: {}", self.0)
    }
}

impl std::error::Error for FilterDecodeError {}

/// A Bloom filter. See the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BloomFilter {
    num_hashes: u8,
    num_bits: u64,
    key_count: u64,
    bits: Vec<u8>,
}

/// SplitMix64 finalizer.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The stable 64-bit key hash used by every filter.
pub(crate) fn hash_key(key: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in key {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    mix(hash)
}

impl BloomFilter {
    /// An empty filter sized for `expected_keys` at `false_positive_rate`.
    ///
    /// Inserting more keys than expected is allowed: there are still no false
    /// negatives, but the false-positive rate rises.
    pub fn new(expected_keys: u64, false_positive_rate: f64) -> Result<Self> {
        // `contains` is false for NaN, so NaN is rejected too.
        if !(MIN_FALSE_POSITIVE_RATE..=MAX_FALSE_POSITIVE_RATE).contains(&false_positive_rate) {
            return Err(Error::InvalidArgument(format!(
                "false positive rate {false_positive_rate} is outside \
                 {MIN_FALSE_POSITIVE_RATE}..={MAX_FALSE_POSITIVE_RATE}"
            )));
        }
        let ln2 = std::f64::consts::LN_2;
        let wanted = (expected_keys.max(1) as f64 * -false_positive_rate.ln() / (ln2 * ln2)).ceil();
        if wanted > MAX_BITS as f64 {
            return Err(Error::InvalidArgument(format!(
                "a filter for {expected_keys} keys would exceed {MAX_BITS} bits"
            )));
        }
        let num_bits = (wanted as u64).max(MIN_BITS).div_ceil(8) * 8;
        let num_hashes = (-false_positive_rate.log2())
            .round()
            .clamp(1.0, f64::from(MAX_HASHES)) as u8;
        Ok(Self {
            num_hashes,
            num_bits,
            key_count: 0,
            bits: vec![0; (num_bits / 8) as usize],
        })
    }

    /// Add `key` to the set.
    pub fn insert(&mut self, key: &[u8]) {
        self.insert_hash(hash_key(key));
    }

    /// `false` means `key` was definitely never inserted.
    pub fn may_contain(&self, key: &[u8]) -> bool {
        let hash = hash_key(key);
        self.positions(hash)
            .all(|bit| self.bits[(bit / 8) as usize] & (1 << (bit % 8)) != 0)
    }

    pub(crate) fn insert_hash(&mut self, hash: u64) {
        for bit in self.positions(hash) {
            self.bits[(bit / 8) as usize] |= 1 << (bit % 8);
        }
        // A decoded filter may already claim any count.
        self.key_count = self.key_count.saturating_add(1);
    }

    /// Bit positions probed for `hash`. Borrows nothing from `self`.
    fn positions(&self, hash: u64) -> impl Iterator<Item = u64> {
        let step = mix(hash ^ 0x9e37_79b9_7f4a_7c15) | 1;
        let num_bits = self.num_bits;
        (0..u64::from(self.num_hashes))
            .map(move |i| hash.wrapping_add(i.wrapping_mul(step)) % num_bits)
    }

    pub fn num_bits(&self) -> u64 {
        self.num_bits
    }

    pub fn num_hashes(&self) -> u8 {
        self.num_hashes
    }

    /// Number of insertions performed.
    pub fn key_count(&self) -> u64 {
        self.key_count
    }

    /// Heap bytes held by the bit array.
    pub fn memory_bytes(&self) -> usize {
        self.bits.capacity()
    }

    /// Theoretical false-positive probability at the current fill:
    /// `(1 - e^(-k*n/m))^k`. A formula, not a measurement.
    pub fn theoretical_false_positive_rate(&self) -> f64 {
        let k = f64::from(self.num_hashes);
        let load = k * self.key_count as f64 / self.num_bits as f64;
        (1.0 - (-load).exp()).powf(k)
    }

    /// Serialize to the format in the module documentation.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.bits.len() + 4);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&[VERSION, HASH_FNV1A_SPLITMIX, self.num_hashes, 0]);
        out.extend_from_slice(&self.num_bits.to_le_bytes());
        out.extend_from_slice(&self.key_count.to_le_bytes());
        out.extend_from_slice(&self.bits);
        let crc = crc32c::crc32c(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    /// Parse and validate a serialized filter. `bytes` must be exactly one filter.
    pub fn decode(bytes: &[u8]) -> std::result::Result<Self, FilterDecodeError> {
        let fail = |detail| Err(FilterDecodeError(detail));
        if bytes.len() < HEADER_LEN + 4 {
            return fail("too short");
        }
        let (body, stored) = bytes.split_at(bytes.len() - 4);
        if crc32c::crc32c(body).to_le_bytes() != stored {
            return fail("checksum mismatch");
        }
        if &body[..4] != MAGIC {
            return fail("bad magic");
        }
        if body[4] != VERSION {
            return fail("unsupported version");
        }
        if body[5] != HASH_FNV1A_SPLITMIX {
            return fail("unknown hash scheme");
        }
        let num_hashes = body[6];
        if !(1..=MAX_HASHES).contains(&num_hashes) || body[7] != 0 {
            return fail("hash count out of range");
        }
        let mut word = [0u8; 8];
        word.copy_from_slice(&body[8..16]);
        let num_bits = u64::from_le_bytes(word);
        word.copy_from_slice(&body[16..24]);
        let key_count = u64::from_le_bytes(word);

        if !(MIN_BITS..=MAX_BITS).contains(&num_bits) || num_bits % 8 != 0 {
            return fail("bit count out of range");
        }
        let bits = &body[HEADER_LEN..];
        if bits.len() as u64 != num_bits / 8 {
            return fail("bit array length does not match bit count");
        }
        // Parameters that cannot have produced this array would mean the filter
        // may deny keys that exist.
        let set: u64 = bits.iter().map(|b| u64::from(b.count_ones())).sum();
        if set > key_count.saturating_mul(u64::from(num_hashes)) || (key_count > 0) != (set > 0) {
            return fail("set bits are inconsistent with the key count");
        }
        Ok(Self {
            num_hashes,
            num_bits,
            key_count,
            bits: bits.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(prefix: &str, i: u64) -> Vec<u8> {
        format!("{prefix}{i:08}").into_bytes()
    }

    #[test]
    fn inserted_keys_are_always_reported_present() {
        for rate in [0.5, 0.1, 0.01, 0.001, 1e-9] {
            for count in [1u64, 2, 7, 100, 5000] {
                let mut filter = BloomFilter::new(count, rate).unwrap();
                for i in 0..count {
                    filter.insert(&key("k", i));
                }
                for i in 0..count {
                    assert!(filter.may_contain(&key("k", i)), "{rate} {count} {i}");
                }
            }
        }
    }

    #[test]
    fn overfilling_never_causes_false_negatives() {
        let mut filter = BloomFilter::new(10, 0.01).unwrap();
        for i in 0..2000 {
            filter.insert(&key("k", i));
        }
        assert!((0..2000).all(|i| filter.may_contain(&key("k", i))));
        assert!(filter.theoretical_false_positive_rate() > 0.9);
    }

    #[test]
    fn odd_keys_are_supported() {
        let long = vec![0xABu8; 100_000];
        let keys: [&[u8]; 5] = [b"", b"\0", b"\0\0", &[0xFF; 3], &long];
        let mut filter = BloomFilter::new(keys.len() as u64, 0.01).unwrap();
        for k in keys {
            filter.insert(k);
        }
        assert!(keys.iter().all(|k| filter.may_contain(k)));
    }

    #[test]
    fn empty_filter_contains_nothing() {
        let filter = BloomFilter::new(0, 0.01).unwrap();
        assert!(!filter.may_contain(b"anything"));
        assert_eq!(BloomFilter::decode(&filter.encode()).unwrap(), filter);
    }

    #[test]
    fn measured_false_positive_rate_is_close_to_the_target() {
        const KEYS: u64 = 20_000;
        const PROBES: u64 = 200_000;
        // Different key shapes, including adjacent integers in binary.
        type Shape = fn(u64) -> Vec<u8>;
        let shapes: [(&str, Shape); 3] = [
            ("decimal", |i| format!("user:{i:010}").into_bytes()),
            ("binary", |i| i.to_be_bytes().to_vec()),
            ("sparse", |i| mix(i).to_le_bytes().to_vec()),
        ];
        for rate in [0.1, 0.01, 0.001] {
            for (name, shape) in shapes {
                let mut filter = BloomFilter::new(KEYS, rate).unwrap();
                for i in 0..KEYS {
                    filter.insert(&shape(i));
                }
                let hits = (KEYS..KEYS + PROBES)
                    .filter(|&i| filter.may_contain(&shape(i)))
                    .count();
                let measured = hits as f64 / PROBES as f64;
                assert!(
                    measured < rate * 1.35 && measured > rate * 0.65,
                    "{name} target {rate}: measured {measured}"
                );
            }
        }
    }

    #[test]
    fn sizing_follows_the_formula() {
        let one_percent = BloomFilter::new(1000, 0.01).unwrap();
        assert_eq!(one_percent.num_bits(), 9592);
        assert_eq!(one_percent.num_hashes(), 7);
        assert_eq!(one_percent.memory_bytes(), 1199);
        let tenth = BloomFilter::new(1000, 0.001).unwrap();
        assert!(tenth.num_bits() > one_percent.num_bits());
        assert_eq!(tenth.num_hashes(), 10);
        assert_eq!(BloomFilter::new(1, 0.5).unwrap().num_bits(), 64);
    }

    /// Found by fuzzing.
    #[test]
    fn inserting_into_a_filter_that_claims_the_maximum_key_count_does_not_overflow() {
        let mut filter = BloomFilter::new(4, 0.01).unwrap();
        filter.insert(b"a");
        let mut bytes = filter.encode();
        bytes[16..24].fill(0xFF);
        let end = bytes.len() - 4;
        let crc = crc32c::crc32c(&bytes[..end]);
        bytes[end..].copy_from_slice(&crc.to_le_bytes());

        let mut decoded = BloomFilter::decode(&bytes).unwrap();
        decoded.insert(b"b");
        assert_eq!(decoded.key_count(), u64::MAX);
        assert!(decoded.may_contain(b"a") && decoded.may_contain(b"b"));
    }

    #[test]
    fn invalid_parameters_are_rejected() {
        for rate in [0.0, -0.1, 0.51, 1.0, 1e-10, f64::NAN, f64::INFINITY] {
            assert!(BloomFilter::new(10, rate).is_err(), "{rate}");
        }
        assert!(BloomFilter::new(u64::MAX, 0.01).is_err());
    }

    #[test]
    fn hashing_is_pinned_to_reference_values() {
        // Computed independently (FNV-1a 64 followed by the SplitMix64
        // finalizer). Changing any of these breaks files already on disk.
        assert_eq!(hash_key(b""), 0xf52a_15e9_a9b5_e89b);
        assert_eq!(hash_key(b"a"), 0x02c0_bdbf_4814_20f8);
        assert_eq!(hash_key(b"hello"), 0x16fe_05a1_c75b_cd0f);
        assert_eq!(hash_key(b"user:0000000042"), 0xc569_34a0_74b6_79a3);
    }

    #[test]
    fn round_trips_and_is_deterministic() {
        let build = || {
            let mut filter = BloomFilter::new(300, 0.02).unwrap();
            for i in 0..300 {
                filter.insert(&key("k", i));
            }
            filter
        };
        let bytes = build().encode();
        assert_eq!(bytes, build().encode());
        let decoded = BloomFilter::decode(&bytes).unwrap();
        assert_eq!(decoded, build());
        assert!((0..300).all(|i| decoded.may_contain(&key("k", i))));
    }

    #[test]
    fn every_flipped_byte_and_truncation_is_rejected() {
        let mut filter = BloomFilter::new(20, 0.01).unwrap();
        filter.insert(b"x");
        let bytes = filter.encode();
        for index in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[index] ^= 0x10;
            assert!(BloomFilter::decode(&damaged).is_err(), "flip {index}");
        }
        for len in 0..bytes.len() {
            assert!(BloomFilter::decode(&bytes[..len]).is_err(), "len {len}");
        }
    }

    #[test]
    fn stored_parameters_are_validated_even_with_a_good_checksum() {
        let mut filter = BloomFilter::new(20, 0.01).unwrap();
        filter.insert(b"x");
        let good = filter.encode();
        type Damage = fn(&mut Vec<u8>);
        let cases: [(&str, Damage); 10] = [
            ("magic", |b| b[0] = b'X'),
            ("version", |b| b[4] = 2),
            ("hash scheme", |b| b[5] = 9),
            ("zero hashes", |b| b[6] = 0),
            ("too many hashes", |b| b[6] = 31),
            ("reserved", |b| b[7] = 1),
            ("bit count", |b| b[8] = b[8].wrapping_add(8)),
            ("unaligned bit count", |b| b[8] = b[8].wrapping_add(1)),
            ("no keys but bits set", |b| b[16..24].fill(0)),
            ("keys but no bits", |b| {
                let end = b.len() - 4;
                b[HEADER_LEN..end].fill(0);
            }),
        ];
        for (name, damage) in cases {
            let mut bytes = good.clone();
            damage(&mut bytes);
            let end = bytes.len() - 4;
            let crc = crc32c::crc32c(&bytes[..end]);
            bytes[end..].copy_from_slice(&crc.to_le_bytes());
            assert!(BloomFilter::decode(&bytes).is_err(), "{name} was accepted");
        }
    }
}
