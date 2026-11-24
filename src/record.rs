//! Binary record encoding used by the write-ahead log (WAL).
//!
//! Format v2 (all integers little-endian):
//! ```text
//! +--------+--------+------+--------+---------+---------+------------+---------+-----------+
//! | magic  | ver(1) | kind | seq(8) | key_len | val_len | hdr_crc(4) | payload | crc32c(4) |
//! | (4)    |        | (1)  |        | (4)     | (4)     |            |         |           |
//! +--------+--------+------+--------+---------+---------+------------+---------+-----------+
//! ```
//! `hdr_crc` is the CRC32C of the 22 bytes before it. The trailing checksum covers
//! every byte before it, including the header and `hdr_crc`.
//!
//! The header checksum exists so that a corrupted length field is reported as
//! corruption instead of looking like a truncated final record: a decoder can only
//! trust `key_len`/`val_len` (and therefore "more bytes are needed") once the header
//! has been verified.
//!
//! A decoder returns `Ok(None)` for an incomplete prefix; WAL replay may treat that
//! as a truncated final record. A checksum mismatch or invalid header is corruption
//! and must not be silently discarded.

use std::error::Error;
use std::fmt;

const MAGIC: &[u8; 4] = b"STKV";
const VERSION: u8 = 2;
/// Fixed header fields covered by the header checksum.
const HEADER_FIELDS_LEN: usize = 4 + 1 + 1 + 8 + 4 + 4;
const CHECKSUM_LEN: usize = 4;
/// Header fields plus the header checksum; the payload starts here.
const HEADER_LEN: usize = HEADER_FIELDS_LEN + CHECKSUM_LEN;

/// Defensive upper bounds for a single WAL record.
pub const MAX_KEY_LEN: usize = 1024 * 1024;
pub const MAX_VALUE_LEN: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    Put,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub sequence: u64,
    pub kind: RecordKind,
    pub key: Vec<u8>,
    /// `Some(value)` for Put (including an empty value), `None` for Delete.
    pub value: Option<Vec<u8>>,
}

impl Record {
    pub fn put(sequence: u64, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Self {
        Self {
            sequence,
            kind: RecordKind::Put,
            key: key.into(),
            value: Some(value.into()),
        }
    }

    pub fn delete(sequence: u64, key: impl Into<Vec<u8>>) -> Self {
        Self {
            sequence,
            kind: RecordKind::Delete,
            key: key.into(),
            value: None,
        }
    }

    /// Encode one record, including its checksums.
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        if self.key.len() > MAX_KEY_LEN {
            return Err(EncodeError::KeyTooLarge {
                actual: self.key.len(),
                max: MAX_KEY_LEN,
            });
        }

        let value_bytes: &[u8] = match (self.kind, self.value.as_deref()) {
            (RecordKind::Put, Some(value)) => value,
            (RecordKind::Delete, None) => &[],
            _ => return Err(EncodeError::InvalidValueForKind),
        };

        if value_bytes.len() > MAX_VALUE_LEN {
            return Err(EncodeError::ValueTooLarge {
                actual: value_bytes.len(),
                max: MAX_VALUE_LEN,
            });
        }

        let key_len = u32::try_from(self.key.len()).map_err(|_| EncodeError::LengthOverflow)?;
        let value_len =
            u32::try_from(value_bytes.len()).map_err(|_| EncodeError::LengthOverflow)?;

        let mut out =
            Vec::with_capacity(HEADER_LEN + self.key.len() + value_bytes.len() + CHECKSUM_LEN);
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.push(match self.kind {
            RecordKind::Put => 1,
            RecordKind::Delete => 2,
        });
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.extend_from_slice(&key_len.to_le_bytes());
        out.extend_from_slice(&value_len.to_le_bytes());
        let header_checksum = crc32c::crc32c(&out);
        out.extend_from_slice(&header_checksum.to_le_bytes());
        out.extend_from_slice(&self.key);
        out.extend_from_slice(value_bytes);

        let checksum = crc32c::crc32c(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        Ok(out)
    }
}

/// Errors encountered while encoding a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    KeyTooLarge { actual: usize, max: usize },
    ValueTooLarge { actual: usize, max: usize },
    InvalidValueForKind,
    LengthOverflow,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyTooLarge { actual, max } => {
                write!(f, "key length {actual} exceeds maximum {max}")
            }
            Self::ValueTooLarge { actual, max } => {
                write!(f, "value length {actual} exceeds maximum {max}")
            }
            Self::InvalidValueForKind => {
                write!(
                    f,
                    "Put records require a value; Delete records must not have one"
                )
            }
            Self::LengthOverflow => write!(f, "record length cannot be represented in the format"),
        }
    }
}

impl Error for EncodeError {}

/// Errors encountered while decoding a complete record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    BadMagic,
    UnsupportedVersion(u8),
    UnknownKind(u8),
    InvalidLengths,
    HeaderChecksumMismatch { expected: u32, actual: u32 },
    ChecksumMismatch { expected: u32, actual: u32 },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "invalid WAL record magic"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported WAL record version {version}")
            }
            Self::UnknownKind(kind) => write!(f, "unknown WAL record kind {kind}"),
            Self::InvalidLengths => write!(f, "invalid WAL record lengths"),
            Self::HeaderChecksumMismatch { expected, actual } => write!(
                f,
                "WAL header checksum mismatch: stored {expected:#010x}, computed {actual:#010x}"
            ),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "WAL checksum mismatch: stored {expected:#010x}, computed {actual:#010x}"
            ),
        }
    }
}

impl Error for DecodeError {}

/// Decode one record from the beginning of `input`.
///
/// Returns:
/// - `Ok(Some((record, bytes_consumed)))` for a complete, valid record;
/// - `Ok(None)` when `input` is a valid but incomplete prefix;
/// - `Err(...)` for invalid/corrupt data.
///
/// `Ok(None)` is only returned when every byte present so far is consistent with a
/// valid record: the magic matches, and once the full header is present its
/// checksum has verified, so the declared lengths can be trusted.
///
/// The function does not consume or copy bytes beyond this one record, so callers
/// can pass the remaining slice to decode subsequent records.
pub fn decode(input: &[u8]) -> Result<Option<(Record, usize)>, DecodeError> {
    // Compare whatever part of the magic is present: a short prefix that cannot
    // become `STKV` is garbage, not a truncated record.
    let magic_present = input.len().min(MAGIC.len());
    if input[..magic_present] != MAGIC[..magic_present] {
        return Err(DecodeError::BadMagic);
    }
    if input.len() < HEADER_LEN {
        return Ok(None);
    }

    let version = input[4];
    if version != VERSION {
        return Err(DecodeError::UnsupportedVersion(version));
    }

    let expected_header = read_u32(input, HEADER_FIELDS_LEN);
    let actual_header = crc32c::crc32c(&input[..HEADER_FIELDS_LEN]);
    if expected_header != actual_header {
        return Err(DecodeError::HeaderChecksumMismatch {
            expected: expected_header,
            actual: actual_header,
        });
    }

    let kind = match input[5] {
        1 => RecordKind::Put,
        2 => RecordKind::Delete,
        other => return Err(DecodeError::UnknownKind(other)),
    };

    let sequence = u64::from_le_bytes([
        input[6], input[7], input[8], input[9], input[10], input[11], input[12], input[13],
    ]);
    let key_len = read_u32(input, 14) as usize;
    let value_len = read_u32(input, 18) as usize;

    if key_len > MAX_KEY_LEN || value_len > MAX_VALUE_LEN {
        return Err(DecodeError::InvalidLengths);
    }
    if kind == RecordKind::Delete && value_len != 0 {
        return Err(DecodeError::InvalidLengths);
    }

    let payload_len = key_len
        .checked_add(value_len)
        .ok_or(DecodeError::InvalidLengths)?;
    let total_len = HEADER_LEN
        .checked_add(payload_len)
        .and_then(|n| n.checked_add(CHECKSUM_LEN))
        .ok_or(DecodeError::InvalidLengths)?;

    if input.len() < total_len {
        return Ok(None);
    }

    let checksum_offset = total_len - CHECKSUM_LEN;
    let expected = read_u32(input, checksum_offset);
    let actual = crc32c::crc32c(&input[..checksum_offset]);
    if expected != actual {
        return Err(DecodeError::ChecksumMismatch { expected, actual });
    }

    let key_start = HEADER_LEN;
    let key_end = key_start + key_len;
    let value_end = key_end + value_len;
    let key = input[key_start..key_end].to_vec();
    let value = match kind {
        RecordKind::Put => Some(input[key_end..value_end].to_vec()),
        RecordKind::Delete => None,
    };

    Ok(Some((
        Record {
            sequence,
            kind,
            key,
            value,
        },
        total_len,
    )))
}

/// Read a little-endian `u32` at `offset`. Callers have already verified that
/// `input` holds at least `offset + 4` bytes.
fn read_u32(input: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        input[offset],
        input[offset + 1],
        input[offset + 2],
        input[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_round_trips() {
        let original = Record::put(42, b"user:7".to_vec(), b"prateek".to_vec());
        let encoded = original.encode().unwrap();
        let (decoded, consumed) = decode(&encoded).unwrap().unwrap();
        assert_eq!(decoded, original);
        assert_eq!(consumed, encoded.len());
    }

    #[test]
    fn empty_put_value_is_not_a_delete() {
        let original = Record::put(7, b"empty".to_vec(), Vec::new());
        let encoded = original.encode().unwrap();
        let (decoded, _) = decode(&encoded).unwrap().unwrap();
        assert_eq!(decoded.kind, RecordKind::Put);
        assert_eq!(decoded.value, Some(Vec::new()));
    }

    #[test]
    fn delete_round_trips() {
        let original = Record::delete(43, b"user:7".to_vec());
        let encoded = original.encode().unwrap();
        let (decoded, consumed) = decode(&encoded).unwrap().unwrap();
        assert_eq!(decoded, original);
        assert_eq!(consumed, encoded.len());
    }

    #[test]
    fn every_proper_prefix_is_incomplete() {
        let encoded = Record::put(1, b"k".to_vec(), b"value".to_vec())
            .encode()
            .unwrap();

        for end in 0..encoded.len() {
            assert!(decode(&encoded[..end]).unwrap().is_none(), "prefix {end}");
        }
    }

    #[test]
    fn checksum_corruption_is_reported() {
        let mut encoded = Record::put(1, b"k".to_vec(), b"value".to_vec())
            .encode()
            .unwrap();
        encoded[HEADER_LEN] ^= 0x01;
        assert!(matches!(
            decode(&encoded),
            Err(DecodeError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn multiple_records_can_be_decoded_from_one_buffer() {
        let first = Record::put(1, b"a".to_vec(), b"one".to_vec())
            .encode()
            .unwrap();
        let second = Record::delete(2, b"b".to_vec()).encode().unwrap();
        let mut stream = first.clone();
        stream.extend_from_slice(&second);

        let (_, consumed_first) = decode(&stream).unwrap().unwrap();
        assert_eq!(consumed_first, first.len());
        let (decoded_second, consumed_second) = decode(&stream[consumed_first..]).unwrap().unwrap();
        assert_eq!(decoded_second, Record::delete(2, b"b".to_vec()));
        assert_eq!(consumed_second, second.len());
    }

    #[test]
    fn oversized_lengths_are_rejected_before_payload_allocation() {
        let mut encoded = Record::put(1, b"k".to_vec(), b"v".to_vec())
            .encode()
            .unwrap();
        encoded[14..18].copy_from_slice(&((MAX_KEY_LEN as u32) + 1).to_le_bytes());
        // Re-seal the header so the length check, not the header checksum, fires.
        let header_checksum = crc32c::crc32c(&encoded[..HEADER_FIELDS_LEN]);
        encoded[HEADER_FIELDS_LEN..HEADER_LEN].copy_from_slice(&header_checksum.to_le_bytes());
        assert_eq!(decode(&encoded), Err(DecodeError::InvalidLengths));
    }

    #[test]
    fn corrupted_length_field_is_corruption_not_a_torn_tail() {
        let mut encoded = Record::put(1, b"k".to_vec(), b"v".to_vec())
            .encode()
            .unwrap();
        // Inflate key_len so the record would appear to need far more bytes.
        encoded[14] ^= 0x40;
        assert!(matches!(
            decode(&encoded),
            Err(DecodeError::HeaderChecksumMismatch { .. })
        ));
    }

    #[test]
    fn every_byte_flip_is_detected() {
        let encoded = Record::put(9, b"key".to_vec(), b"value".to_vec())
            .encode()
            .unwrap();
        for index in 0..encoded.len() {
            let mut damaged = encoded.clone();
            damaged[index] ^= 0x01;
            assert!(
                !matches!(decode(&damaged), Ok(Some(_))),
                "flip at byte {index} was accepted"
            );
        }
    }

    #[test]
    fn short_garbage_is_bad_magic_not_incomplete() {
        assert_eq!(decode(b"X"), Err(DecodeError::BadMagic));
        assert_eq!(decode(b"STX"), Err(DecodeError::BadMagic));
        assert_eq!(decode(&[0, 0]), Err(DecodeError::BadMagic));
        assert_eq!(decode(b"ST"), Ok(None));
        assert_eq!(decode(b""), Ok(None));
    }

    #[test]
    fn unsupported_version_is_rejected() {
        let mut encoded = Record::put(1, b"k".to_vec(), b"v".to_vec())
            .encode()
            .unwrap();
        encoded[4] = 1;
        assert_eq!(decode(&encoded), Err(DecodeError::UnsupportedVersion(1)));
    }

    #[test]
    fn empty_key_and_value_round_trip() {
        let original = Record::put(3, Vec::new(), Vec::new());
        let encoded = original.encode().unwrap();
        let (decoded, consumed) = decode(&encoded).unwrap().unwrap();
        assert_eq!(decoded, original);
        assert_eq!(consumed, encoded.len());
    }

    #[test]
    fn oversized_key_is_rejected_on_encode() {
        let record = Record::put(1, vec![0u8; MAX_KEY_LEN + 1], Vec::new());
        assert!(matches!(
            record.encode(),
            Err(EncodeError::KeyTooLarge { .. })
        ));
    }
}
