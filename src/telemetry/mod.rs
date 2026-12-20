//! Readings over time: the last hour in memory for clients, and an optional
//! CSV log and Prometheus metrics on disk.

mod csv_writer;
pub mod prometheus;
mod ring;

pub use csv_writer::CsvWriter;
pub use ring::{History, RingBuffer};

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// One snapshot of the daemon's state at a single control tick.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetryFrame {
    /// Wall-clock capture time, Unix-epoch milliseconds.
    pub timestamp_ms: u64,
    /// Raw sensor readings (degrees Celsius), keyed by sensor-id string.
    pub sensors: HashMap<String, f32>,
    /// Commanded duty cycles (fraction `[0, 1]`), keyed by group-id string.
    pub commands: HashMap<String, f32>,
    /// Tachometer readings (RPM), keyed by group-id string; `None` if absent.
    pub tachs: HashMap<String, Option<u32>>,
}

impl TelemetryFrame {
    /// Create an empty frame stamped with `timestamp_ms`.
    #[must_use]
    pub fn new(timestamp_ms: u64) -> Self {
        Self {
            timestamp_ms,
            ..Self::default()
        }
    }
}

/// Errors produced by the telemetry subsystem.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    /// A telemetry file could not be written.
    #[error("{}: {source}", .path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// A CSV serialization error occurred.
    #[error("CSV serialization error: {0}")]
    Csv(String),
}
