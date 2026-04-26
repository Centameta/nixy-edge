//! Software watchdog timer.
//!
//! The watchdog runs as a background Tokio task.  Each supervised subsystem
//! must call [`Watchdog::pet`] within the configured timeout window or the
//! watchdog fires.  When the watchdog fires it logs a critical error and
//! returns a [`WatchdogTimeout`](nixy_common::EdgeError::WatchdogTimeout)
//! error to the safety monitor.
//!
//! This mirrors the hardware watchdog supervisor described in
//! ISO 26262-4 §6.4.5.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tracing::{debug, warn};

/// A software watchdog timer.
///
/// # Usage
///
/// ```rust,no_run
/// # use nixy_safety::Watchdog;
/// # use std::time::Duration;
/// # async fn example() {
/// let wd = Watchdog::new(Duration::from_secs(5));
/// // In each subsystem loop:
/// wd.pet().await;
/// # }
/// ```
#[derive(Clone)]
pub struct Watchdog {
    last_pet: Arc<Mutex<Instant>>,
    timeout: Duration,
}

impl Watchdog {
    /// Create a new watchdog with the given timeout.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            last_pet: Arc::new(Mutex::new(Instant::now())),
            timeout,
        }
    }

    /// Reset the watchdog timer.  Must be called regularly by the supervised task.
    pub async fn pet(&self) {
        let mut last = self.last_pet.lock().await;
        *last = Instant::now();
        debug!("Watchdog petted");
    }

    /// Check whether the watchdog has timed out.
    ///
    /// Returns `true` when the time since the last [`pet`](Self::pet) call
    /// exceeds the configured timeout.
    pub async fn has_timed_out(&self) -> bool {
        let last = self.last_pet.lock().await;
        last.elapsed() > self.timeout
    }

    /// Check and return an error if the watchdog has timed out.
    ///
    /// # Errors
    /// Returns [`nixy_common::EdgeError::WatchdogTimeout`] when the timeout
    /// has been exceeded.
    pub async fn check(&self) -> nixy_common::Result<()> {
        if self.has_timed_out().await {
            warn!(
                timeout_ms = self.timeout.as_millis(),
                "Watchdog timeout detected"
            );
            Err(nixy_common::EdgeError::WatchdogTimeout)
        } else {
            Ok(())
        }
    }

    /// The configured timeout duration.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::sleep;

    #[tokio::test]
    async fn not_timed_out_after_pet() {
        let wd = Watchdog::new(Duration::from_millis(200));
        wd.pet().await;
        // Pet immediately – should not time out
        assert!(!wd.has_timed_out().await);
    }

    #[tokio::test]
    async fn times_out_without_pet() {
        let wd = Watchdog::new(Duration::from_millis(50));
        sleep(Duration::from_millis(100)).await;
        assert!(wd.has_timed_out().await);
        assert!(wd.check().await.is_err());
    }

    #[tokio::test]
    async fn reset_clears_timeout() {
        let wd = Watchdog::new(Duration::from_millis(50));
        sleep(Duration::from_millis(100)).await;
        assert!(wd.has_timed_out().await);
        wd.pet().await;
        assert!(!wd.has_timed_out().await);
    }
}
