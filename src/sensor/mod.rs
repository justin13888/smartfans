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
use std::time::{Duration, Instant};

use crate::types::{Celsius, SensorId, SensorReadings};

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
    #[error("sensor {id:?} returned an impossible value: {value}°C")]
    BogusReading {
        /// Identifier of the offending sensor.
        id: SensorId,
        /// The implausible value, in degrees Celsius.
        value: f32,
    },

    /// The value has not changed for longer than the sensor's `stuck_after`.
    #[error("sensor {id:?} has read exactly {value}°C for {secs}s; treating it as stuck")]
    Stuck {
        /// Identifier of the stuck sensor.
        id: SensorId,
        /// The frozen value.
        value: f32,
        /// How long it has been frozen, seconds.
        secs: u64,
    },

    /// The driver reports the sensor itself as broken.
    #[error("sensor {id:?} reports a hardware fault")]
    Faulty {
        /// Identifier of the faulty sensor.
        id: SensorId,
    },
}

/// A temperature sensor the hardware offers.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorDescriptor {
    /// Shortest identifier that is unambiguous on this machine.
    pub id: SensorId,
    /// Identifier that stays valid if a second chip of the same kind appears.
    pub qualified_id: SensorId,
    /// Label from `tempN_label`, or `"tempN"` if absent.
    pub label: String,
    /// The `N` in `tempN`.
    pub index: u8,
    /// Absolute path to the `tempN_input` file.
    pub sysfs_path: PathBuf,
    /// Driver name, e.g. `"k10temp"`.
    pub chip_name: String,
    /// Thresholds the driver reports.
    pub limits: Limits,
}

/// Driver-reported temperature thresholds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Limits {
    /// Highest normal operating temperature.
    pub max: Option<Celsius>,
    /// Temperature at which the part is at risk.
    pub crit: Option<Celsius>,
}

/// A request to read one sensor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorSpec {
    /// The sensor, by short or qualified ID.
    pub id: SensorId,
    /// Minimum time between hardware reads; `None` picks a default for the
    /// kind of chip.
    pub poll_interval: Option<Duration>,
    /// Treat the sensor as failed once its value has not changed for this
    /// long; `None` trusts a constant value forever.
    pub stuck_after: Option<Duration>,
}

impl SensorSpec {
    /// Read `id` on every control tick.
    #[must_use]
    pub fn every_tick(id: &str) -> Self {
        Self {
            id: SensorId::from(id),
            poll_interval: Some(Duration::ZERO),
            stuck_after: None,
        }
    }
}

/// Source of temperature readings.
pub trait SensorSource: Send + Sync {
    /// List every sensor the source offers.
    ///
    /// # Errors
    ///
    /// Returns [`SensorError`] if the sensors cannot be enumerated.
    fn discover(&self) -> Result<Vec<SensorDescriptor>, SensorError>;

    /// Choose which sensors [`read`](SensorSource::read) covers, forgetting
    /// any previous choice. Scripted sources ignore this.
    fn watch(&self, _specs: &[SensorSpec]) {}

    /// Return the current reading of every watched sensor.
    ///
    /// A sensor that cannot be read is left out, so the caller can count
    /// consecutive misses.
    ///
    /// # Errors
    ///
    /// Returns [`SensorError`] only if the source as a whole is unreadable.
    fn read(&self, now: Instant) -> Result<SensorReadings, SensorError>;
}

/// Find the sensor a short or qualified ID refers to.
#[must_use]
pub fn find<'a>(available: &'a [SensorDescriptor], id: &SensorId) -> Option<&'a SensorDescriptor> {
    available
        .iter()
        .find(|sensor| sensor.id == *id || sensor.qualified_id == *id)
}

/// Build a placeholder [`SensorDescriptor`] for a non-hardware source (mock or
/// replay) from an identifier string of the form `"{chip}:{label}"`.
fn synthetic_descriptor(id: &str) -> SensorDescriptor {
    let (chip_name, label) = id.split_once(':').unwrap_or((id, id));
    SensorDescriptor {
        id: SensorId(id.to_owned()),
        qualified_id: SensorId(id.to_owned()),
        label: label.to_owned(),
        index: 1,
        sysfs_path: PathBuf::from(format!("/synthetic/{id}")),
        chip_name: chip_name.to_owned(),
        limits: Limits::default(),
    }
}
