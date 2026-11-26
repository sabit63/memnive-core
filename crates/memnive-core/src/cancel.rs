//! The cancel flag passed to every operation.

use crate::error::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How often a waiting operation checks the cancel flag.
pub(crate) const CANCEL_POLL: Duration = Duration::from_millis(20);

/// A flag another thread raises to stop an operation.
///
/// Cancellation rolls back the current write transaction if it has yet to
/// start its `COMMIT`. Committed writes remain.
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// A flag that is not raised.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Raises the flag.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether the flag was raised.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Stops with [`Error::Cancelled`] once the flag is raised.
    ///
    /// # Errors
    /// Returns [`Error::Cancelled`] if the flag was raised.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}
