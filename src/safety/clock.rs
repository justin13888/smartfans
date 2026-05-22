//! Clock abstraction so the safety subsystem can be tested deterministically.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Abstraction over wall-clock time.
///
/// Use [`SystemClock`] in production and [`FakeClock`] in tests.
pub trait Clock: Send + Sync + 'static {
    /// The current instant.
    fn now(&self) -> Instant;
}

/// The production clock, reading the real monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A test clock whose time only advances when [`advance`](FakeClock::advance)
/// is called. Cloning a `FakeClock` shares the same underlying time, so a test
/// can keep a handle to advance a clock it has moved into a monitor.
#[derive(Debug, Clone)]
pub struct FakeClock {
    /// Shared current instant.
    current: Arc<Mutex<Instant>>,
}

impl FakeClock {
    /// Create a fake clock starting at `start`.
    #[must_use]
    pub fn new(start: Instant) -> Self {
        Self {
            current: Arc::new(Mutex::new(start)),
        }
    }

    /// Advance the clock by `duration`.
    pub fn advance(&self, duration: Duration) {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        *current += duration;
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Instant {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_clock_advances_only_on_request() {
        let clock = FakeClock::new(Instant::now());
        let start = clock.now();
        clock.advance(Duration::from_secs(5));
        assert_eq!(clock.now(), start + Duration::from_secs(5));
    }

    #[test]
    fn fake_clock_clones_share_time() {
        let clock = FakeClock::new(Instant::now());
        let handle = clock.clone();
        clock.advance(Duration::from_secs(3));
        assert_eq!(handle.now(), clock.now());
    }
}
