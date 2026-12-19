//! Sensor subsystem: discover, label, and read temperature sensors.
//!
//! Every layer above this subsystem receives sensor data through the
//! [`SensorSource`] trait and never touches `/sys/` directly. Three
//! implementations are provided:
//!
//! - [`RealHwmonSource`] — reads the kernel `hwmon` sysfs tree.
//! - [`MockHwmonSource`] — replays a scripted sequence of readings.
//! - [`ReplayHwmonSource`] — replays a recorded telemetry CSV file.
//!
//! Higher layers depend only on the trait, so they can be exercised
//! exhaustively with the mock and replay sources and no real hardware.

mod hwmon;
mod mock;
mod replay;

pub use hwmon::RealHwmonSource;
pub use mock::MockHwmonSource;
pub use replay::ReplayHwmonSource;

use std::path::PathBuf;

use crate::types::{SensorId, SensorReadings};

/// Errors produced by the sensor subsystem.
///
/// Note that an individual sensor failing to read is *not* an error: such a
/// sensor is simply omitted from [`SensorSource::read`]'s result and the
/// caller tracks consecutive-miss counts. These variants surface in
/// diagnostics and from [`SensorSource::discover`] when discovery itself
/// fails.
#[derive(Debug, thiserror::Error)]
pub enum SensorError {
    /// The hwmon tree could not be scanned.
    #[error(transparent)]
    Hwmon(#[from] crate::hwmon::HwmonError),

    /// An I/O error occurred while accessing a sysfs path.
    #[error("I/O error reading {}: {source}", .path.display())]
    Io {
        /// The sysfs path that could not be read.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// A sensor returned a temperature outside the plausible range.
    #[error("sensor {id:?} returned a bogus value: {value}°C (valid range: -40..120)")]
    BogusReading {
        /// Identifier of the offending sensor.
        id: SensorId,
        /// The implausible value, in degrees Celsius.
        value: f32,
    },

    /// A sensor reported an unchanged value for too many consecutive polls.
    #[error("sensor {id:?} appears stuck: same value for {polls} consecutive polls")]
    StuckSensor {
        /// Identifier of the stuck sensor.
        id: SensorId,
        /// Number of consecutive identical polls observed.
        polls: u32,
    },

    /// An hwmon device vanished between discovery and a read.
    #[error(
        "hwmon device at {} disappeared between discovery and read",
        .path.display()
    )]
    DeviceGone {
        /// The hwmon path that disappeared.
        path: PathBuf,
    },
}

/// Metadata about a sensor discovered at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorDescriptor {
    /// Stable identifier used everywhere in config and IPC.
    pub id: SensorId,
    /// Human-readable label from `tempN_label`, or `"tempN"` if absent.
    pub label: String,
    /// Absolute path to the `tempN_input` sysfs file.
    pub sysfs_path: PathBuf,
    /// Value of the hwmon `name` file, e.g. `"k10temp"`, `"amdgpu"`, `"nvme"`.
    pub chip_name: String,
}

/// Source of temperature sensor data.
///
/// All implementations are `Send + Sync` so a single source can be shared
/// across Tokio tasks behind an `Arc` without locking.
pub trait SensorSource: Send + Sync {
    /// Enumerate every sensor this source can provide.
    ///
    /// Called once at daemon startup. Returns an error only if discovery
    /// itself is broken (e.g. the hwmon root is inaccessible); an individual
    /// sensor that is absent is simply omitted from the result.
    ///
    /// # Errors
    ///
    /// Returns [`SensorError`] if the sensor catalogue cannot be enumerated.
    fn discover(&self) -> Result<Vec<SensorDescriptor>, SensorError>;

    /// Read all currently-available sensors.
    ///
    /// A sensor that fails to read for a transient reason (I/O error, bogus
    /// value, stuck value) is omitted from the returned map rather than
    /// failing the whole call; the caller tracks consecutive-miss counts.
    /// This method is non-blocking and completes well within one poll
    /// interval.
    ///
    /// # Errors
    ///
    /// Returns [`SensorError`] only if the source as a whole is unreadable.
    fn read(&self) -> Result<SensorReadings, SensorError>;
}

/// Build a placeholder [`SensorDescriptor`] for a non-hardware source (mock or
/// replay) from an identifier string of the form `"{chip}:{label}"`.
fn synthetic_descriptor(id: &str) -> SensorDescriptor {
    let (chip_name, label) = id.split_once(':').unwrap_or((id, id));
    SensorDescriptor {
        id: SensorId(id.to_owned()),
        label: label.to_owned(),
        sysfs_path: PathBuf::from(format!("/synthetic/{id}")),
        chip_name: chip_name.to_owned(),
    }
}
