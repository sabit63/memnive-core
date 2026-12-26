//! The error type shared by every operation.

use std::fmt;

/// The result of a core operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a value was rejected before it reached the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidReason {
    /// An empty value where at least one scalar is required.
    Empty,
    /// More scalars or bytes than the field allows.
    TooLong,
    /// A NUL character (U+0000) inside text.
    ContainsNul,
    /// A number outside the allowed range.
    OutOfRange,
    /// A value that names a record of the wrong kind or an existing ID.
    Reserved,
    /// A value whose shape is wrong (length, encoding, non-finite float).
    Malformed,
    /// A value that names a record the database does not know.
    Unknown,
}

/// One rejected field of an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid {
    /// The field name as written in the input type (for example `body`).
    pub field: &'static str,
    /// Why the value was rejected.
    pub reason: InvalidReason,
}

impl Invalid {
    /// Pairs a field name with the reason it was rejected.
    #[must_use]
    pub const fn new(field: &'static str, reason: InvalidReason) -> Self {
        Self { field, reason }
    }
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.reason {
            InvalidReason::Empty => "empty value",
            InvalidReason::TooLong => "value is too long",
            InvalidReason::ContainsNul => "contains a NUL character",
            InvalidReason::OutOfRange => "value is out of range",
            InvalidReason::Reserved => "reserved value",
            InvalidReason::Malformed => "malformed value",
            InvalidReason::Unknown => "unknown value",
        };
        write!(f, "invalid {}: {reason}", self.field)
    }
}

impl std::error::Error for Invalid {}

/// A failure reported by the SQLite database.
#[derive(Debug)]
pub struct SqliteError(rusqlite::Error);

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SqliteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.0)
    }
}

impl SqliteError {
    pub(crate) fn code(&self) -> Option<rusqlite::ErrorCode> {
        self.0.sqlite_error_code()
    }

    #[cfg(test)]
    pub(crate) fn extended_code(&self) -> Option<i32> {
        self.0.sqlite_extended_error_code()
    }
}

/// Every failure a core operation can report.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Another process holds the lock file of this database.
    InUse,
    /// The database path is a symbolic link.
    SymbolicLink,
    /// A `-wal` or `-shm` file sits beside a missing or empty database.
    StaleWal,
    /// The file is not a core database (`application_id` differs).
    NotCoreDatabase,
    /// The database has older schema or lexical rules, or different DDL.
    SchemaMismatch,
    /// The database's schema or lexical rules are newer than this build's.
    NewerDatabase,
    /// The linked SQLite lacks a required capability.
    SqliteUnsupported(&'static str),
    /// The cancel flag stopped the operation. Committed writes remain.
    Cancelled,
    /// A Scope ID that the database does not know.
    UnknownScope,
    /// A duplicate name or alias, or a project path already in use.
    ScopeConflict,
    /// A field of the input is out of range.
    Invalid(Invalid),
    /// The dedupe key exists in the Scope with different content.
    Conflict,
    /// The cursor is malformed or belongs to other conditions.
    InvalidCursor,
    /// The database was restored after the cursor was issued; start over.
    CursorExpired,
    /// A continuation supplied an incompatible `known_at`. Repeat the first page's
    /// request. For `recent_conversations`, the resolved `known_at` also works.
    KnownAtMismatch,
    /// The vector target was registered with other dimensions or chunk size.
    VectorTargetMismatch,
    /// The destination of a backup already exists.
    DestinationExists,
    /// The Japanese morphological analyzer failed; carries its message.
    Analysis(String),
    /// A file-system failure.
    Io(std::io::Error),
    /// A SQLite failure.
    Sqlite(SqliteError),
    /// The database violates an invariant the core maintains.
    Corrupt(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("the database is in use by another process"),
            Self::SymbolicLink => f.write_str("the database path is a symbolic link"),
            Self::StaleWal => f.write_str("a stale WAL sits beside a missing or empty database"),
            Self::NotCoreDatabase => f.write_str("the file is not a core database"),
            Self::SchemaMismatch => {
                f.write_str("the database has a different schema than this build")
            }
            Self::NewerDatabase => {
                f.write_str("the database was made by a newer core than this build")
            }
            Self::SqliteUnsupported(what) => write!(f, "SQLite lacks {what}"),
            Self::Cancelled => f.write_str("the operation was cancelled"),
            Self::UnknownScope => f.write_str("unknown Scope"),
            Self::ScopeConflict => f.write_str("the Scope conflicts with an existing Scope"),
            Self::Invalid(invalid) => invalid.fmt(f),
            Self::Conflict => f.write_str("the dedupe key was reused with different content"),
            Self::InvalidCursor => f.write_str("invalid cursor"),
            Self::CursorExpired => f.write_str("the cursor expired; start over"),
            Self::KnownAtMismatch => f.write_str("known_at differs from the first page"),
            Self::VectorTargetMismatch => {
                f.write_str("the vector target was registered with other parameters")
            }
            Self::DestinationExists => f.write_str("the destination already exists"),
            Self::Analysis(message) => write!(f, "morphological analysis failed: {message}"),
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Sqlite(error) => write!(f, "SQLite error: {error}"),
            Self::Corrupt(what) => write!(f, "corrupt database: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(SqliteError(error))
    }
}

impl From<Invalid> for Error {
    fn from(invalid: Invalid) -> Self {
        Self::Invalid(invalid)
    }
}

impl Error {
    /// Whether SQLite stopped the statement because the progress handler asked.
    pub(crate) fn is_interrupt(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(error) if error.code() == Some(rusqlite::ErrorCode::OperationInterrupted)
        )
    }

    /// Whether SQLite could not write because the disk or the page limit is full.
    pub(crate) fn is_disk_full(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(error) if error.code() == Some(rusqlite::ErrorCode::DiskFull)
        )
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::io;

    use super::{Error, Invalid, InvalidReason};

    #[test]
    fn invalid_is_an_error_without_a_duplicate_source() {
        let invalid = Invalid::new("body", InvalidReason::Empty);
        let _: &dyn std::error::Error = &invalid;
        let error = Error::from(invalid);
        assert_eq!(error.to_string(), invalid.to_string());
        assert!(error.source().is_none());
    }

    #[test]
    fn sqlite_error_exposes_the_conversion_cause() {
        let cause = io::Error::new(io::ErrorKind::InvalidData, "invalid stored value");
        let error = Error::from(rusqlite::Error::ToSqlConversionFailure(Box::new(cause)));

        let cause = error
            .source()
            .and_then(std::error::Error::source)
            .and_then(|cause| cause.downcast_ref::<io::Error>());
        assert_eq!(cause.map(io::Error::kind), Some(io::ErrorKind::InvalidData));
    }
}
