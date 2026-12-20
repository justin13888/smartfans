//! Telemetry files. None of them may ever cost us the fans, so a failure is
//! reported and retried.

use std::time::{Duration, Instant};

use crate::config::TelemetryConfig;
use crate::health::Health;
use crate::ipc::DaemonState;
use crate::telemetry::{CsvWriter, TelemetryError, TelemetryFrame, prometheus};

/// Size at which the CSV log rotates (64 MiB).
const CSV_ROTATION_BYTES: u64 = 64 * 1024 * 1024;
/// How often to publish metrics, and to retry a log that could not be opened.
/// Prometheus rarely scrapes faster.
const INTERVAL: Duration = Duration::from_secs(10);
/// Keys of the problems raised here.
const CSV_PROBLEM: &str = "telemetry-csv";
/// See [`CSV_PROBLEM`].
const METRICS_PROBLEM: &str = "telemetry-metrics";

/// The configured outputs.
pub(crate) struct Outputs {
    /// What to write, and where.
    config: TelemetryConfig,
    /// Every tick, appended. `None` if not configured or not opened yet.
    csv: Option<CsvWriter>,
    /// When the metrics were last written.
    published: Option<Instant>,
    /// Where failures are reported.
    health: Health,
}

impl Outputs {
    /// Prepare the configured outputs, which are opened by the first tick.
    pub(crate) fn new(config: TelemetryConfig, health: Health) -> Self {
        // Whatever was wrong with the previous outputs no longer matters.
        health.clear(CSV_PROBLEM);
        health.clear(METRICS_PROBLEM);
        Self {
            config,
            csv: None,
            published: None,
            health,
        }
    }

    /// Record one tick.
    pub(crate) fn record(&mut self, state: &DaemonState, now: Instant) {
        let due = self
            .published
            .is_none_or(|last| now.saturating_duration_since(last) >= INTERVAL);
        if due {
            self.published = Some(now);
        }
        let remedy = "Check that the disk is not full and the path is writable";
        if self.csv.is_some() || due {
            let logged = self.log(&state.frame());
            let what = "Telemetry is not being logged";
            self.health.check(CSV_PROBLEM, &logged, what, remedy);
        }
        if let Some(path) = self.config.prometheus_textfile.as_ref().filter(|_| due) {
            let page = prometheus::render(state, &self.health.report());
            let published = prometheus::publish(path, &page);
            let what = "Metrics are not being published";
            self.health.check(METRICS_PROBLEM, &published, what, remedy);
        }
    }

    /// Append to the log, opening it first if needed.
    fn log(&mut self, frame: &TelemetryFrame) -> Result<(), TelemetryError> {
        let Some(path) = &self.config.csv_path else {
            return Ok(());
        };
        let csv = match &mut self.csv {
            Some(csv) => csv,
            closed => closed.insert(CsvWriter::open(path.clone(), CSV_ROTATION_BYTES)?),
        };
        csv.write(frame)
    }
}
