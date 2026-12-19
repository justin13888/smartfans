//! Configuration subsystem: load, validate, and live-reload the user's
//! configuration.
//!
//! The TOML file is parsed into a raw [`schema::RawConfig`], then [`validate`]
//! converts it into a fully-typed, internally-consistent [`Config`]. Invalid
//! configurations are rejected before they can reach any hardware.

mod schema;
mod validate;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use notify::Watcher as _;
use tokio::sync::watch;

use crate::control::ResponseCurve;
use crate::sensor::{self, SensorDescriptor, SensorSpec};
use crate::types::{Celsius, DutyCycle, GroupId, SensorId};

use validate::validate;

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

    /// A rule references a sensor alias that is not defined.
    #[error("rule references sensor alias '{alias}' not defined in [sensors]")]
    UndefinedSensorInRule {
        /// The undefined alias.
        alias: String,
    },

    /// A rule references a fan group that does not exist.
    #[error("rule for sensor '{sensor}' references unknown fan group '{group}'")]
    UndefinedGroup {
        /// The rule's sensor alias.
        sensor: String,
        /// The unknown group name.
        group: String,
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

    /// A rule's target temperature is not below its ceiling temperature.
    #[error(
        "rule for sensor '{sensor}': target_c ({target}) must be less than \
         ceiling_c ({ceiling})"
    )]
    TargetAboveCeiling {
        /// The rule's sensor alias.
        sensor: String,
        /// The configured target.
        target: f32,
        /// The configured ceiling.
        ceiling: f32,
    },

    /// A rule's hard limit is not above its ceiling temperature.
    #[error(
        "rule for sensor '{sensor}': hard_limit_c ({limit}) must be greater \
         than ceiling_c ({ceiling})"
    )]
    HardLimitBelowCeiling {
        /// The rule's sensor alias.
        sensor: String,
        /// The configured hard limit.
        limit: f32,
        /// The configured ceiling.
        ceiling: f32,
    },

    /// A fan group is not referenced by any rule.
    #[error(
        "fan group '{group}' has no rules pointing to it — all groups must be \
         referenced by at least one rule (to declare an intentionally-\
         uncontrolled group, add a no-op rule)"
    )]
    UnreferencedGroup {
        /// The unreferenced group.
        group: String,
    },

    /// A secondary group weight is outside `(0.0, 1.0]`.
    #[error("secondary group weight {weight} must be in (0.0, 1.0]")]
    InvalidWeight {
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
        /// The rule's sensor alias.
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
    #[error("no [[rule]] is defined, so there is nothing to control")]
    NoRules,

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
    /// Sensors by alias, in declaration order.
    pub sensors: IndexMap<String, SensorSpec>,
    /// Fan groups, keyed by ID, in declaration order.
    pub fan_groups: IndexMap<GroupId, FanGroupConfig>,
    /// Rules in declaration order.
    pub rules: Vec<RuleConfig>,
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
    /// Optional path to append a telemetry CSV.
    pub telemetry_csv_path: Option<PathBuf>,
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

/// One configured fan group.
#[derive(Debug, Clone, PartialEq)]
pub struct FanGroupConfig {
    /// Group identifier.
    pub id: GroupId,
    /// PWM channels driven together (resolved to paths at daemon startup).
    pub channels: Vec<ChannelSpec>,
    /// Optional tachometer channel for health monitoring.
    pub tach_channel: Option<TachChannel>,
    /// Minimum duty cycle.
    pub floor: DutyCycle,
    /// Maximum duty cycle.
    pub ceiling: DutyCycle,
    /// Normal-operation slew rate, PWM steps per second.
    pub slew_normal: f32,
    /// Emergency slew rate, PWM steps per second.
    pub slew_emergency: f32,
    /// Minimum seconds between duty changes.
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

/// One configured control rule.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleConfig {
    /// The sensor alias as written in the TOML (kept for error messages).
    pub sensor_alias: String,
    /// Resolved sensor ID.
    pub sensor_id: SensorId,
    /// Temperature below which the fan group stays at its floor.
    pub target_c: Celsius,
    /// Temperature at which the fan group reaches its ceiling.
    pub ceiling_c: Celsius,
    /// Response curve between target and ceiling.
    pub curve: ResponseCurve,
    /// Hysteresis deadband, degrees Celsius.
    pub hysteresis_c: f32,
    /// Optional hard panic threshold (always above `ceiling_c`).
    pub hard_limit_c: Option<Celsius>,
    /// Fan group receiving this rule's full demand.
    pub primary: GroupId,
    /// Optional fan group receiving a weighted fraction of the demand.
    pub secondary: Option<SecondaryGroup>,
}

/// The optional secondary fan group of a rule.
#[derive(Debug, Clone, PartialEq)]
pub struct SecondaryGroup {
    /// Secondary fan group identifier.
    pub group: GroupId,
    /// Demand weight, in `(0.0, 1.0]`.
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
        for (alias, SensorSpec { id, .. }) in &self.sensors {
            if sensor::find(available, id).is_none() {
                return Err(ConfigError::UnknownSensorAlias {
                    alias: alias.clone(),
                    id: id.0.clone(),
                });
            }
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

/// Watch a config file and reload it on modification.
///
/// Returns a [`watch::Receiver`] that always holds the latest *valid*
/// configuration: if a reload produces an invalid config the error is logged
/// and the previous config is retained.
///
/// # Errors
///
/// Returns [`ConfigError::Io`] if the filesystem watch cannot be established.
pub fn watch(
    path: PathBuf,
    initial: Arc<Config>,
) -> Result<watch::Receiver<Arc<Config>>, ConfigError> {
    let (tx, rx) = watch::channel(initial);
    let reload_path = path.clone();

    let mut watcher =
        notify::recommended_watcher(move |result: notify::Result<notify::Event>| match result {
            Ok(event) if event.kind.is_modify() || event.kind.is_create() => {
                apply_reload(&reload_path, &tx);
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "config file watch error");
            }
        })
        .map_err(watch_error)?;
    watcher
        .watch(&path, notify::RecursiveMode::NonRecursive)
        .map_err(watch_error)?;

    // The watcher (and its background thread) must outlive the returned
    // receiver. Leaking it is intentional: config watching runs for the
    // entire lifetime of the process.
    std::mem::forget(watcher);
    Ok(rx)
}

/// Reload the config at `path` and publish it, keeping the previous config on
/// failure. Extracted from [`watch`] so the reload logic is testable without
/// the filesystem-watch machinery.
fn apply_reload(path: &Path, tx: &watch::Sender<Arc<Config>>) {
    match load(path) {
        Ok(config) => {
            tracing::info!(path = %path.display(), "configuration reloaded");
            let _ = tx.send(Arc::new(config));
        }
        Err(err) => tracing::warn!(
            error = %err,
            path = %path.display(),
            "config reload failed; keeping previous configuration",
        ),
    }
}

/// Map a filesystem-watch error into a [`ConfigError`].
fn watch_error(err: notify::Error) -> ConfigError {
    ConfigError::Io(std::io::Error::other(err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sensor::{MockHwmonSource, SensorSource as _};
    use std::io::Write;

    const MINIMAL: &str = r#"
[daemon]
[sensors]
cpu = "k10temp:Tctl"
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30
[[rule]]
sensor = "cpu"
target_c = 75.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front"
"#;

    #[test]
    fn parse_accepts_a_minimal_config() {
        let config = parse(MINIMAL).expect("parse");
        assert_eq!(config.daemon.poll_interval_ms, 1000);
        assert_eq!(config.fan_groups.len(), 1);
        assert_eq!(config.rules.len(), 1);
        assert_eq!(config.sensors["cpu"].id, SensorId::from("k10temp:Tctl"),);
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
        assert_eq!(config.rules.len(), 1);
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
    fn raw_config_round_trips_through_toml() {
        let raw: schema::RawConfig = toml::from_str(MINIMAL).expect("parse raw");
        let config1 = validate(raw.clone()).expect("validate");
        let reserialized = toml::to_string(&raw).expect("serialize");
        let raw2: schema::RawConfig = toml::from_str(&reserialized).expect("reparse");
        let config2 = validate(raw2).expect("revalidate");
        assert_eq!(config1, config2);
    }

    #[tokio::test]
    async fn watch_reloads_on_file_change() {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        file.write_all(MINIMAL.as_bytes()).expect("write");
        file.flush().expect("flush");

        let initial = Arc::new(load(file.path()).expect("load"));
        let mut rx = watch(file.path().to_path_buf(), initial).expect("watch");

        // Overwrite with a config that uses a different poll interval.
        let updated = MINIMAL.replace("[daemon]", "[daemon]\npoll_interval_ms = 500");
        std::fs::write(file.path(), updated).expect("rewrite");

        // The watcher is eventually-consistent: a read that races a mid-write
        // file can deliver an intermediate config, so wait for the final one.
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if rx.borrow().daemon.poll_interval_ms == 500 {
                    break;
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        assert!(observed.is_ok(), "watcher did not observe the new config");
        assert_eq!(rx.borrow().daemon.poll_interval_ms, 500);
    }

    #[test]
    fn apply_reload_keeps_previous_config_on_invalid_file() {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        file.write_all(MINIMAL.as_bytes()).expect("write");
        file.flush().expect("flush");
        let initial = Arc::new(load(file.path()).expect("load"));
        let (tx, rx) = watch::channel(initial);

        std::fs::write(file.path(), "garbage = =").expect("rewrite");
        apply_reload(file.path(), &tx);
        // The receiver still holds the original, valid config.
        assert_eq!(rx.borrow().rules.len(), 1);
    }
}
