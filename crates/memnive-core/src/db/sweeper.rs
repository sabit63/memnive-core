//! Runs bounded Scope deletions on the shared writer.

use super::{Conn, Database, WriteSource};
use crate::cancel::Cancel;
use crate::delete::scopes::{Batch, next_hidden_scope, purge_batch};
use crate::error::Result;
use crate::ids::ScopeId;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const RETRY_INTERVAL: Duration = Duration::from_secs(30);

pub(super) struct Sweeper {
    wake: SyncSender<()>,
    cancel: Cancel,
    thread: Option<JoinHandle<()>>,
}

impl Sweeper {
    pub(super) fn start(db: Arc<Database>) -> Result<Self> {
        let (wake, pending) = sync_channel(1);
        let cancel = Cancel::new();
        let thread_cancel = cancel.clone();
        let retry_interval = RETRY_INTERVAL;
        #[cfg(test)]
        let mut sweep_test = super::tests::SWEEP_RETRY.take();
        #[cfg(test)]
        let retry_interval = sweep_test
            .as_ref()
            .map_or(retry_interval, |test| test.interval);
        let thread = thread::Builder::new()
            .name("memnive-core-scope-deletion".into())
            .spawn(move || {
                // On error retry from the committed state after a timeout or a wake.
                // After success, wait for a wake without a timeout.
                let mut retry = false;
                loop {
                    let disconnected = if retry {
                        matches!(
                            pending.recv_timeout(retry_interval),
                            Err(RecvTimeoutError::Disconnected)
                        )
                    } else {
                        pending.recv().is_err()
                    };
                    if disconnected || thread_cancel.is_cancelled() {
                        break;
                    }
                    let run = || sweep(&db, &thread_cancel);
                    #[cfg(test)]
                    let mut run = || match &mut sweep_test {
                        Some(test) => test.run(run),
                        None => run(),
                    };
                    retry = run().is_err();
                }
            })?;
        let sweeper = Self {
            wake,
            cancel,
            thread: Some(thread),
        };
        sweeper.wake();
        Ok(sweeper)
    }

    pub(super) fn wake(&self) {
        let _ = self.wake.try_send(());
    }

    pub(super) fn stop(&mut self) {
        self.cancel.cancel();
        self.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
impl super::Core {
    pub(crate) fn sweep_hidden_scopes(&self, cancel: &Cancel) -> Result<()> {
        sweep(&self.db, cancel)
    }
}

fn sweep(db: &Database, cancel: &Cancel) -> Result<()> {
    let mut scope: Option<ScopeId> = None;
    loop {
        match sweep_batch(db, cancel, scope)? {
            Batch::Idle => return Ok(()),
            Batch::More(id) => scope = Some(id),
            Batch::Finished => scope = None,
        }
    }
}

pub(super) fn sweep_batch(db: &Database, cancel: &Cancel, scope: Option<ScopeId>) -> Result<Batch> {
    let writer = writer_for_sweep(db, cancel)?;
    let batch = db.write_locked(&writer, cancel, WriteSource::ScopeSweep, |w| {
        let scope = match scope {
            Some(scope) => Some(scope),
            None => next_hidden_scope(w)?,
        };
        let Some(scope) = scope else {
            return Ok(Batch::Idle);
        };
        // After rollback FTS5 reloads the previous settings on the next write.
        set_fts_secure_delete(w, 0)?;
        let batch = purge_batch(w, scope)?;
        set_fts_secure_delete(w, 1)?;
        Ok(batch)
    });
    // On Linux the index merges do not truncate the WAL, so it grows until
    // SQLite's auto-checkpoint, which runs only after a commit. On a full disk
    // no batch commits, so free the WAL before the retry.
    #[cfg(target_os = "linux")]
    if batch.as_ref().is_err_and(crate::error::Error::is_disk_full) {
        db.truncate(&writer);
    }
    batch
}

fn set_fts_secure_delete(db: &rusqlite::Connection, enabled: i32) -> Result<()> {
    for sql in [
        "INSERT INTO memory_fts(memory_fts, rank) VALUES ('secure-delete', ?)",
        "INSERT INTO knowledge_fts(knowledge_fts, rank) VALUES ('secure-delete', ?)",
    ] {
        db.prepare_cached(sql)?.execute([enabled])?;
    }
    Ok(())
}

fn writer_for_sweep<'a>(db: &'a Database, cancel: &Cancel) -> Result<MutexGuard<'a, Conn>> {
    loop {
        cancel.check()?;
        if db.waiting_writers.load(Ordering::SeqCst) == 0 {
            let writer = match db.writer.try_lock() {
                Ok(writer) => Some(writer),
                Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            if let Some(writer) = writer
                && db.waiting_writers.load(Ordering::SeqCst) == 0
            {
                return Ok(writer);
            }
        }
        // The sweeper never queues on the mutex ahead of a foreground write.
        thread::sleep(Duration::from_millis(1));
    }
}
