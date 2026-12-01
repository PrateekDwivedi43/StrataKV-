//! Database-wide error type.

use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::record::EncodeError;

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong in StrataKV.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// An operating-system I/O call failed.
    Io {
        /// What the engine was doing, e.g. "appending to WAL".
        context: &'static str,
        source: io::Error,
    },
    /// Persistent data is invalid: bad checksum, malformed record, out-of-order
    /// sequence numbers, or an incomplete record somewhere other than the tail of
    /// the final WAL. The database refuses to open rather than guess.
    Corruption {
        file: PathBuf,
        /// Byte offset of the offending record within `file`.
        offset: u64,
        detail: String,
    },
    /// The supplied options or path are unusable.
    InvalidConfig(String),
    /// A record could not be serialized (for example, the key is too large).
    Serialization(EncodeError),
    /// Another process or handle already holds the database directory lock.
    Locked(PathBuf),
    /// A caller-supplied value violates an API contract (for example, SSTable
    /// entries added out of order).
    InvalidArgument(String),
    /// A WAL write/sync or a manifest publish failed. The on-disk state of the
    /// last operation is unknown, so the database refuses further writes until it
    /// is reopened and recovered.
    WalPoisoned,
    /// The write itself was committed to the WAL (and is applied in memory), but
    /// the automatic MemTable flush that followed it failed. The database stays
    /// consistent and will retry the flush on a later write or `flush()` call.
    FlushFailed(Box<Error>),
    /// The write or flush that triggered an automatic compaction was committed,
    /// but the compaction failed. No data is lost. After a corruption error,
    /// automatic compaction stays off until the database is reopened.
    CompactionFailed(Box<Error>),
    /// Work was abandoned because the database is being closed.
    ShuttingDown,
    /// The 64-bit sequence space is exhausted.
    SequenceExhausted,
    /// A thread panicked while holding an internal lock.
    LockPoisoned,
}

impl Error {
    /// Build a `map_err` adapter that attaches `context` to an `io::Error`.
    pub(crate) fn io(context: &'static str) -> impl FnOnce(io::Error) -> Error {
        move |source| Error::Io { context, source }
    }

    pub(crate) fn corruption(
        file: impl Into<PathBuf>,
        offset: u64,
        detail: impl Into<String>,
    ) -> Error {
        Error::Corruption {
            file: file.into(),
            offset,
            detail: detail.into(),
        }
    }

    /// True if this error means stored data is damaged.
    pub fn is_corruption(&self) -> bool {
        matches!(self, Error::Corruption { .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { context, source } => write!(f, "I/O error while {context}: {source}"),
            Error::Corruption {
                file,
                offset,
                detail,
            } => write!(
                f,
                "corruption in {} at offset {offset}: {detail}",
                file.display()
            ),
            Error::InvalidConfig(msg) => write!(f, "invalid configuration: {msg}"),
            Error::Serialization(err) => write!(f, "serialization error: {err}"),
            Error::Locked(path) => write!(
                f,
                "database directory {} is locked by another handle",
                path.display()
            ),
            Error::InvalidArgument(msg) => write!(f, "invalid argument: {msg}"),
            Error::WalPoisoned => write!(
                f,
                "a WAL or manifest operation failed earlier; reopen the database to recover before writing again"
            ),
            Error::FlushFailed(cause) => write!(
                f,
                "write committed, but the automatic flush failed: {cause}"
            ),
            Error::CompactionFailed(cause) => write!(
                f,
                "operation committed, but the automatic compaction failed: {cause}"
            ),
            Error::ShuttingDown => write!(f, "the database is shutting down"),
            Error::SequenceExhausted => write!(f, "sequence number space exhausted"),
            Error::LockPoisoned => write!(f, "internal lock poisoned by a panicking thread"),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Serialization(err) => Some(err),
            Error::FlushFailed(cause) | Error::CompactionFailed(cause) => Some(cause.as_ref()),
            _ => None,
        }
    }
}

impl From<EncodeError> for Error {
    fn from(err: EncodeError) -> Self {
        Error::Serialization(err)
    }
}
