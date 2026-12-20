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

use crate::health::Severity;
use crate::ipc::SafetyStatus;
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

    /// A sensor that some fans cool cannot be read.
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

    /// The tachometer configured for a fan cannot be read, so nobody would
    /// notice the fan stopping.
    #[error("the tachometer of fan group {group} has failed {misses} consecutive reads")]
    TachLost {
        /// The fan group.
        group: GroupId,
        /// Consecutive failed reads.
        misses: u32,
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
            Self::Stalled { .. } | Self::Unresponsive { .. } | Self::TachLost { .. } => {
                Severity::Warning
            }
            Self::HardLimit { .. }
            | Self::SensorLost { .. }
            | Self::LoopSilent(_)
            | Self::ControlLost { .. } => Severity::Critical,
        }
    }
}

impl Fault {
    /// Identifies the trouble, whatever its current numbers.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            Self::HardLimit { id, .. } => format!("fault:hard-limit:{id}"),
            Self::SensorLost { id, .. } => format!("fault:sensor-lost:{id}"),
            Self::LoopSilent(_) => "fault:loop-silent".to_owned(),
            Self::ControlLost { channel, .. } => format!("fault:control-lost:{channel}"),
            Self::TachLost { group, .. } => format!("fault:tach-lost:{group}"),
            Self::Unresponsive { group, .. } => format!("fault:unresponsive:{group}"),
            Self::Stalled { group, .. } => format!("fault:stalled:{group}"),
        }
    }

    /// What to do about it.
    #[must_use]
    pub fn remedy(&self) -> &'static str {
        match self {
            Self::HardLimit { .. } => "Check the cooler, the fans and the airflow",
            Self::SensorLost { .. } => {
                "Check that its driver is loaded and the device is present: smartfansctl sensors"
            }
            Self::LoopSilent(_) => "A driver probably hangs: look for errors in journalctl -k",
            Self::ControlLost { .. } => {
                "Stop other fan tools, and see the guide for your board's driver"
            }
            Self::TachLost { .. } => "Check tach_channel in the configuration, and the driver",
            Self::Unresponsive { .. } => {
                "Check that the header is set to PWM or DC as the fan needs, in the BIOS or pwm_mode"
            }
            Self::Stalled { .. } => "Check the fan and its cable, or raise the group's floor",
        }
    }
}

/// The monitor's current opinion.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Verdict {
    /// The fault that forced full speed until a restart, even if it has passed.
    pub latched: Option<Fault>,
    /// Everything wrong right now, most serious first.
    pub faults: Vec<Fault>,
}

impl Verdict {
    /// The same for clients.
    #[must_use]
    pub fn status(&self) -> SafetyStatus {
        let others = self
            .faults
            .iter()
            .filter(|fault| self.latched.as_ref().map(Fault::key) != Some(fault.key()));
        let all: Vec<_> = self
            .latched
            .iter()
            .chain(others)
            .map(ToString::to_string)
            .collect();
        match (&self.latched, all.is_empty()) {
            (Some(_), _) => SafetyStatus::FullSpeed {
                reason: all.join("; "),
            },
            (None, false) => SafetyStatus::Warning {
                message: all.join("; "),
            },
            (None, true) => SafetyStatus::Ok,
        }
    }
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
    /// Consecutive failed tachometer reads per fan group that has one.
    pub tach_misses: HashMap<GroupId, u32>,
    /// Fan speeds, `None` where none could be read.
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
            tach_misses: HashMap::new(),
            tachs: HashMap::new(),
            duties: HashMap::new(),
            bad_writes: Vec::new(),
        }
    }
}

/// Thresholds for the monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct SafetyConfig {
    /// Consecutive failed reads before a sensor or tachometer counts as lost.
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
