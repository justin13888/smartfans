//! Safety subsystem: judge the daemon's health independently of the control
//! loop, and force the fans to full speed when it cannot be trusted.
//!
//! Full speed is the only failure state. It is latched: a fault that comes and
//! goes is still a fault, so only a restart returns to normal control.

mod assess;
mod monitor;

pub use assess::Assessor;
pub use monitor::{MonitorGone, WatchdogHandle, spawn};

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::types::{Celsius, DutyCycle, GroupId, PwmChannel, Rpm, SensorId};

/// What the monitor found wrong.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Fault {
    /// A sensor reached its hard limit.
    #[error("sensor {id} is at {value}°C, past its hard limit of {limit}°C")]
    HardLimit {
        /// The sensor.
        id: SensorId,
        /// The configured or driver-reported limit.
        limit: Celsius,
        /// The reading.
        value: Celsius,
    },

    /// A sensor a rule depends on cannot be read.
    #[error("sensor {id} has failed {misses} consecutive reads")]
    SensorLost {
        /// The sensor.
        id: SensorId,
        /// Consecutive failed reads.
        misses: u32,
    },

    /// The control loop stopped reporting.
    #[error("the control loop has been silent for {}ms", .0.as_millis())]
    LoopSilent(Duration),

    /// Writes to a channel keep failing or being undone.
    #[error("lost control of {channel}: {faults} failed or reverted writes within a minute")]
    ControlLost {
        /// The channel.
        channel: PwmChannel,
        /// Bad writes in the last minute.
        faults: usize,
    },

    /// A fan does not speed up when told to, so its header may ignore us.
    #[error("fan group {group} did not speed up when its duty rose from {from} to {to}")]
    Unresponsive {
        /// The fan group.
        group: GroupId,
        /// Duty when the fan last changed speed.
        from: DutyCycle,
        /// Duty now.
        to: DutyCycle,
    },

    /// A fan is not turning although it is being driven.
    #[error("fan group {group} reads 0 RPM at duty {duty}")]
    Stalled {
        /// The fan group.
        group: GroupId,
        /// The commanded duty.
        duty: DutyCycle,
    },
}

impl Fault {
    /// How serious the fault is.
    #[must_use]
    pub fn severity(&self) -> Severity {
        match self {
            // The other groups and the hard limits still cover the heat.
            Self::Stalled { .. } | Self::Unresponsive { .. } => Severity::Warning,
            Self::HardLimit { .. }
            | Self::SensorLost { .. }
            | Self::LoopSilent(_)
            | Self::ControlLost { .. } => Severity::Critical,
        }
    }
}

/// What a fault calls for, least serious first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Report it.
    Warning,
    /// Latch full speed.
    Critical,
}

/// The health data the control loop sends every tick.
#[derive(Debug, Clone)]
pub struct Heartbeat {
    /// When the tick ran.
    pub at: Instant,
    /// Consecutive failed reads per sensor.
    pub sensor_misses: HashMap<SensorId, u32>,
    /// Readings this tick.
    pub sensor_values: HashMap<SensorId, Celsius>,
    /// Fan speeds, `None` where there is no tachometer.
    pub tachs: HashMap<GroupId, Option<Rpm>>,
    /// Commanded duties.
    pub duties: HashMap<GroupId, DutyCycle>,
    /// Channels whose last write failed, or had been undone since.
    pub bad_writes: Vec<PwmChannel>,
}

impl Heartbeat {
    /// A heartbeat with nothing to report.
    #[must_use]
    pub fn empty(at: Instant) -> Self {
        Self {
            at,
            sensor_misses: HashMap::new(),
            sensor_values: HashMap::new(),
            tachs: HashMap::new(),
            duties: HashMap::new(),
            bad_writes: Vec::new(),
        }
    }
}

/// Thresholds for the monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct SafetyConfig {
    /// Consecutive failed reads before a sensor counts as lost.
    pub max_sensor_misses: u32,
    /// Longest acceptable silence from the control loop.
    pub heartbeat_timeout: Duration,
    /// How long a driven fan may read 0 RPM.
    pub stall_tolerance: Duration,
    /// Hard limit per sensor.
    pub hard_limits: HashMap<SensorId, Celsius>,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            max_sensor_misses: 5,
            heartbeat_timeout: Duration::from_secs(5),
            stall_tolerance: Duration::from_secs(10),
            hard_limits: HashMap::new(),
        }
    }
}
