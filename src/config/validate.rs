//! Validation: convert a raw [`RawConfig`] into a checked [`Config`].
//!
//! Every cross-reference is resolved and every invariant enforced before an
//! `Ok(Config)` is returned.

use std::collections::HashSet;
use std::time::Duration;

use indexmap::IndexMap;

use crate::control::ResponseCurve;
use crate::sensor::SensorSpec;
use crate::types::{Celsius, DutyCycle, GroupId, SensorId};

use super::schema::{RawConfig, RawCooling, RawSafety};
use super::{
    ChannelSpec, Config, ConfigError, Cooling, DaemonConfig, FanGroupConfig, SafetySettings,
    SensorConfig, TachChannel, TelemetryConfig,
};

/// Lowest permitted floor. Most fans stall somewhat above this; a group that
/// may stop entirely gives no airflow when a sensor lies.
const MIN_FLOOR: u8 = 20;
/// Control-loop interval bounds. The upper one keeps two ticks inside the
/// safety monitor's heartbeat deadline.
const POLL_INTERVAL_MS: std::ops::RangeInclusive<u64> = 100..=2_000;
/// The unit's `TimeoutStartSec=` must be longer than this.
const MAX_HARDWARE_WAIT_SECS: u32 = 300;
/// Temperatures a sensor may be given.
const TEMPERATURE_C: std::ops::RangeInclusive<f32> = 0.0..=150.0;
/// A wider deadband than this would hide a real rise.
const HYSTERESIS_C: std::ops::RangeInclusive<f32> = 0.0..=15.0;

/// Sensors jitter by about a degree.
const DEFAULT_HYSTERESIS_C: f32 = 2.0;
/// Seconds a sensor is averaged over unless its entry says otherwise. A CPU
/// jumps 20 °C for a few seconds many times an hour, and no fan needs to follow.
const DEFAULT_AVERAGE_SECS: u32 = 30;
/// A longer average would leave everything below the ceiling to chance.
const MAX_AVERAGE_SECS: u32 = 600;

/// Validate a raw config, producing a fully-resolved [`Config`].
///
/// # Errors
///
/// Returns the first [`ConfigError`] encountered.
pub(super) fn validate(raw: RawConfig) -> Result<Config, ConfigError> {
    let daemon = validate_daemon(&raw)?;
    let safety = validate_safety(&raw.safety)?;
    let fan_groups = validate_fan_groups(&raw)?;
    let sensors = validate_sensors(&raw)?;
    check_edges(&fan_groups, &sensors)?;

    Ok(Config {
        daemon,
        safety,
        telemetry: TelemetryConfig {
            csv_path: raw.telemetry.csv_path.clone(),
            prometheus_textfile: raw.telemetry.prometheus_textfile.clone(),
        },
        sensors,
        fan_groups,
    })
}

/// Validate and convert the `[sensors]` table.
fn validate_sensors(raw: &RawConfig) -> Result<IndexMap<String, SensorConfig>, ConfigError> {
    let mut ids = HashSet::new();
    raw.sensors
        .iter()
        .map(|(alias, sensor)| {
            let detail = sensor.detail();
            if !ids.insert(detail.id.clone()) {
                return Err(ConfigError::Duplicate(format!("sensor '{}'", detail.id)));
            }
            if detail.stuck_after_secs == Some(0) {
                return Err(ConfigError::InvalidStuckAfter {
                    alias: alias.clone(),
                });
            }
            let average = detail.average_secs.unwrap_or(DEFAULT_AVERAGE_SECS);
            if average > MAX_AVERAGE_SECS {
                return Err(ConfigError::OutOfRange {
                    field: format!("average_secs of sensor '{alias}'"),
                    value: average.into(),
                    allowed: "at most 600",
                });
            }
            // These reject NaN too, which every comparison would let through.
            let temperatures = [
                ("limit_c", detail.limit_c),
                ("target_c", detail.target_c),
                ("ceiling_c", detail.ceiling_c),
            ];
            for (key, value) in temperatures {
                if let Some(value) = value
                    && !TEMPERATURE_C.contains(&value)
                {
                    return Err(ConfigError::OutOfRange {
                        field: format!("{key} of sensor '{alias}'"),
                        value: value.into(),
                        allowed: "between 0 and 150",
                    });
                }
            }
            let hysteresis_c = detail.hysteresis_c.unwrap_or(DEFAULT_HYSTERESIS_C);
            if !HYSTERESIS_C.contains(&hysteresis_c) {
                return Err(ConfigError::OutOfRange {
                    field: format!("hysteresis_c of sensor '{alias}'"),
                    value: hysteresis_c.into(),
                    allowed: "between 0 and 15",
                });
            }
            let curve = detail.curve.unwrap_or_default();
            validate_curve(&curve, alias)?;

            let seconds = |secs: u32| Duration::from_secs(secs.into());
            let sensor = SensorConfig {
                spec: SensorSpec {
                    id: SensorId::from(detail.id),
                    poll_interval: detail.poll_secs.map(seconds),
                    stuck_after: detail.stuck_after_secs.map(seconds),
                },
                limit_c: detail.limit_c.map(Celsius),
                target_c: detail.target_c.map(Celsius),
                ceiling_c: detail.ceiling_c.map(Celsius),
                curve,
                average: seconds(average),
                hysteresis_c,
            };
            check_order(alias, &sensor)?;
            Ok((alias.clone(), sensor))
        })
        .collect()
}

/// Check that a sensor's target, ceiling and limit are in that order.
pub(super) fn check_order(name: &str, sensor: &SensorConfig) -> Result<(), ConfigError> {
    let found = sensor.thresholds();
    if found.target.0 < found.ceiling.0 && found.ceiling.0 < found.limit.0 {
        Ok(())
    } else {
        Err(ConfigError::TemperatureOrder {
            sensor: name.to_owned(),
            target: found.target.0,
            ceiling: found.ceiling.0,
            limit: found.limit.0,
        })
    }
}

/// Check that every group cools something, and only sensors that exist.
fn check_edges(
    groups: &IndexMap<GroupId, FanGroupConfig>,
    sensors: &IndexMap<String, SensorConfig>,
) -> Result<(), ConfigError> {
    if groups.is_empty() {
        return Err(ConfigError::NoGroups);
    }
    for (id, group) in groups {
        if group.cools.is_empty() {
            return Err(ConfigError::CoolsNothing {
                group: id.to_string(),
            });
        }
        let mut seen = HashSet::new();
        for Cooling { sensor, weight } in &group.cools {
            if !sensors.contains_key(sensor) {
                return Err(ConfigError::UndefinedSensor {
                    group: id.to_string(),
                    sensor: sensor.clone(),
                });
            }
            if !seen.insert(sensor) {
                let what = format!("sensor '{sensor}' in fan group '{id}'");
                return Err(ConfigError::Duplicate(what));
            }
            if !weight.is_finite() || *weight <= 0.0 || *weight > 1.0 {
                return Err(ConfigError::InvalidWeight {
                    group: id.to_string(),
                    sensor: sensor.clone(),
                    weight: *weight,
                });
            }
        }
    }
    Ok(())
}

/// Validate and convert the `[daemon]` table.
fn validate_daemon(raw: &RawConfig) -> Result<DaemonConfig, ConfigError> {
    if raw.daemon.hardware_wait_secs > MAX_HARDWARE_WAIT_SECS {
        return Err(ConfigError::OutOfRange {
            field: "hardware_wait_secs".to_owned(),
            value: raw.daemon.hardware_wait_secs.into(),
            allowed: "at most 300",
        });
    }
    if !POLL_INTERVAL_MS.contains(&raw.daemon.poll_interval_ms) {
        return Err(ConfigError::OutOfRange {
            field: "poll_interval_ms".to_owned(),
            value: raw.daemon.poll_interval_ms as f64,
            allowed: "between 100 and 2000",
        });
    }
    if raw.daemon.max_consecutive_failures == 0 {
        return Err(ConfigError::InvalidMaxFailures);
    }
    Ok(DaemonConfig {
        poll_interval_ms: raw.daemon.poll_interval_ms,
        max_consecutive_failures: raw.daemon.max_consecutive_failures,
        hardware_wait_secs: raw.daemon.hardware_wait_secs,
        ipc_socket_path: raw.daemon.ipc_socket_path.clone(),
    })
}

/// Validate and convert the `[safety]` table.
fn validate_safety(raw: &RawSafety) -> Result<SafetySettings, ConfigError> {
    let checks = [
        (
            "max_sensor_misses",
            raw.max_sensor_misses,
            1..=60,
            "between 1 and 60",
        ),
        // Above two poll intervals, and below the unit's WatchdogSec.
        (
            "heartbeat_timeout_secs",
            raw.heartbeat_timeout_secs,
            5..=10,
            "between 5 and 10",
        ),
        (
            "stall_tolerance_secs",
            raw.stall_tolerance_secs,
            1..=600,
            "between 1 and 600",
        ),
    ];
    for (field, value, range, allowed) in checks {
        if !range.contains(&value) {
            return Err(ConfigError::OutOfRange {
                field: field.to_owned(),
                value: value.into(),
                allowed,
            });
        }
    }
    Ok(SafetySettings {
        max_sensor_misses: raw.max_sensor_misses,
        heartbeat_timeout: Duration::from_secs(raw.heartbeat_timeout_secs.into()),
        stall_tolerance: Duration::from_secs(raw.stall_tolerance_secs.into()),
    })
}

/// Validate and convert every `[[fan_group]]`.
fn validate_fan_groups(raw: &RawConfig) -> Result<IndexMap<GroupId, FanGroupConfig>, ConfigError> {
    let mut groups = IndexMap::new();
    let mut claimed = HashSet::new();
    for group in &raw.fan_group {
        if group.channels.is_empty() {
            return Err(ConfigError::EmptyGroup {
                group: group.id.clone(),
            });
        }
        for channel in &group.channels {
            if !claimed.insert((&channel.hwmon, channel.pwm)) {
                return Err(ConfigError::Duplicate(format!(
                    "channel {}/pwm{}",
                    channel.hwmon, channel.pwm,
                )));
            }
        }
        if group.floor < MIN_FLOOR {
            return Err(ConfigError::OutOfRange {
                field: format!("floor of fan group '{}'", group.id),
                value: group.floor.into(),
                allowed: "at least 20, so the fans cannot stop",
            });
        }
        if group.floor >= group.ceiling {
            return Err(ConfigError::FloorAboveCeiling {
                group: group.id.clone(),
                floor: group.floor,
                ceiling: group.ceiling,
            });
        }
        for rate in [group.slew_normal, group.slew_emergency] {
            if !rate.is_finite() || rate <= 0.0 {
                return Err(ConfigError::InvalidSlewRate {
                    group: group.id.clone(),
                    rate,
                });
            }
        }
        if group.slew_emergency < group.slew_normal {
            return Err(ConfigError::OutOfRange {
                field: format!("slew_emergency of fan group '{}'", group.id),
                value: group.slew_emergency.into(),
                allowed: "at least slew_normal",
            });
        }
        if group.dwell_secs == 0 {
            return Err(ConfigError::InvalidDwellSecs {
                group: group.id.clone(),
            });
        }

        let id = GroupId::from(group.id.clone());
        let previous = groups.insert(
            id.clone(),
            FanGroupConfig {
                id,
                channels: group
                    .channels
                    .iter()
                    .map(|channel| ChannelSpec {
                        hwmon_chip: channel.hwmon.clone(),
                        pwm_index: channel.pwm,
                    })
                    .collect(),
                cools: group
                    .cools
                    .iter()
                    .map(|cooling| match cooling {
                        RawCooling::Sensor(sensor) => Cooling {
                            sensor: sensor.clone(),
                            weight: 1.0,
                        },
                        RawCooling::Weighted(edge) => Cooling {
                            sensor: edge.sensor.clone(),
                            weight: edge.weight,
                        },
                    })
                    .collect(),
                pwm_mode: group.pwm_mode,
                tach_channel: group.tach_channel.as_ref().map(|tach| TachChannel {
                    hwmon_chip: tach.hwmon.clone(),
                    fan_index: tach.fan,
                }),
                floor: DutyCycle(group.floor),
                ceiling: DutyCycle(group.ceiling),
                slew_normal: group.slew_normal,
                slew_emergency: group.slew_emergency,
                dwell_secs: group.dwell_secs,
            },
        );
        if previous.is_some() {
            return Err(ConfigError::Duplicate(format!("fan group '{}'", group.id)));
        }
    }
    Ok(groups)
}

/// Validate a piecewise curve: at least two breakpoints, strictly increasing
/// temperatures, non-decreasing duty fractions, all duties in `[0, 1]`.
///
/// The non-decreasing-duty requirement may look strict;
/// it guarantees the controller's monotonicity property (raising a temperature
/// can never lower a commanded duty).
fn validate_curve(curve: &ResponseCurve, sensor: &str) -> Result<(), ConfigError> {
    let ResponseCurve::Piecewise { points } = curve else {
        return Ok(());
    };
    let monotone = points.windows(2).all(|pair| {
        pair[0].temp_c < pair[1].temp_c && pair[0].duty_fraction <= pair[1].duty_fraction
    });
    let in_range = points
        .iter()
        .all(|point| (0.0..=1.0).contains(&point.duty_fraction));
    if points.len() < 2 || !monotone || !in_range {
        return Err(ConfigError::InvalidPiecewiseCurve {
            sensor: sensor.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::parse;
    use super::*;

    /// A complete, valid two-group configuration used as a tweak base.
    const VALID: &str = r#"
[daemon]
poll_interval_ms = 1000
max_consecutive_failures = 5

[sensors]
cpu = { id = "k10temp:Tctl", target_c = 75.0, ceiling_c = 90.0, limit_c = 95.0 }
gpu = { id = "amdgpu:junction", curve = { type = "quadratic" }, hysteresis_c = 3.0 }

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
tach_channel = { hwmon = "nct6798", fan = 1 }
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30

[[fan_group]]
id = "top"
channels = [{ hwmon = "nct6798", pwm = 2 }]
cools = ["gpu", { sensor = "cpu", weight = 0.4 }]
floor = 50
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30
"#;

    #[test]
    fn valid_config_passes() {
        let config = parse(VALID).expect("valid config");
        assert_eq!(config.fan_groups.len(), 2);
        assert_eq!(config.sensors["cpu"].limit_c, Some(Celsius(95.0)));
        let top = &config.fan_groups[&GroupId::from("top")];
        let edges: Vec<_> = top.cools.iter().map(|c| (&*c.sensor, c.weight)).collect();
        assert_eq!(edges, [("gpu", 1.0), ("cpu", 0.4)]);
    }

    #[test]
    fn zero_poll_interval_is_rejected() {
        let toml = VALID.replace("poll_interval_ms = 1000", "poll_interval_ms = 0");
        assert!(matches!(parse(&toml), Err(ConfigError::OutOfRange { .. })));
    }

    #[test]
    fn zero_max_failures_is_rejected() {
        let toml = VALID.replace(
            "max_consecutive_failures = 5",
            "max_consecutive_failures = 0",
        );
        assert!(matches!(parse(&toml), Err(ConfigError::InvalidMaxFailures)));
    }

    #[test]
    fn floor_above_ceiling_is_rejected() {
        // Drive the "front" group's floor above its ceiling. Both groups'
        // ceilings drop to 100; only "front" (floor 200) becomes invalid.
        let toml = VALID
            .replace("floor = 60", "floor = 200")
            .replace("ceiling = 255", "ceiling = 100");
        let err = parse(&toml).expect_err("floor above ceiling");
        assert!(matches!(err, ConfigError::FloorAboveCeiling { .. }));
        assert!(err.to_string().contains("must be less than ceiling"));
    }

    #[test]
    fn non_positive_slew_rate_is_rejected() {
        let toml = VALID.replace("slew_normal = 2.0", "slew_normal = 0.0");
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::InvalidSlewRate { .. })
        ));
    }

    #[test]
    fn zero_dwell_is_rejected() {
        let toml = VALID.replace("dwell_secs = 30", "dwell_secs = 0");
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::InvalidDwellSecs { .. })
        ));
    }

    #[test]
    fn cooling_an_undefined_sensor_is_rejected() {
        let toml = VALID.replace(r#"cools = ["cpu"]"#, r#"cools = ["ghost"]"#);
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::UndefinedSensor { .. }),
        ));
    }

    #[test]
    fn a_group_must_cool_something_and_only_once() {
        let toml = VALID.replace(r#"cools = ["cpu"]"#, "cools = []");
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::CoolsNothing { .. })
        ));
        let toml = VALID.replace(r#"cools = ["cpu"]"#, r#"cools = ["cpu", "cpu"]"#);
        assert!(matches!(parse(&toml), Err(ConfigError::Duplicate(_))));
    }

    #[test]
    fn temperatures_out_of_order_are_rejected() {
        for (from, to) in [
            ("target_c = 75.0", "target_c = 99.0"),
            ("limit_c = 95.0", "limit_c = 85.0"),
        ] {
            assert!(matches!(
                parse(&VALID.replace(from, to)),
                Err(ConfigError::TemperatureOrder { .. }),
            ));
        }
    }

    #[test]
    fn a_weight_out_of_range_is_rejected() {
        for weight in ["1.5", "0.0", "nan"] {
            let toml = VALID.replace("weight = 0.4", &format!("weight = {weight}"));
            assert!(matches!(
                parse(&toml),
                Err(ConfigError::InvalidWeight { .. })
            ));
        }
    }

    #[test]
    fn piecewise_with_one_point_is_rejected() {
        let toml = VALID.replace(
            r#"curve = { type = "quadratic" }"#,
            r#"curve = { type = "piecewise", points = [{ temp_c = 70.0, duty_fraction = 0.0 }] }"#,
        );
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::InvalidPiecewiseCurve { .. }),
        ));
    }

    #[test]
    fn piecewise_unsorted_points_are_rejected() {
        let toml = VALID.replace(
            r#"curve = { type = "quadratic" }"#,
            r#"curve = { type = "piecewise", points = [{ temp_c = 90.0, duty_fraction = 0.0 }, { temp_c = 70.0, duty_fraction = 1.0 }] }"#,
        );
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::InvalidPiecewiseCurve { .. }),
        ));
    }

    #[test]
    fn piecewise_decreasing_duty_is_rejected() {
        let toml = VALID.replace(
            r#"curve = { type = "quadratic" }"#,
            r#"curve = { type = "piecewise", points = [{ temp_c = 70.0, duty_fraction = 0.9 }, { temp_c = 90.0, duty_fraction = 0.2 }] }"#,
        );
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::InvalidPiecewiseCurve { .. }),
        ));
    }

    #[test]
    fn valid_piecewise_curve_passes() {
        let toml = VALID.replace(
            r#"curve = { type = "quadratic" }"#,
            r#"curve = { type = "piecewise", points = [{ temp_c = 70.0, duty_fraction = 0.0 }, { temp_c = 95.0, duty_fraction = 1.0 }] }"#,
        );
        let config = parse(&toml).expect("valid piecewise");
        assert!(matches!(
            config.sensors["gpu"].curve,
            ResponseCurve::Piecewise { .. },
        ));
    }
}
