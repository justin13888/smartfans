//! Raw TOML deserialization structs.
//!
//! These mirror the on-disk schema exactly. [`super::validate`] converts a
//! [`RawConfig`] into a validated [`super::Config`]. They derive `Serialize`
//! so a config can be round-tripped back to TOML text.

use std::path::PathBuf;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::control::ResponseCurve;
use crate::types::PwmMode;

/// Top-level raw configuration, deserialized straight from the TOML file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawConfig {
    /// The `[daemon]` table.
    #[serde(default)]
    pub daemon: RawDaemon,
    /// The `[safety]` table.
    #[serde(default)]
    pub safety: RawSafety,
    /// The `[telemetry]` table.
    #[serde(default)]
    pub telemetry: RawTelemetry,
    /// The `[sensors]` table: alias → sensor.
    #[serde(default)]
    pub sensors: IndexMap<String, RawSensor>,
    /// The `[[fan_group]]` array.
    #[serde(default)]
    pub fan_group: Vec<RawFanGroup>,
}

/// A `[sensors]` entry: a bare ID, or a table with options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "expected a sensor ID or a table with `id` and optionally `limit_c`, `target_c`, `ceiling_c`, `curve`, `hysteresis_c`, `average_secs`, `poll_secs` and `stuck_after_secs`"
)]
pub(crate) enum RawSensor {
    /// `cpu = "k10temp:Tctl"`
    Id(String),
    /// `disk = { id = "drivetemp:temp1", poll_secs = 60 }`
    Detailed(RawSensorDetail),
}

/// The table form of a `[sensors]` entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawSensorDetail {
    /// Sensor ID.
    pub id: String,
    /// Temperature at which the part is at risk, if its driver reports none or
    /// a wrong one.
    #[serde(default)]
    pub limit_c: Option<f32>,
    /// Temperature up to which the fans stay at their floor.
    #[serde(default)]
    pub target_c: Option<f32>,
    /// Temperature at which the fans reach their ceiling.
    #[serde(default)]
    pub ceiling_c: Option<f32>,
    /// How demand grows between target and ceiling.
    #[serde(default)]
    pub curve: Option<ResponseCurve>,
    /// How far the average must move before the fans may, degrees Celsius.
    #[serde(default)]
    pub hysteresis_c: Option<f32>,
    /// Seconds between hardware reads.
    #[serde(default)]
    pub poll_secs: Option<u32>,
    /// Seconds to average over, so that short spikes do not move the fans.
    #[serde(default)]
    pub average_secs: Option<u32>,
    /// Seconds without any change before the sensor counts as failed.
    #[serde(default)]
    pub stuck_after_secs: Option<u32>,
}

impl RawSensor {
    /// The entry with every option spelled out.
    pub fn detail(&self) -> RawSensorDetail {
        match self {
            Self::Id(id) => RawSensorDetail {
                id: id.clone(),
                limit_c: None,
                target_c: None,
                ceiling_c: None,
                curve: None,
                hysteresis_c: None,
                poll_secs: None,
                average_secs: None,
                stuck_after_secs: None,
            },
            Self::Detailed(detail) => detail.clone(),
        }
    }
}

/// The `[daemon]` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct RawDaemon {
    /// Control-loop interval, milliseconds.
    pub poll_interval_ms: u64,
    /// Consecutive control-loop failures before the supervisor gives up.
    pub max_consecutive_failures: u32,
    /// How long to wait at start-up for configured chips and sensors.
    pub hardware_wait_secs: u32,
    /// Unix-domain socket path for IPC.
    pub ipc_socket_path: PathBuf,
}

impl Default for RawDaemon {
    fn default() -> Self {
        Self {
            poll_interval_ms: 1000,
            max_consecutive_failures: 5,
            hardware_wait_secs: 60,
            ipc_socket_path: PathBuf::from("/run/smartfans/sock"),
        }
    }
}

/// The `[safety]` table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct RawSafety {
    /// Consecutive failed reads before a sensor counts as lost.
    pub max_sensor_misses: u32,
    /// Seconds of silence from the control loop before it counts as hung.
    pub heartbeat_timeout_secs: u32,
    /// Seconds a driven fan may read 0 RPM before a warning.
    pub stall_tolerance_secs: u32,
}

impl Default for RawSafety {
    fn default() -> Self {
        Self {
            max_sensor_misses: 5,
            heartbeat_timeout_secs: 5,
            stall_tolerance_secs: 10,
        }
    }
}

/// The `[telemetry]` table.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct RawTelemetry {
    /// Log of every tick, as CSV.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csv_path: Option<PathBuf>,
    /// Metrics file for node_exporter's textfile collector.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prometheus_textfile: Option<PathBuf>,
}

/// One `[[fan_group]]` entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawFanGroup {
    /// Unique group identifier.
    pub id: String,
    /// PWM channels driven together.
    pub channels: Vec<RawChannel>,
    /// The sensors this group's airflow cools.
    pub cools: Vec<RawCooling>,
    /// Optional tachometer channel for health monitoring.
    #[serde(default)]
    pub tach_channel: Option<RawTachChannel>,
    /// How the headers drive their fans, if not as the firmware set them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pwm_mode: Option<PwmMode>,
    /// Minimum duty cycle (PWM 0-255).
    #[serde(default = "default_floor")]
    pub floor: u8,
    /// Maximum duty cycle (PWM 0-255).
    #[serde(default = "default_ceiling")]
    pub ceiling: u8,
    /// Normal-operation slew rate, PWM steps per second.
    #[serde(default = "default_slew_normal")]
    pub slew_normal: f32,
    /// Emergency slew rate, PWM steps per second.
    #[serde(default = "default_slew_emergency")]
    pub slew_emergency: f32,
    /// Seconds to rest after a change.
    #[serde(default = "default_dwell_secs")]
    pub dwell_secs: u32,
}

/// Every common fan still turns at this duty, and is quiet.
fn default_floor() -> u8 {
    60
}

/// Full speed.
fn default_ceiling() -> u8 {
    255
}

/// Slow enough that nobody notices a change: 100 seconds from floor to ceiling.
fn default_slew_normal() -> f32 {
    2.0
}

/// Four seconds from floor to ceiling.
fn default_slew_emergency() -> f32 {
    50.0
}

/// Long enough to see what a change did.
fn default_dwell_secs() -> u32 {
    30
}

/// One PWM channel reference inside a fan group.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawChannel {
    /// hwmon chip name (the `name` file's contents).
    pub hwmon: String,
    /// PWM index — the `N` in `pwmN`.
    pub pwm: u8,
}

/// A tachometer channel reference.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawTachChannel {
    /// hwmon chip name (the `name` file's contents).
    pub hwmon: String,
    /// Fan index — the `N` in `fanN_input`.
    pub fan: u8,
}

/// One entry of a fan group's `cools`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "expected a sensor's name or a table with `sensor` and `weight`"
)]
pub(crate) enum RawCooling {
    /// `cools = ["cpu"]`
    Sensor(String),
    /// `cools = [{ sensor = "cpu", weight = 0.5 }]`
    Weighted(RawWeightedCooling),
}

/// The table form of a `cools` entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawWeightedCooling {
    /// Name from `[sensors]`.
    pub sensor: String,
    /// Share of the sensor's demand this group answers, in `(0.0, 1.0]`.
    pub weight: f32,
}
