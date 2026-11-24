//! Write-ahead log files: append, sequential replay, and tail repair.
//!
//! # When is a write successful?
//!
//! [`WalWriter::append`] returns `Ok` only after the encoded record was handed to
//! the operating system in a single `write` call (there is no user-space buffer)
//! and, under [`SyncPolicy::Always`], after `fdatasync` returned successfully.
//! Under [`SyncPolicy::Never`] the record is in the OS page cache: it survives a
//! process crash but not necessarily power loss.
//!
//! If a write or sync fails the writer is *poisoned* and refuses all further
//! appends. After a failed `fsync` the kernel may have dropped dirty pages, so a
//! retry that "succeeds" proves nothing. The only safe continuation is to reopen
//! the log and let recovery decide what is on disk.
//!
//! # Recovery policy
//!
//! [`replay`] reads records sequentially and distinguishes three outcomes:
//!
//! * a clean end of file;
//! * a *torn tail*: an incomplete final record (or trailing zero bytes), allowed
//!   only in the last WAL file, reported with the length of the valid prefix so
//!   the caller can truncate;
//! * *corruption*: anything else, including an incomplete record in a non-final
//!   file, a checksum failure anywhere, or sequence numbers that do not strictly
//!   increase. Corruption is never skipped.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::fsutil::{parent_dir, sync_dir};
use crate::options::SyncPolicy;
use crate::record::{decode, DecodeError, Record};

/// Minimal file interface needed by [`WalWriter`]; abstracted so tests can inject
/// write and sync failures.
pub trait LogFile {
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()>;
    fn sync_data(&mut self) -> io::Result<()>;
}

impl LogFile for File {
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        Write::write_all(self, buf)
    }

    fn sync_data(&mut self) -> io::Result<()> {
        File::sync_data(self)
    }
}

/// Append-only WAL writer.
#[derive(Debug)]
pub struct WalWriter<F: LogFile = File> {
    file: F,
    policy: SyncPolicy,
    len: u64,
    poisoned: bool,
}

impl<F: LogFile> WalWriter<F> {
    /// Wrap an already-positioned log file that currently holds `len` valid bytes.
    pub fn from_parts(file: F, policy: SyncPolicy, len: u64) -> Self {
        Self {
            file,
            policy,
            len,
            poisoned: false,
        }
    }

    /// Append one record. See the module docs for what `Ok` guarantees.
    pub fn append(&mut self, record: &Record) -> Result<()> {
        if self.poisoned {
            return Err(Error::WalPoisoned);
        }
        // Encoding failures (e.g. oversized key) leave the log untouched, so they
        // do not poison the writer.
        let bytes = record.encode()?;

        if let Err(err) = self.file.write_all(&bytes) {
            self.poisoned = true;
            return Err(Error::Io {
                context: "appending to WAL",
                source: err,
            });
        }
        self.len += bytes.len() as u64;

        if self.policy == SyncPolicy::Always {
            self.sync_inner()?;
        }
        Ok(())
    }

    /// Force everything appended so far to stable storage, regardless of policy.
    pub fn sync(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(Error::WalPoisoned);
        }
        self.sync_inner()
    }

    /// Bytes currently in the log (valid prefix plus appended records).
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// True once a write or sync has failed.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    fn sync_inner(&mut self) -> Result<()> {
        self.file.sync_data().map_err(|err| {
            self.poisoned = true;
            Error::Io {
                context: "syncing WAL",
                source: err,
            }
        })
    }
}

impl WalWriter<File> {
    /// Create a new, empty WAL. Fails if the file already exists. The parent
    /// directory is synced so the new file's name survives a crash (Unix only).
    pub fn create(path: &Path, policy: SyncPolicy) -> Result<Self> {
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path)
            .map_err(Error::io("creating WAL file"))?;
        file.sync_all().map_err(Error::io("syncing new WAL file"))?;
        sync_dir(parent_dir(path)).map_err(Error::io("syncing WAL directory"))?;
        Ok(Self::from_parts(file, policy, 0))
    }

    /// Open an existing WAL for appending after the last byte. Callers must have
    /// run [`replay`] (and [`truncate_to`] for a torn tail) first.
    pub fn open_append(path: &Path, policy: SyncPolicy) -> Result<Self> {
        let file = OpenOptions::new()
            .append(true)
            .open(path)
            .map_err(Error::io("opening WAL for append"))?;
        let len = file
            .metadata()
            .map_err(Error::io("reading WAL length"))?
            .len();
        Ok(Self::from_parts(file, policy, len))
    }
}

/// How a replayed WAL ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalTail {
    /// The file ended exactly on a record boundary.
    Clean,
    /// The file ended with an incomplete record or trailing zero bytes.
    Torn { discarded_bytes: u64 },
}

/// Result of replaying one WAL file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalReplay {
    pub records: Vec<Record>,
    /// Length of the valid prefix; truncate the file here to drop a torn tail.
    pub valid_len: u64,
    pub tail: WalTail,
    /// Sequence number of the last record in this file, if any.
    pub last_sequence: Option<u64>,
}

/// Read every record of the WAL at `path`.
///
/// * `after_sequence`: the last sequence seen in earlier files; every record must
///   exceed it and its predecessor.
/// * `allow_torn_tail`: true only for the final WAL file. When false, an
///   incomplete record is corruption.
///
/// The file is not modified. The whole file is read into memory, which is
/// acceptable while the WAL is bounded by the MemTable limit.
pub fn replay(
    path: &Path,
    after_sequence: Option<u64>,
    allow_torn_tail: bool,
) -> Result<WalReplay> {
    let data = fs::read(path).map_err(Error::io("reading WAL"))?;
    let mut records = Vec::new();
    let mut pos = 0usize;
    let mut last_sequence = after_sequence;
    let mut file_last = None;

    let tail = loop {
        let rest = &data[pos..];
        if rest.is_empty() {
            break WalTail::Clean;
        }
        match decode(rest) {
            Ok(Some((record, used))) => {
                if record.sequence == u64::MAX
                    || last_sequence.is_some_and(|last| record.sequence <= last)
                {
                    return Err(Error::corruption(
                        path,
                        pos as u64,
                        format!(
                            "sequence {} does not strictly increase (previous {:?})",
                            record.sequence, last_sequence
                        ),
                    ));
                }
                last_sequence = Some(record.sequence);
                file_last = Some(record.sequence);
                records.push(record);
                pos += used;
            }
            Ok(None) => {
                break torn_or_corrupt(path, pos, rest.len(), allow_torn_tail, "incomplete record")?
            }
            // A crash can leave a zero-filled tail (file length extended, data
            // not written). Treat all-zero remainders as torn, nothing else.
            Err(DecodeError::BadMagic) if rest.iter().all(|&b| b == 0) => {
                break torn_or_corrupt(path, pos, rest.len(), allow_torn_tail, "zero-filled tail")?
            }
            Err(err) => return Err(Error::corruption(path, pos as u64, err.to_string())),
        }
    };

    Ok(WalReplay {
        records,
        valid_len: pos as u64,
        tail,
        last_sequence: file_last,
    })
}

fn torn_or_corrupt(
    path: &Path,
    pos: usize,
    remaining: usize,
    allow_torn_tail: bool,
    what: &str,
) -> Result<WalTail> {
    if allow_torn_tail {
        Ok(WalTail::Torn {
            discarded_bytes: remaining as u64,
        })
    } else {
        Err(Error::corruption(
            path,
            pos as u64,
            format!("{what} in a WAL file that is not the last one"),
        ))
    }
}

/// Cut the WAL at `len` bytes and sync, discarding a torn tail.
pub fn truncate_to(path: &Path, len: u64) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(Error::io("opening WAL for truncation"))?;
    file.set_len(len).map_err(Error::io("truncating WAL"))?;
    file.sync_all()
        .map_err(Error::io("syncing truncated WAL"))?;
    Ok(())
}

/// Path of WAL number `number` inside `dir`: `000001.wal`.
pub fn wal_path(dir: &Path, number: u64) -> PathBuf {
    dir.join(format!("{number:06}.wal"))
}

/// All WAL files in `dir`, ordered by number.
pub fn list_wal_files(dir: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).map_err(Error::io("listing database directory"))? {
        let entry = entry.map_err(Error::io("reading directory entry"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name.strip_suffix(".wal") else {
            continue;
        };
        if stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(number) = stem.parse::<u64>() {
            found.push((number, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    fn sample_records() -> Vec<Record> {
        vec![
            Record::put(1, b"alpha".to_vec(), b"one".to_vec()),
            Record::delete(2, b"alpha".to_vec()),
            Record::put(3, Vec::new(), Vec::new()),
            Record::put(4, b"beta".to_vec(), vec![7u8; 300]),
        ]
    }

    fn write_log(path: &Path, records: &[Record]) {
        let mut writer = WalWriter::create(path, SyncPolicy::Always).unwrap();
        for record in records {
            writer.append(record).unwrap();
        }
    }

    #[test]
    fn append_then_replay_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        let records = sample_records();
        write_log(&path, &records);

        let replay = replay(&path, None, true).unwrap();
        assert_eq!(replay.records, records);
        assert_eq!(replay.tail, WalTail::Clean);
        assert_eq!(replay.last_sequence, Some(4));
        assert_eq!(replay.valid_len, fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn create_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        write_log(&path, &sample_records());
        assert!(WalWriter::create(&path, SyncPolicy::Always).is_err());
    }

    #[test]
    fn empty_file_is_clean() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        WalWriter::create(&path, SyncPolicy::Never).unwrap();
        let replay = replay(&path, None, true).unwrap();
        assert!(replay.records.is_empty());
        assert_eq!(replay.tail, WalTail::Clean);
        assert_eq!(replay.last_sequence, None);
    }

    #[test]
    fn truncation_at_every_offset_of_last_record_is_a_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        let records = sample_records();
        write_log(&path, &records);
        let full = fs::read(&path).unwrap();
        let last_start = full.len() - records[3].encode().unwrap().len();

        for cut in last_start..full.len() {
            let torn = dir.path().join(format!("torn-{cut}.wal"));
            fs::write(&torn, &full[..cut]).unwrap();
            let replay = replay(&torn, None, true).unwrap();
            assert_eq!(replay.records, records[..3], "cut at {cut}");
            assert_eq!(replay.valid_len, last_start as u64);
            assert_eq!(
                replay.tail,
                if cut == last_start {
                    WalTail::Clean
                } else {
                    WalTail::Torn {
                        discarded_bytes: (cut - last_start) as u64,
                    }
                }
            );
        }
    }

    #[test]
    fn torn_tail_in_non_final_file_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        write_log(&path, &sample_records());
        let full = fs::read(&path).unwrap();
        fs::write(&path, &full[..full.len() - 3]).unwrap();
        let err = replay(&path, None, false).unwrap_err();
        assert!(err.is_corruption(), "{err}");
    }

    #[test]
    fn zero_filled_tail_is_torn() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        let records = sample_records();
        write_log(&path, &records);
        let valid = fs::metadata(&path).unwrap().len();
        let mut data = fs::read(&path).unwrap();
        data.extend_from_slice(&[0u8; 37]);
        fs::write(&path, data).unwrap();

        let replay = replay(&path, None, true).unwrap();
        assert_eq!(replay.records, records);
        assert_eq!(replay.valid_len, valid);
        assert_eq!(
            replay.tail,
            WalTail::Torn {
                discarded_bytes: 37
            }
        );
    }

    #[test]
    fn nonzero_garbage_tail_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        write_log(&path, &sample_records());
        let mut data = fs::read(&path).unwrap();
        data.extend_from_slice(b"garbage-bytes");
        fs::write(&path, data).unwrap();
        assert!(replay(&path, None, true).unwrap_err().is_corruption());
    }

    #[test]
    fn every_byte_flip_in_a_middle_record_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        let records = sample_records();
        write_log(&path, &records);
        let full = fs::read(&path).unwrap();
        let first_len = records[0].encode().unwrap().len();
        let second_len = records[1].encode().unwrap().len();

        for index in first_len..first_len + second_len {
            let mut damaged = full.clone();
            damaged[index] ^= 0x01;
            let bad = dir.path().join(format!("flip-{index}.wal"));
            fs::write(&bad, damaged).unwrap();
            let err = replay(&bad, None, true).unwrap_err();
            assert!(err.is_corruption(), "flip at {index}: {err}");
        }
    }

    #[test]
    fn non_increasing_sequence_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        write_log(
            &path,
            &[
                Record::put(5, b"a".to_vec(), b"1".to_vec()),
                Record::put(5, b"b".to_vec(), b"2".to_vec()),
            ],
        );
        assert!(replay(&path, None, true).unwrap_err().is_corruption());

        let path2 = wal_path(dir.path(), 2);
        write_log(&path2, &[Record::put(3, b"a".to_vec(), b"1".to_vec())]);
        assert!(replay(&path2, Some(3), true).unwrap_err().is_corruption());
    }

    #[test]
    fn truncate_to_removes_torn_tail_and_append_continues() {
        let dir = tempfile::tempdir().unwrap();
        let path = wal_path(dir.path(), 1);
        let records = sample_records();
        write_log(&path, &records);
        let full = fs::read(&path).unwrap();
        fs::write(&path, &full[..full.len() - 5]).unwrap();

        let first = replay(&path, None, true).unwrap();
        assert!(matches!(first.tail, WalTail::Torn { .. }));
        truncate_to(&path, first.valid_len).unwrap();

        let mut writer = WalWriter::open_append(&path, SyncPolicy::Always).unwrap();
        assert_eq!(writer.len(), first.valid_len);
        let extra = Record::put(10, b"after".to_vec(), b"restart".to_vec());
        writer.append(&extra).unwrap();

        let second = replay(&path, None, true).unwrap();
        assert_eq!(second.tail, WalTail::Clean);
        let mut expected = records[..3].to_vec();
        expected.push(extra);
        assert_eq!(second.records, expected);
    }

    #[test]
    fn list_wal_files_is_numeric_and_ignores_other_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["000002.wal", "000010.wal", "000001.wal", "x.wal", "7.txt"] {
            fs::write(dir.path().join(name), b"").unwrap();
        }
        let numbers: Vec<u64> = list_wal_files(dir.path())
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(numbers, vec![1, 2, 10]);
    }

    /// A log file whose failures and syncs are scripted.
    struct FakeLog {
        syncs: Rc<Cell<u32>>,
        fail_write: bool,
        fail_sync: bool,
    }

    impl LogFile for FakeLog {
        fn write_all(&mut self, _buf: &[u8]) -> io::Result<()> {
            if self.fail_write {
                Err(io::Error::other("injected write failure"))
            } else {
                Ok(())
            }
        }

        fn sync_data(&mut self) -> io::Result<()> {
            self.syncs.set(self.syncs.get() + 1);
            if self.fail_sync {
                Err(io::Error::other("injected sync failure"))
            } else {
                Ok(())
            }
        }
    }

    fn fake(
        policy: SyncPolicy,
        fail_write: bool,
        fail_sync: bool,
    ) -> (WalWriter<FakeLog>, Rc<Cell<u32>>) {
        let syncs = Rc::new(Cell::new(0));
        let log = FakeLog {
            syncs: Rc::clone(&syncs),
            fail_write,
            fail_sync,
        };
        (WalWriter::from_parts(log, policy, 0), syncs)
    }

    #[test]
    fn always_policy_syncs_every_append_and_never_does_not() {
        let record = Record::put(1, b"k".to_vec(), b"v".to_vec());

        let (mut always, syncs) = fake(SyncPolicy::Always, false, false);
        always.append(&record).unwrap();
        always.append(&record).unwrap();
        assert_eq!(syncs.get(), 2);

        let (mut never, syncs) = fake(SyncPolicy::Never, false, false);
        never.append(&record).unwrap();
        assert_eq!(syncs.get(), 0);
        never.sync().unwrap();
        assert_eq!(syncs.get(), 1);
    }

    #[test]
    fn failed_sync_poisons_the_writer() {
        let record = Record::put(1, b"k".to_vec(), b"v".to_vec());
        let (mut writer, syncs) = fake(SyncPolicy::Always, false, true);
        assert!(matches!(writer.append(&record), Err(Error::Io { .. })));
        assert!(writer.is_poisoned());
        assert!(matches!(writer.append(&record), Err(Error::WalPoisoned)));
        assert!(matches!(writer.sync(), Err(Error::WalPoisoned)));
        assert_eq!(syncs.get(), 1, "fsync must not be retried");
    }

    #[test]
    fn failed_write_poisons_the_writer() {
        let record = Record::put(1, b"k".to_vec(), b"v".to_vec());
        let (mut writer, _) = fake(SyncPolicy::Never, true, false);
        assert!(matches!(writer.append(&record), Err(Error::Io { .. })));
        assert!(matches!(writer.append(&record), Err(Error::WalPoisoned)));
        assert_eq!(writer.len(), 0);
    }

    #[test]
    fn encoding_error_does_not_poison_the_writer() {
        let (mut writer, _) = fake(SyncPolicy::Never, false, false);
        let bad = Record {
            sequence: 1,
            kind: crate::record::RecordKind::Put,
            key: b"k".to_vec(),
            value: None,
        };
        assert!(matches!(writer.append(&bad), Err(Error::Serialization(_))));
        assert!(!writer.is_poisoned());
        writer
            .append(&Record::put(1, b"k".to_vec(), b"v".to_vec()))
            .unwrap();
    }
}
