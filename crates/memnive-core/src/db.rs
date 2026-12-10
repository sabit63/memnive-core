//! The open database: its connections and the entrances every operation uses.
//!
//! Operations never touch a connection directly. They call [`Core::read`] or
//! [`Core::write`], which own the transaction, the cancel flag, the write
//! clock, the re-read after a deletion and the WAL truncation.

mod backup;
mod open;
mod sweeper;

use crate::cancel::{CANCEL_POLL, Cancel};
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::ScopeId;
use crate::search::QueryVectorCache;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use std::cell::Cell;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long a connection waits for a lock held by another connection.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite virtual-machine steps between two looks at the cancel flag.
const CANCEL_CHECK_STEPS: i32 = 1_000;

/// The number of read-only connections.
const READERS: usize = 2;

#[cfg(test)]
type BeforeVectorWrite = Box<dyn FnOnce(&Core) + Send>;

/// An open core database.
///
/// One process opens a database at a time. The value can be shared between
/// threads: writes run one at a time, reads run in parallel on two
/// connections.
pub struct Core {
    db: Arc<Database>,
    sweeper: sweeper::Sweeper,
    #[cfg(test)]
    before_vector_write: Mutex<Option<BeforeVectorWrite>>,
}

struct Database {
    path: PathBuf,
    record_clock: fn() -> i64,
    vector_save: Mutex<()>,
    query_vector_cache: Mutex<QueryVectorCache>,
    writer: Connections,
    waiting_writers: AtomicUsize,
    readers: Connections,
    /// Odd while a deleting transaction commits; advanced twice per deletion.
    delete_seq: AtomicU64,
    /// Whether a deletion still waits for `wal_checkpoint(TRUNCATE)`.
    truncate_pending: AtomicBool,
    /// Held until the connections above are closed.
    _lock: open::LockFile,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("path", &self.db.path)
            .finish_non_exhaustive()
    }
}

/// One SQLite connection and the slot its progress handler watches.
struct Conn {
    db: Connection,
    cancel: Arc<Mutex<Option<Cancel>>>,
}

impl Conn {
    fn open(path: &Path, flags: OpenFlags) -> Result<Self> {
        let mut db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        // A query plan must not depend on the values bound to it. Without
        // this, the bundled SQLite (built with STAT4) prepares a statement
        // again whenever a new value is bound to a range condition, and FTS5
        // binds one for every word of every row it deletes.
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
        let cancel = Arc::new(Mutex::new(None::<Cancel>));
        let slot = Arc::clone(&cancel);
        db.progress_handler(
            CANCEL_CHECK_STEPS,
            Some(move || lock(&slot).as_ref().is_some_and(Cancel::is_cancelled)),
        )?;
        Ok(Self { db, cancel })
    }

    fn writer(path: &Path) -> Result<Self> {
        let conn = Self::open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.db.pragma_update(None, "foreign_keys", true)?;
        conn.db.pragma_update(None, "secure_delete", true)?;
        conn.db.pragma_update(None, "synchronous", "FULL")?;
        Ok(conn)
    }

    fn reader(path: &Path) -> Result<Self> {
        Self::open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    }

    /// Lets the progress handler stop statements once `cancel` is raised.
    fn arm(&self, cancel: &Cancel) {
        *lock(&self.cancel) = Some(cancel.clone());
    }

    /// Stops the progress handler from interrupting statements.
    fn disarm(&self) {
        *lock(&self.cancel) = None;
    }

    /// Leaves no transaction behind, whatever the last operation did.
    fn settle(&self) {
        self.disarm();
        if !self.db.is_autocommit() {
            let _ = self.db.execute_batch("ROLLBACK");
        }
    }
}

/// A read-only view inside one read transaction.
///
/// Dereferences to the connection. The closure given to [`Core::read`] may
/// run more than once, so it must not keep results outside itself.
pub(crate) struct Reader<'a> {
    db: &'a Connection,
    cancel: &'a Cancel,
}

impl Deref for Reader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.db
    }
}

impl Reader<'_> {
    /// Stops with [`Error::Cancelled`] once the cancel flag is raised. Call
    /// it inside loops over candidates.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] if the flag was raised.
    pub(crate) fn check(&self) -> Result<()> {
        self.cancel.check()
    }
}

/// A read-write view inside one write transaction.
///
/// Dereferences to the connection.
pub(crate) struct Writer<'a> {
    db: &'a Connection,
    cancel: &'a Cancel,
    record_clock: fn() -> i64,
    last_write_at: i64,
    now: Cell<Option<i64>>,
    deleted: Cell<bool>,
}

impl Deref for Writer<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.db
    }
}

impl Writer<'_> {
    pub(crate) fn reader(&self) -> Reader<'_> {
        Reader {
            db: self.db,
            cancel: self.cancel,
        }
    }
    /// The time of this write in UTC Unix milliseconds.
    ///
    /// Every record written by one transaction carries the same time. It is
    /// later than every earlier write, even if the system clock went back,
    /// and becomes the database's `last_write_at` when the transaction
    /// commits. Call it only for a time that is stored.
    pub(crate) fn now(&self) -> i64 {
        if let Some(now) = self.now.get() {
            return now;
        }
        let now = (self.record_clock)().max(self.last_write_at.saturating_add(1));
        self.now.set(Some(now));
        now
    }

    /// Declares that this transaction deletes or hides records.
    ///
    /// Requests WAL truncation after the commit. A foreground write also
    /// causes overlapping reads to repeat.
    pub(crate) fn mark_deleted(&self) {
        self.deleted.set(true);
    }

    /// Stops with [`Error::Cancelled`] once the cancel flag is raised. Call
    /// it inside loops over inputs.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] if the flag was raised.
    pub(crate) fn check(&self) -> Result<()> {
        self.cancel.check()
    }
}

/// The time of the last write and the current restore ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CoreState {
    /// The time of the last write that stored a time.
    pub(crate) last_write_at: i64,
    /// A random ID assigned when the database is created or restored.
    pub(crate) restore_id: [u8; 16],
}

/// Reads the single `core_state` row.
///
/// # Errors
/// Returns an error if SQLite fails.
pub(crate) fn core_state(db: &Connection) -> Result<CoreState> {
    Ok(db
        .prepare_cached("SELECT last_write_at, restore_id FROM core_state WHERE id = 1")?
        .query_row([], |row| {
            Ok(CoreState {
                last_write_at: row.get(0)?,
                restore_id: row.get(1)?,
            })
        })?)
}

/// The record time a read uses: the requested time, cut down to the time of
/// the last write; the time of the last write when none is requested.
///
/// # Errors
/// Returns [`Error::Invalid`] for a negative time, or an error if SQLite fails.
pub(crate) fn known_at(db: &Connection, requested: Option<i64>) -> Result<i64> {
    if requested.is_some_and(|requested| requested < 0) {
        return Err(Invalid::new("known_at", InvalidReason::OutOfRange).into());
    }
    let last = core_state(db)?.last_write_at;
    Ok(requested.map_or(last, |requested| requested.min(last)))
}

/// Whether the database knows the Scope.
///
/// # Errors
/// Returns an error if SQLite fails.
pub(crate) fn scope_exists(db: &Connection, scope: ScopeId) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM scope WHERE scope_id = ? AND name IS NOT NULL)",
        )?
        .query_row([scope], |row| row.get(0))?)
}

/// Refuses a Scope the database does not know.
///
/// # Errors
/// Returns [`Error::UnknownScope`] for an unknown Scope.
pub(crate) fn require_scope(db: &Connection, scope: ScopeId) -> Result<()> {
    if scope_exists(db, scope)? {
        Ok(())
    } else {
        Err(Error::UnknownScope)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Connections are moved out of the pool before use. No transaction or callback
/// runs under the pool mutex, and each returned connection is settled on drop.
struct Connections {
    available: Mutex<Vec<Conn>>,
    returned: Condvar,
}

impl Connections {
    fn new(connections: Vec<Conn>) -> Self {
        Self {
            available: Mutex::new(connections),
            returned: Condvar::new(),
        }
    }

    fn take(&self, available: &mut Vec<Conn>) -> Option<Lease<'_>> {
        Some(Lease {
            pool: self,
            conn: Some(available.pop()?),
        })
    }

    fn lease(&self, cancel: Option<&Cancel>) -> Result<Lease<'_>> {
        let mut available = lock(&self.available);
        loop {
            if let Some(conn) = self.take(&mut available) {
                return Ok(conn);
            }
            #[cfg(test)]
            tests::notify_connection_waiting();
            if let Some(cancel) = cancel {
                cancel.check()?;
                (available, _) = self
                    .returned
                    .wait_timeout(available, CANCEL_POLL)
                    .unwrap_or_else(PoisonError::into_inner);
            } else {
                // Deletion cleanup must retry even if the last reader was cancelled.
                available = self
                    .returned
                    .wait(available)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
}

struct Lease<'a> {
    pool: &'a Connections,
    conn: Option<Conn>,
}

impl Deref for Lease<'_> {
    type Target = Conn;

    fn deref(&self) -> &Conn {
        self.conn.as_ref().expect("the lease holds its connection")
    }
}

#[cfg(test)]
impl std::ops::DerefMut for Lease<'_> {
    fn deref_mut(&mut self) -> &mut Conn {
        self.conn.as_mut().expect("the lease holds its connection")
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            conn.settle();
            lock(&self.pool.available).push(conn);
            self.pool.returned.notify_one();
        }
    }
}

impl Core {
    pub(crate) fn wake_scope_sweeper(&self) {
        self.sweeper.wake();
    }

    #[cfg(test)]
    pub(crate) fn stop_scope_sweeper(&mut self) {
        self.sweeper.stop();
    }

    /// The guard spans one cache operation. Embedder callbacks and database
    /// access run outside it, so unwinding through either leaves the cache intact.
    pub(crate) fn lock_query_vector_cache(&self) -> MutexGuard<'_, QueryVectorCache> {
        lock(&self.db.query_vector_cache)
    }

    /// Serializes Vector saves across their read and write transactions.
    /// The guard holds no data, and the connection lease rolls back on unwind.
    pub(crate) fn lock_vector_save(&self) -> MutexGuard<'_, ()> {
        lock(&self.db.vector_save)
    }

    #[cfg(test)]
    pub(crate) fn before_vector_write(&self, hook: impl FnOnce(&Self) + Send + 'static) {
        *lock(&self.before_vector_write) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_vector_write(&self) {
        let hook = lock(&self.before_vector_write).take();
        if let Some(hook) = hook {
            hook(self);
        }
    }

    pub(crate) fn read<T>(
        &self,
        cancel: &Cancel,
        read: impl FnMut(&Reader<'_>) -> Result<T>,
    ) -> Result<T> {
        self.db.read(cancel, read)
    }

    pub(crate) fn write<T>(
        &self,
        cancel: &Cancel,
        write: impl FnOnce(&Writer<'_>) -> Result<T>,
    ) -> Result<T> {
        cancel.check()?;
        let conn = self.db.writer_for_foreground(Some(cancel))?;
        self.db
            .write_locked(&conn, cancel, WriteSource::Foreground, write)
    }

    /// Whether a deletion still waits for its WAL truncation.
    #[cfg(test)]
    pub(crate) fn truncate_is_pending(&self) -> bool {
        self.db.truncate_pending.load(Ordering::SeqCst)
    }
}

#[derive(Clone, Copy)]
enum WriteSource {
    Foreground,
    ScopeSweep,
}

impl WriteSource {
    /// On Linux `fsync` waits for the drive, and a Scope deletion commits once
    /// per one-page index merge. A sweep commit lost to a power failure is
    /// redone from the last durable batch, so the sweep skips the sync. The
    /// Scope was hidden by a FULL commit.
    fn synchronous(self) -> &'static str {
        match self {
            Self::Foreground => "FULL",
            #[cfg(target_os = "linux")]
            Self::ScopeSweep => "NORMAL",
            #[cfg(not(target_os = "linux"))]
            Self::ScopeSweep => "FULL",
        }
    }
}

impl Database {
    /// The deletion counter once no deleting commit is in flight.
    fn settled_delete_seq(&self) -> u64 {
        loop {
            let seq = self.delete_seq.load(Ordering::SeqCst);
            if seq.is_multiple_of(2) {
                return seq;
            }
            std::thread::yield_now();
        }
    }

    /// Runs a read in one read transaction on a read-only connection.
    ///
    /// Before the result is returned, the core checks whether a deletion
    /// committed while the read ran; if so, `read` runs again on the state
    /// after the deletion. A deletion that committed before that check is
    /// always reflected. One that commits right after it is not.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] if the cancel flag was raised, or the
    /// error `read` returned.
    fn read<T>(
        &self,
        cancel: &Cancel,
        mut read: impl FnMut(&Reader<'_>) -> Result<T>,
    ) -> Result<T> {
        cancel.check()?;
        let result = {
            let conn = self.readers.lease(Some(cancel))?;
            cancel.check()?;
            conn.arm(cancel);
            loop {
                let before = self.settled_delete_seq();
                let attempt = conn
                    .db
                    .execute_batch("BEGIN")
                    .map_err(Error::from)
                    .and_then(|()| {
                        read(&Reader {
                            db: &conn.db,
                            cancel,
                        })
                    });
                conn.settle();
                match attempt {
                    Ok(value) if self.delete_seq.load(Ordering::SeqCst) == before => {
                        break Ok(value);
                    }
                    Ok(_) => {
                        if cancel.is_cancelled() {
                            break Err(Error::Cancelled);
                        }
                        conn.arm(cancel);
                    }
                    Err(error) => break Err(error),
                }
            }
        };
        self.retry_truncate()?;
        let value = result.map_err(|error| cancelled_or(error, cancel))?;
        cancel.check()?;
        Ok(value)
    }

    /// Runs a write in one `BEGIN IMMEDIATE` transaction on the writer.
    ///
    /// Writes run one at a time. An error from `write`, or a cancel flag
    /// raised before the commit starts, rolls everything back. A flag raised
    /// after the commit started has no effect.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] if the cancel flag was raised in time, or
    /// the error `write` or the commit returned.
    fn write_locked<T>(
        &self,
        conn: &Conn,
        cancel: &Cancel,
        source: WriteSource,
        write: impl FnOnce(&Writer<'_>) -> Result<T>,
    ) -> Result<T> {
        cancel.check()?;
        conn.settle();
        // Set on every write, so a foreground write commits with FULL even
        // when the previous write was a Scope sweep.
        conn.db
            .pragma_update(None, "synchronous", source.synchronous())?;
        conn.arm(cancel);
        let result = self.write_in_transaction(conn, cancel, source, write);
        conn.settle();
        if self.truncate_pending.load(Ordering::SeqCst) {
            self.truncate(conn);
        }
        result.map_err(|error| cancelled_or(error, cancel))
    }

    fn write_in_transaction<T>(
        &self,
        conn: &Conn,
        cancel: &Cancel,
        source: WriteSource,
        write: impl FnOnce(&Writer<'_>) -> Result<T>,
    ) -> Result<T> {
        conn.db.execute_batch("BEGIN IMMEDIATE")?;
        let writer = Writer {
            db: &conn.db,
            cancel,
            record_clock: self.record_clock,
            last_write_at: core_state(&conn.db)?.last_write_at,
            now: Cell::new(None),
            deleted: Cell::new(false),
        };
        let value = write(&writer)?;
        if let Some(now) = writer.now.get() {
            conn.db
                .prepare_cached("UPDATE core_state SET last_write_at = ? WHERE id = 1")?
                .execute([now])?;
        }
        let deleted = writer.deleted.get();
        let repeat_reads = deleted && matches!(source, WriteSource::Foreground);
        conn.disarm();
        // The commit starts here. This is the last look at the cancel flag:
        // a flag raised after it has no effect.
        cancel.check()?;
        if repeat_reads {
            self.delete_seq.fetch_add(1, Ordering::SeqCst);
        }
        // A read can see the committed rows before the writer releases
        // the connection. Publish the checkpoint request before that.
        if deleted {
            self.truncate_pending.store(true, Ordering::SeqCst);
        }
        let committed = conn.db.execute_batch("COMMIT");
        if repeat_reads {
            self.delete_seq.fetch_add(1, Ordering::SeqCst);
        }
        committed?;
        Ok(value)
    }

    /// Truncates the WAL so deleted content leaves the files. A read or a
    /// backup in flight keeps the truncation pending.
    fn truncate(&self, conn: &Conn) {
        self.truncate_pending.store(
            !matches!(truncate_wal(&conn.db), Ok(true)),
            Ordering::SeqCst,
        );
    }

    /// Tries a pending truncation once the writer is free.
    ///
    /// It waits for a write in flight rather than skipping: the write may
    /// already be past its own attempt, and then nobody would try again
    /// until the next operation.
    fn retry_truncate(&self) -> Result<()> {
        if self.truncate_pending.load(Ordering::SeqCst) {
            let conn = self.writer_for_foreground(None)?;
            if self.truncate_pending.load(Ordering::SeqCst) {
                conn.settle();
                self.truncate(&conn);
            }
        }
        Ok(())
    }

    fn writer_for_foreground(&self, cancel: Option<&Cancel>) -> Result<Lease<'_>> {
        self.waiting_writers.fetch_add(1, Ordering::SeqCst);
        let lease = self.writer.lease(cancel);
        self.waiting_writers.fetch_sub(1, Ordering::SeqCst);
        lease
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.sweeper.stop();
        // The sweeper has joined and all foreground borrows have ended.
        let available = lock(&self.db.writer.available);
        if let Some(conn) = available.first() {
            conn.settle();
            let _ = truncate_wal(&conn.db);
        }
    }
}

/// Moves the whole WAL into the main file and cuts the WAL to nothing,
/// without waiting for readers. Returns whether it got that far: a read or a
/// backup in flight keeps it from finishing, which is not an error.
///
/// # Errors
/// Returns the SQLite error if the checkpoint itself fails.
pub(super) fn truncate_wal(db: &Connection) -> Result<bool> {
    let _ = db.busy_timeout(Duration::ZERO);
    let busy = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0)
    });
    let _ = db.busy_timeout(BUSY_TIMEOUT);
    match busy {
        Ok(busy) => Ok(busy == 0),
        Err(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// An interrupt asked for by the cancel flag is a cancellation.
fn cancelled_or(error: Error, cancel: &Cancel) -> Error {
    if error.is_interrupt() && cancel.is_cancelled() {
        Error::Cancelled
    } else {
        error
    }
}

#[cfg(test)]
mod fixture_tests;
#[cfg(test)]
mod tests;
