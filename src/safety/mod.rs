//! Safety subsystem: independently monitor the daemon's health and escalate.
//!
//! The [`SafetyMonitor`] runs as its own Tokio task, fed [`Heartbeat`]s by the
//! control loop through a [`WatchdogHandle`]. When something goes wrong it
//! escalates — first to a safe-high duty, then to full motherboard control —
//! and the escalation is **monotone**: once raised it never silently drops,
//! so an operator restart is required to resume normal control.

mod clock;
mod monitor;

pub use clock::{Clock, FakeClock, SystemClock};
pub use monitor::{SafetyMonitor, WatchdogHandle};

use std::collections::HashMap;
use std::time::Instant;

use crate::types::{Celsius, DutyCycle, GroupId, Rpm, SensorId};

/// Errors the safety subsystem detects and reports.
#[derive(Debug, thiserror::Error)]
pub enum SafetyError {
    /// A sensor failed to read for too many consecutive polls.
    #[error("sensor {id:?} failed {count} consecutive reads")]
    ConsecutiveSensorFailures {
        /// The failing sensor.
        id: SensorId,
        /// Consecutive failed reads observed.
        count: u32,
    },

    /// A fan that should be spinning reports zero RPM.
    #[error("fan group {group:?} tach reads zero while duty is {duty}")]
    FanStalled {
        /// The stalled fan group.
        group: GroupId,
        /// The duty cycle commanded while the fan read zero.
        duty: DutyCycle,
    },

    /// The control loop did not produce a heartbeat in time.
    #[error("control loop missed its deadline by {overrun_ms}ms")]
    DeadlineMissed {
        /// How far past the watchdog deadline the loop ran, in milliseconds.
        overrun_ms: u64,
    },

    /// A sensor crossed its hard panic threshold.
    #[error(
        "sensor {id:?} crossed hard panic threshold {threshold}°C \
         (reading: {value}°C)"
    )]
    HardLimitCrossed {
        /// The sensor that crossed its limit.
        id: SensorId,
        /// The configured hard limit.
        threshold: Celsius,
        /// The observed reading.
        value: Celsius,
    },
}

/// Safety escalation levels, ordered least to most severe.
///
/// Escalation is monotone: once a level is reached, only higher levels can
/// follow. The daemon does not auto-recover from [`Escalation::SafeHigh`] or
/// [`Escalation::ReleaseAll`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Escalation {
    /// Log a warning; take no hardware action.
    Warn,
    /// Force every channel to a safe-high duty.
    SafeHigh,
    /// Release every channel back to motherboard automatic control.
    ReleaseAll,
}

/// The health data the control loop sends to the monitor each tick.
#[derive(Debug, Clone)]
pub struct Heartbeat {
    /// Monotonically increasing tick counter; gaps indicate missed ticks.
    pub tick_number: u64,
    /// When this heartbeat was generated.
    pub at: Instant,
    /// Consecutive read failures per sensor (`0` = healthy this tick).
    pub sensor_miss_counts: HashMap<SensorId, u32>,
    /// Most-recent tachometer reading per group (`None` = no tach).
    pub tach_readings: HashMap<GroupId, Option<Rpm>>,
    /// Current commanded duty per group.
    pub current_duties: HashMap<GroupId, DutyCycle>,
    /// Current raw sensor readings, for hard-limit checking.
    pub sensor_values: HashMap<SensorId, Celsius>,
}

impl Heartbeat {
    /// An empty heartbeat stamped `at`, used when the monitor must evaluate a
    /// watchdog timeout before any real heartbeat has arrived.
    #[must_use]
    pub fn empty(at: Instant) -> Self {
        Self {
            tick_number: 0,
            at,
            sensor_miss_counts: HashMap::new(),
            tach_readings: HashMap::new(),
            current_duties: HashMap::new(),
            sensor_values: HashMap::new(),
        }
    }
}

/// Tuning parameters for the safety monitor.
#[derive(Debug, Clone)]
pub struct SafetyConfig {
    /// Consecutive sensor read failures before escalating to `SafeHigh`.
    pub max_consecutive_sensor_failures: u32,
    /// Time without a heartbeat before escalating to `SafeHigh`, milliseconds.
    pub watchdog_timeout_ms: u64,
    /// Duty applied to every channel on a `SafeHigh` escalation.
    pub safe_high_duty: DutyCycle,
    /// Per-sensor hard panic thresholds; crossing one triggers `ReleaseAll`.
    pub hard_limits: HashMap<SensorId, Celsius>,
    /// How long a fan may read zero RPM (above the stall floor) before a
    /// `Warn` is raised.
    pub stall_tolerance_secs: u32,
    /// Duty at or below which a zero tach is not treated as a stall.
    pub stall_floor: DutyCycle,
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            max_consecutive_sensor_failures: 5,
            watchdog_timeout_ms: 5000,
            // ~70% duty — clearly audible but safe.
            safe_high_duty: DutyCycle(180),
            hard_limits: HashMap::new(),
            stall_tolerance_secs: 10,
            stall_floor: DutyCycle(40),
        }
    }
}
