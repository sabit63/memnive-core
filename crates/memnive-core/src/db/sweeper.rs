//! Runs bounded Scope deletions on the shared writer.

use super::{Conn, Database, WriteSource};
use crate::cancel::Cancel;
use crate::delete::scopes::{Batch, purge_batch};
use crate::error::Result;
use crate::ids::ScopeId;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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
        let thread = thread::Builder::new()
            .name("memnive-core-scope-deletion".into())
            .spawn(move || {
                while pending.recv().is_ok() && !thread_cancel.is_cancelled() {
                    // On error the hidden Scope stays in the database.
                    // A later wake or open can retry from its committed state.
                    let _ = sweep(&db, &thread_cancel);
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
        let writer = writer_for_sweep(db, cancel)?;
        match db.write_locked(&writer, cancel, WriteSource::ScopeSweep, |w| {
            purge_batch(w, scope)
        })? {
            Batch::Idle => return Ok(()),
            Batch::More(id) => scope = Some(id),
            Batch::Finished => scope = None,
        }
    }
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
