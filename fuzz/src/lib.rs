//! Shared helpers for the fuzz targets.
//!
//! Every on-disk format is checksummed, so random changes are almost always
//! rejected before the parser looks at them. Each target takes its first input
//! byte as a mode: even runs the bytes as they are, odd first rewrites the magic
//! numbers and checksums ("reseals") so that the fields behind them are explored.

use std::path::PathBuf;

/// Split off the mode byte: `(reseal, rest)`.
pub fn mode(data: &[u8]) -> Option<(bool, Vec<u8>)> {
    let (first, rest) = data.split_first()?;
    Some((first % 2 == 1, rest.to_vec()))
}

fn put_crc(data: &mut [u8], start: usize, end: usize) {
    let crc = crc32c::crc32c(&data[start..end]);
    data[end..end + 4].copy_from_slice(&crc.to_le_bytes());
}

fn u32_at(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize)
}

fn u64_at(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(8)?)?;
    usize::try_from(u64::from_le_bytes(bytes.try_into().ok()?)).ok()
}

/// A structure ending in the CRC32C of everything before it, starting `magic`.
pub fn reseal_trailing(data: &mut [u8], magic: &[u8; 4]) {
    if data.len() >= 8 {
        data[..4].copy_from_slice(magic);
        let end = data.len() - 4;
        put_crc(data, 0, end);
    }
}

/// Make each record of a log carry valid checksums.
pub fn reseal_log(data: &mut [u8]) {
    let mut at = 0;
    while data.len() - at >= 26 {
        data[at..at + 5].copy_from_slice(b"STKV\x02");
        put_crc(data, at, at + 22);
        let (Some(key), Some(value)) = (u32_at(data, at + 14), u32_at(data, at + 18)) else {
            return;
        };
        let Some(end) = key
            .checked_add(value)
            .and_then(|n| n.checked_add(at + 26))
            .filter(|&end| end.checked_add(4).is_some_and(|e| e <= data.len()))
        else {
            return;
        };
        put_crc(data, at, end);
        at = end + 4;
    }
}

/// Make the checksums of a table consistent, as far as its offsets allow.
pub fn reseal_table(data: &mut [u8]) {
    let length = data.len();
    if length < 12 + 36 {
        return;
    }
    data[..4].copy_from_slice(b"STKT");
    put_crc(data, 0, 8);
    let version = data[4];
    let footer_len = if version == 1 { 36 } else { 48 };
    if length < 12 + footer_len {
        return;
    }
    let footer = length - footer_len;
    data[length - 8..length - 4].copy_from_slice(b"STKF");
    let mut at = footer;
    let region = |data: &[u8], at: usize| Some((u64_at(data, at)?, u32_at(data, at + 8)?));
    let filter = if footer_len == 48 {
        let found = region(data, at);
        at += 12;
        found
    } else {
        None
    };
    let meta = region(data, at);
    let index = region(data, at + 12);
    let inside = |(offset, len): (usize, usize)| {
        (len >= 4 && offset.checked_add(len).is_some_and(|end| end <= footer)).then_some((offset, len))
    };
    for (offset, len) in [filter, meta].into_iter().flatten().filter_map(inside) {
        put_crc(data, offset, offset + len - 4);
    }
    if let Some((offset, len)) = index.and_then(inside) {
        let count = u32_at(data, offset).unwrap_or(0).min(10_000);
        let mut cursor = offset + 4;
        for _ in 0..count {
            let Some(key) = u32_at(data, cursor) else { break };
            let Some(entry) = cursor.checked_add(4).and_then(|c| c.checked_add(key)) else {
                break;
            };
            let Some(block) = region(data, entry).and_then(inside) else {
                break;
            };
            put_crc(data, block.0, block.0 + block.1 - 4);
            cursor = entry + 12;
        }
        put_crc(data, offset, offset + len - 4);
    }
    put_crc(data, footer, length - 4);
}

/// A scratch directory in memory, so that fuzzing does not wear out a disk.
pub fn scratch() -> (tempfile::TempDir, PathBuf) {
    let base = if std::path::Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    let dir = tempfile::Builder::new()
        .prefix("strata-fuzz-")
        .tempdir_in(base)
        .expect("create a scratch directory");
    let path = dir.path().to_path_buf();
    (dir, path)
}
