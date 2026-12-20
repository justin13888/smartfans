//! [`Feed`] — what the daemon publishes for its clients.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::watch;

use crate::health::Health;
use crate::telemetry::{History, RingBuffer};
use crate::tuning::TuningReport;
use crate::types::unix_millis_now;

use super::DaemonState;

/// Where the control loop leaves its state for clients. Cheap to clone; every
/// clone is the same feed.
///
/// Publishing never waits for a client: each takes the latest state when it is
/// ready for it.
#[derive(Debug, Clone)]
pub struct Feed(Arc<Inner>);

/// What the clones share.
#[derive(Debug)]
struct Inner {
    /// The last tick.
    state: watch::Sender<Arc<DaemonState>>,
    /// The ticks before it.
    history: Mutex<RingBuffer>,
    /// How well the settings do, and the last day.
    tuning: watch::Sender<(Arc<TuningReport>, Arc<History>)>,
    /// Text of the configuration in use.
    config: Mutex<Arc<str>>,
    /// The file that it comes from.
    config_path: PathBuf,
    /// What is wrong.
    health: Health,
    /// When the daemon started.
    started_ms: u64,
}

impl Feed {
    /// A feed with nothing in it yet, for a daemon with this configuration.
    #[must_use]
    pub fn new(health: Health, config: &str, config_path: &Path) -> Self {
        Self(Arc::new(Inner {
            state: watch::Sender::default(),
            tuning: watch::Sender::default(),
            history: Mutex::new(RingBuffer::default()),
            config: Mutex::new(config.into()),
            config_path: config_path.to_owned(),
            health,
            started_ms: unix_millis_now(),
        }))
    }

    /// Publish a tick.
    pub fn publish(&self, state: DaemonState) {
        // First, so that a snapshot never lacks the tick it is about.
        let mut history = self
            .0
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        history.push(state.frame());
        drop(history);
        self.0.state.send_replace(Arc::new(state));
    }

    /// The last tick.
    #[must_use]
    pub fn state(&self) -> Arc<DaemonState> {
        self.0.state.borrow().clone()
    }

    /// Follow the ticks.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Arc<DaemonState>> {
        self.0.state.subscribe()
    }

    /// Publish how well the settings do, and the last day.
    pub fn publish_tuning(&self, report: TuningReport, day: History) {
        let published = (Arc::new(report), Arc::new(day));
        self.0.tuning.send_replace(published);
    }

    /// Follow how well the settings do.
    #[must_use]
    pub fn tuning(&self) -> watch::Receiver<(Arc<TuningReport>, Arc<History>)> {
        self.0.tuning.subscribe()
    }

    /// The last `secs` seconds.
    #[must_use]
    pub fn history(&self, secs: u32) -> History {
        let history = self
            .0
            .history
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let frames = history.last_secs(secs);
        drop(history);
        History::from_frames(&frames)
    }

    /// Text of the configuration in use.
    #[must_use]
    pub fn config(&self) -> Arc<str> {
        let config = self.0.config.lock();
        config.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The file that the configuration comes from.
    #[must_use]
    pub fn config_path(&self) -> &Path {
        &self.0.config_path
    }

    /// Replace the text of the configuration in use.
    pub fn set_config(&self, text: &str) {
        let config = self.0.config.lock();
        *config.unwrap_or_else(PoisonError::into_inner) = text.into();
    }

    /// What is wrong.
    #[must_use]
    pub fn health(&self) -> &Health {
        &self.0.health
    }

    /// When the daemon started, in Unix-epoch milliseconds.
    #[must_use]
    pub fn started_ms(&self) -> u64 {
        self.0.started_ms
    }
}
