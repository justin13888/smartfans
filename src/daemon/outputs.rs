//! Telemetry files. None of them may ever cost us the fans, so a failure is
//! logged, once, and then retried quietly.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::config::TelemetryConfig;
use crate::ipc::DaemonState;
use crate::telemetry::{CsvWriter, TelemetryError, TelemetryFrame, prometheus};

/// Size at which the CSV log rotates (64 MiB).
const CSV_ROTATION_BYTES: u64 = 64 * 1024 * 1024;
/// How often to publish metrics. Prometheus rarely scrapes faster.
const METRICS_INTERVAL: Duration = Duration::from_secs(10);

/// The configured outputs.
#[derive(Default)]
pub(crate) struct Outputs {
    /// Every tick, appended.
    csv: Option<CsvWriter>,
    /// Where the current metrics go.
    metrics: Option<PathBuf>,
    /// When they were last written.
    published: Option<Instant>,
    /// Whether the last write failed.
    failing: bool,
}

impl Outputs {
    /// Open the configured outputs.
    pub(crate) fn open(config: &TelemetryConfig) -> Self {
        let mut outputs = Self {
            metrics: config.prometheus_textfile.clone(),
            ..Self::default()
        };
        if let Some(path) = config.csv_path.clone() {
            match CsvWriter::open(path, CSV_ROTATION_BYTES) {
                Ok(csv) => outputs.csv = Some(csv),
                Err(error) => tracing::warn!(%error, "telemetry will not be recorded"),
            }
        }
        outputs
    }

    /// Record one tick.
    pub(crate) fn record(&mut self, frame: &TelemetryFrame, state: &DaemonState, now: Instant) {
        let outcome = self.write(frame, state, now);
        if let Err(error) = &outcome
            && !self.failing
        {
            tracing::warn!(%error, "telemetry is not being recorded");
        }
        self.failing = outcome.is_err();
    }

    /// Write whatever is due.
    fn write(
        &mut self,
        frame: &TelemetryFrame,
        state: &DaemonState,
        now: Instant,
    ) -> Result<(), TelemetryError> {
        let logged = self.csv.as_mut().map_or(Ok(()), |csv| csv.write(frame));
        let due = self
            .published
            .is_none_or(|last| now.saturating_duration_since(last) >= METRICS_INTERVAL);
        if let Some(path) = self.metrics.as_ref().filter(|_| due) {
            self.published = Some(now);
            prometheus::publish(path, &prometheus::render(state))?;
        }
        logged
    }
}
