//! Configuration subsystem: load, validate, and live-reload the user's
//! configuration.
//!
//! The TOML file is parsed into a raw [`schema::RawConfig`], then [`validate`]
//! converts it into a fully-typed, internally-consistent [`Config`]. Invalid
//! configurations are rejected before they can reach any hardware.

mod schema;
mod validate;

use std::path::{Path, PathBuf};
use std::time::Duration;

use indexmap::IndexMap;

use crate::control::ResponseCurve;
use crate::sensor::{self, SensorDescriptor, SensorSpec};
use crate::types::{Celsius, DutyCycle, GroupId, PwmMode};

use validate::{check_order, validate};

/// Errors produced while loading or validating configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The config file could not be read.
    #[error("I/O error reading config: {0}")]
    Io(#[from] std::io::Error),

    /// The config file is not valid TOML.
    #[error("TOML parse error: {0}")]
    Parse(#[from] toml::de::Error),

    /// An alias maps to a sensor ID that no hardware sensor provides.
    #[error(
        "sensor alias '{alias}' maps to unknown sensor ID '{id}' \
         (run `smartfansctl sensors` to list the IDs on this machine)"
    )]
    UnknownSensorAlias {
        /// The alias as written in `[sensors]`.
        alias: String,
        /// The sensor ID it maps to.
        id: String,
    },

    /// A sensor's `stuck_after_secs` is zero.
    #[error("sensor '{alias}': stuck_after_secs must be > 0 (omit it to disable the check)")]
    InvalidStuckAfter {
        /// The sensor's alias.
        alias: String,
    },

    /// A fan group's floor is not below its ceiling.
    #[error("fan group '{group}': floor ({floor}) must be less than ceiling ({ceiling})")]
    FloorAboveCeiling {
        /// The offending group.
        group: String,
        /// The configured floor.
        floor: u8,
        /// The configured ceiling.
        ceiling: u8,
    },

    /// A fan group cools a sensor that is not defined.
    #[error("fan group '{group}' cools '{sensor}', which is not in [sensors]")]
    UndefinedSensor {
        /// The fan group.
        group: String,
        /// The unknown name.
        sensor: String,
    },

    /// A fan group cools nothing.
    #[error("fan group '{group}' cools nothing: list its sensors in `cools`")]
    CoolsNothing {
        /// The fan group.
        group: String,
    },

    /// A sensor's temperatures are out of order.
    #[error(
        "sensor '{sensor}': target ({target}°C), ceiling ({ceiling}°C) and limit \
         ({limit}°C) must increase in that order"
    )]
    TemperatureOrder {
        /// The sensor's name.
        sensor: String,
        /// Where the fans leave their floor.
        target: f32,
        /// Where they reach their ceiling.
        ceiling: f32,
        /// Where the part is at risk.
        limit: f32,
    },

    /// Nobody said how hot a part may get.
    #[error("sensor '{sensor}': its driver reports no critical temperature, so set limit_c")]
    NoLimit {
        /// The sensor's name.
        sensor: String,
    },

    /// A weight is outside `(0.0, 1.0]`.
    #[error(
        "fan group '{group}' cools '{sensor}' with weight {weight}, which must be in (0.0, 1.0]"
    )]
    InvalidWeight {
        /// The fan group.
        group: String,
        /// The sensor.
        sensor: String,
        /// The offending weight.
        weight: f32,
    },

    /// A fan group has a non-positive slew rate.
    #[error("slew rate must be positive; got {rate} for group '{group}'")]
    InvalidSlewRate {
        /// The offending group.
        group: String,
        /// The non-positive rate.
        rate: f32,
    },

    /// A fan group has a zero dwell time.
    #[error("dwell_secs must be > 0 for group '{group}'")]
    InvalidDwellSecs {
        /// The offending group.
        group: String,
    },

    /// A piecewise curve is malformed.
    #[error(
        "piecewise curve for sensor '{sensor}' breakpoints must be sorted by \
         temp_c ascending and have at least 2 points"
    )]
    InvalidPiecewiseCurve {
        /// The sensor's name.
        sensor: String,
    },

    /// A number is outside the range in which the daemon is safe.
    #[error("{field} is {value}, but must be {allowed}")]
    OutOfRange {
        /// The setting, with enough context to find it.
        field: String,
        /// The configured value.
        value: f64,
        /// Human-readable bounds.
        allowed: &'static str,
    },

    /// Two entries claim something only one may have.
    #[error("{0} is used more than once")]
    Duplicate(String),

    /// A fan group lists no PWM channels.
    #[error("fan group '{group}' has no channels")]
    EmptyGroup {
        /// The offending group.
        group: String,
    },

    /// The configuration would control nothing.
    #[error("no [[fan_group]] is defined, so there is nothing to control")]
    NoGroups,

    /// `max_consecutive_failures` is zero.
    #[error("max_consecutive_failures must be > 0")]
    InvalidMaxFailures,
}

/// A fully parsed and validated configuration.
///
/// All cross-references (sensor aliases, group IDs) are resolved and all
/// invariants checked. Constructed only by [`load`] or [`parse`].
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Daemon-wide settings.
    pub daemon: DaemonConfig,
    /// Failure thresholds.
    pub safety: SafetySettings,
    /// Telemetry files.
    pub telemetry: TelemetryConfig,
    /// Sensors by name, in declaration order.
    pub sensors: IndexMap<String, SensorConfig>,
    /// Fan groups, keyed by ID, in declaration order.
    pub fan_groups: IndexMap<GroupId, FanGroupConfig>,
}

/// Daemon-wide settings from the `[daemon]` table.
#[derive(Debug, Clone, PartialEq)]
pub struct DaemonConfig {
    /// Control-loop interval, milliseconds.
    pub poll_interval_ms: u64,
    /// Consecutive control-loop failures before the supervisor gives up.
    pub max_consecutive_failures: u32,
    /// Seconds to wait at start-up for configured chips and sensors.
    pub hardware_wait_secs: u32,
    /// Unix-domain socket path for IPC.
    pub ipc_socket_path: PathBuf,
}

/// Failure thresholds from the `[safety]` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafetySettings {
    /// Consecutive failed reads before a sensor counts as lost.
    pub max_sensor_misses: u32,
    /// Longest acceptable silence from the control loop.
    pub heartbeat_timeout: Duration,
    /// How long a driven fan may read 0 RPM.
    pub stall_tolerance: Duration,
}

/// Files the daemon reports to, from the `[telemetry]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelemetryConfig {
    /// Log of every tick, as CSV.
    pub csv_path: Option<PathBuf>,
    /// Metrics file for node_exporter's textfile collector.
    pub prometheus_textfile: Option<PathBuf>,
}

/// One configured fan group.
#[derive(Debug, Clone, PartialEq)]
pub struct FanGroupConfig {
    /// Group identifier.
    pub id: GroupId,
    /// PWM channels driven together (resolved to paths at daemon startup).
    pub channels: Vec<ChannelSpec>,
    /// What its airflow cools. Only whoever built the machine knows.
    pub cools: Vec<Cooling>,
    /// Optional tachometer channel for health monitoring.
    pub tach_channel: Option<TachChannel>,
    /// How the headers drive their fans, if not as the firmware set them.
    pub pwm_mode: Option<PwmMode>,
    /// Minimum duty cycle.
    pub floor: DutyCycle,
    /// Maximum duty cycle.
    pub ceiling: DutyCycle,
    /// Normal-operation slew rate, PWM steps per second.
    pub slew_normal: f32,
    /// Emergency slew rate, PWM steps per second.
    pub slew_emergency: f32,
    /// Seconds to rest after a change.
    pub dwell_secs: u32,
}

/// A name-based PWM channel reference, resolved to a `PwmChannel` at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSpec {
    /// hwmon chip name (the chip's `name` file contents).
    pub hwmon_chip: String,
    /// PWM index — the `N` in `pwmN`.
    pub pwm_index: u8,
}

/// A name-based tachometer channel reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TachChannel {
    /// hwmon chip name (the chip's `name` file contents).
    pub hwmon_chip: String,
    /// Fan index — the `N` in `fanN_input`.
    pub fan_index: u8,
}

/// A sensor, and how hot what it measures may get.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorConfig {
    /// Which sensor, and how to read it.
    pub spec: SensorSpec,
    /// Where the part is at risk, from the file or from its driver.
    pub limit_c: Option<Celsius>,
    /// Where the fans leave their floor, if not the default.
    pub target_c: Option<Celsius>,
    /// Where the fans reach their ceiling, if not the default.
    pub ceiling_c: Option<Celsius>,
    /// How demand grows between target and ceiling.
    pub curve: ResponseCurve,
    /// How long to average over. The ceiling and the limit go by the reading
    /// itself.
    pub average: Duration,
    /// How far the average must move before the fans may, degrees Celsius.
    pub hysteresis_c: f32,
}

/// The temperatures that decide what the fans do about a sensor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    /// Up to here, the fans stay at their floor.
    pub target: Celsius,
    /// From here on, they go to their ceiling quickly.
    pub ceiling: Celsius,
    /// Reaching this forces every fan to full speed until a restart.
    pub limit: Celsius,
}

/// Distance from the limit at which fans reach their ceiling.
const CEILING_MARGIN: f32 = 8.0;
/// Distance from the ceiling at which fans leave their floor. Wide, because a
/// gentle slope is what keeps them steady.
const TARGET_MARGIN: f32 = 17.0;
/// Assumed for a sensor that is missing and so cannot report its own limit.
const CAUTIOUS_LIMIT: f32 = 80.0;
/// Critical temperatures worth believing. Some firmware reports 0 or 65261.
const PLAUSIBLE_LIMIT_C: std::ops::RangeInclusive<f32> = 50.0..=130.0;

impl SensorConfig {
    /// The temperatures in force.
    #[must_use]
    pub fn thresholds(&self) -> Thresholds {
        let limit = self.limit_c.unwrap_or_else(|| {
            let above_ceiling = self.ceiling_c.map_or(0.0, |ceiling| ceiling.0 + 5.0);
            Celsius(CAUTIOUS_LIMIT.max(above_ceiling))
        });
        let ceiling = self.ceiling_c.unwrap_or(Celsius(limit.0 - CEILING_MARGIN));
        let target = self.target_c.unwrap_or(Celsius(ceiling.0 - TARGET_MARGIN));
        Thresholds {
            target,
            ceiling,
            limit,
        }
    }
}

/// A sensor that a fan group cools.
#[derive(Debug, Clone, PartialEq)]
pub struct Cooling {
    /// The sensor's name.
    pub sensor: String,
    /// Share of the sensor's demand the group answers, in `(0.0, 1.0]`.
    pub weight: f32,
}

impl Config {
    /// Verify that every aliased sensor ID is present among `available`.
    ///
    /// Run at daemon startup against the sensors reported by
    /// `SensorSource::discover`; the pure [`validate`] step cannot check this
    /// because it has no hardware access.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::UnknownSensorAlias`] for the first alias whose
    /// sensor ID is not available.
    pub fn validate_sensor_ids(&self, available: &[SensorDescriptor]) -> Result<(), ConfigError> {
        for (alias, sensor) in &self.sensors {
            let id = &sensor.spec.id;
            if sensor::find(available, id).is_none() {
                return Err(ConfigError::UnknownSensorAlias {
                    alias: alias.clone(),
                    id: id.0.clone(),
                });
            }
        }
        Ok(())
    }

    /// The sensors some group cools. The others are never read, so naming a
    /// disk does not keep it awake.
    pub fn cooled_sensors(&self) -> impl Iterator<Item = (&String, &SensorConfig)> {
        self.sensors.iter().filter(|(name, _)| {
            let mut edges = self.fan_groups.values().flat_map(|group| &group.cools);
            edges.any(|cooling| cooling.sensor == **name)
        })
    }

    /// Use the critical temperature a sensor's driver reports wherever the file
    /// does not say.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::NoLimit`] if a sensor that is present reports
    /// none, or [`ConfigError::TemperatureOrder`] if what it reports contradicts
    /// the file.
    pub fn adopt_reported_limits(
        &mut self,
        available: &[SensorDescriptor],
    ) -> Result<(), ConfigError> {
        let cooled: Vec<_> = self
            .cooled_sensors()
            .map(|(name, _)| name.clone())
            .collect();
        for name in cooled {
            let Some(config) = self.sensors.get_mut(&name) else {
                continue;
            };
            // A missing sensor is dealt with when it cannot be read.
            let Some(found) = sensor::find(available, &config.spec.id) else {
                continue;
            };
            if config.limit_c.is_none() {
                let reported = found.limits.crit;
                config.limit_c = reported.filter(|crit| PLAUSIBLE_LIMIT_C.contains(&crit.0));
                if config.limit_c.is_none() {
                    return Err(ConfigError::NoLimit { sensor: name });
                }
            }
            check_order(&name, config)?;
        }
        Ok(())
    }
}

/// Parse and validate a configuration from TOML text.
///
/// # Errors
///
/// Returns [`ConfigError::Parse`] for malformed TOML, or any validation error.
pub fn parse(toml_text: &str) -> Result<Config, ConfigError> {
    let raw: schema::RawConfig = toml::from_str(toml_text)?;
    validate(raw)
}

/// Load and validate a configuration from a TOML file.
///
/// # Errors
///
/// Returns [`ConfigError::Io`] if the file cannot be read, or any parse or
/// validation error.
pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let text = std::fs::read_to_string(path)?;
    parse(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensor::{MockHwmonSource, SensorSource as _};
    use crate::types::SensorId;
    use std::io::Write;

    const MINIMAL: &str = r#"
[daemon]
[sensors]
cpu = "k10temp:Tctl"
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
"#;

    #[test]
    fn parse_accepts_a_minimal_config() {
        let config = parse(MINIMAL).expect("parse");
        assert_eq!(config.daemon.poll_interval_ms, 1000);
        assert_eq!(config.fan_groups.len(), 1);
        let cpu = &config.sensors["cpu"];
        assert_eq!(cpu.spec.id, SensorId::from("k10temp:Tctl"));
    }

    #[test]
    fn parse_rejects_malformed_toml() {
        assert!(matches!(
            parse("this is not toml ="),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn load_reports_missing_file() {
        let err = load(Path::new("/nonexistent/smartfans.toml"));
        assert!(matches!(err, Err(ConfigError::Io(_))));
    }

    #[test]
    fn load_reads_a_file_from_disk() {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        file.write_all(MINIMAL.as_bytes()).expect("write");
        file.flush().expect("flush");
        let config = load(file.path()).expect("load");
        assert_eq!(config.fan_groups.len(), 1);
    }

    #[test]
    fn validate_sensor_ids_detects_missing_hardware() {
        let config = parse(MINIMAL).expect("parse");
        let available = |id| {
            MockHwmonSource::from_static(&[(id, 40.0)])
                .discover()
                .expect("discover")
        };
        config
            .validate_sensor_ids(&available("k10temp:Tctl"))
            .expect("all present");
        assert!(matches!(
            config.validate_sensor_ids(&available("other:sensor")),
            Err(ConfigError::UnknownSensorAlias { .. }),
        ));
    }

    #[test]
    fn thresholds_follow_from_the_limit_the_driver_reports() {
        let mut sensors = MockHwmonSource::from_static(&[("k10temp:Tctl", 40.0)])
            .discover()
            .expect("discover");
        let mut config = parse(MINIMAL).expect("parse");
        assert!(matches!(
            config.adopt_reported_limits(&sensors),
            Err(ConfigError::NoLimit { .. }),
        ));
        sensors[0].limits.crit = Some(Celsius(65_261.85));
        assert!(config.adopt_reported_limits(&sensors).is_err());

        sensors[0].limits.crit = Some(Celsius(95.0));
        config.adopt_reported_limits(&sensors).expect("adopt");
        let found = config.sensors["cpu"].thresholds();
        let temperatures = (found.target.0, found.ceiling.0, found.limit.0);
        assert_eq!(temperatures, (70.0, 87.0, 95.0));
    }

    #[test]
    fn a_reported_limit_that_contradicts_the_file_is_an_error() {
        let mut sensors = MockHwmonSource::from_static(&[("k10temp:Tctl", 40.0)])
            .discover()
            .expect("discover");
        sensors[0].limits.crit = Some(Celsius(85.0));
        let hot = r#"cpu = { id = "k10temp:Tctl", ceiling_c = 90 }"#;
        let toml = MINIMAL.replace(r#"cpu = "k10temp:Tctl""#, hot);
        assert!(matches!(
            parse(&toml).expect("parse").adopt_reported_limits(&sensors),
            Err(ConfigError::TemperatureOrder { .. }),
        ));
    }

    #[test]
    fn raw_config_round_trips_through_toml() {
        let raw: schema::RawConfig = toml::from_str(MINIMAL).expect("parse raw");
        let config1 = validate(raw.clone()).expect("validate");
        let reserialized = toml::to_string(&raw).expect("serialize");
        let raw2: schema::RawConfig = toml::from_str(&reserialized).expect("reparse");
        let config2 = validate(raw2).expect("revalidate");
        assert_eq!(config1, config2);
    }
}
