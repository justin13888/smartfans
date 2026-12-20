//! Validation: convert a raw [`RawConfig`] into a checked [`Config`].
//!
//! Every cross-reference is resolved and every invariant from the design's
//! validation rules is enforced before an `Ok(Config)` is returned.

use std::collections::HashSet;
use std::time::Duration;

use indexmap::IndexMap;

use crate::control::ResponseCurve;
use crate::sensor::SensorSpec;
use crate::types::{Celsius, DutyCycle, GroupId, SensorId};

use super::schema::{RawConfig, RawSafety};
use super::{
    ChannelSpec, Config, ConfigError, DaemonConfig, FanGroupConfig, RuleConfig, SafetySettings,
    SecondaryGroup, TachChannel, TelemetryConfig,
};

/// Lowest permitted floor. Most fans stall somewhat above this; a group that
/// may stop entirely gives no airflow when a sensor lies.
const MIN_FLOOR: u8 = 20;
/// Control-loop interval bounds. The upper one keeps two ticks inside the
/// safety monitor's heartbeat deadline.
const POLL_INTERVAL_MS: std::ops::RangeInclusive<u64> = 100..=2_000;
/// The unit's `TimeoutStartSec=` must be longer than this.
const MAX_HARDWARE_WAIT_SECS: u32 = 300;
/// Temperatures a rule may name.
const RULE_TEMP_C: std::ops::RangeInclusive<f32> = 0.0..=150.0;
/// A wider deadband than this would hide a real rise.
const HYSTERESIS_C: std::ops::RangeInclusive<f32> = 0.0..=15.0;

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
    let rules = validate_rules(&raw, &fan_groups, &sensors)?;
    check_all_groups_referenced(&fan_groups, &rules)?;

    Ok(Config {
        daemon,
        safety,
        telemetry: TelemetryConfig {
            csv_path: raw.telemetry.csv_path.clone(),
            prometheus_textfile: raw.telemetry.prometheus_textfile.clone(),
        },
        sensors,
        fan_groups,
        rules,
    })
}

/// Validate and convert the `[sensors]` table.
fn validate_sensors(raw: &RawConfig) -> Result<IndexMap<String, SensorSpec>, ConfigError> {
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
            if let Some(secs) = detail.average_secs
                && secs > MAX_AVERAGE_SECS
            {
                return Err(ConfigError::OutOfRange {
                    field: format!("average_secs of sensor '{alias}'"),
                    value: secs.into(),
                    allowed: "at most 600",
                });
            }
            let spec = SensorSpec {
                id: SensorId::from(detail.id),
                poll_interval: detail
                    .poll_secs
                    .map(|secs| Duration::from_secs(secs.into())),
                stuck_after: detail
                    .stuck_after_secs
                    .map(|secs| Duration::from_secs(secs.into())),
            };
            Ok((alias.clone(), spec))
        })
        .collect()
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

/// Validate and convert every `[[rule]]`.
fn validate_rules(
    raw: &RawConfig,
    fan_groups: &IndexMap<GroupId, FanGroupConfig>,
    sensors: &IndexMap<String, SensorSpec>,
) -> Result<Vec<RuleConfig>, ConfigError> {
    if raw.rule.is_empty() {
        return Err(ConfigError::NoRules);
    }
    let mut rules = Vec::with_capacity(raw.rule.len());
    for rule in &raw.rule {
        let sensor =
            sensors
                .get(&rule.sensor)
                .ok_or_else(|| ConfigError::UndefinedSensorInRule {
                    alias: rule.sensor.clone(),
                })?;

        // These reject NaN too, which every comparison below would let through.
        let temperatures = [
            ("target_c", Some(rule.target_c)),
            ("ceiling_c", Some(rule.ceiling_c)),
            ("hard_limit_c", rule.hard_limit_c),
        ];
        for (key, value) in temperatures {
            if let Some(value) = value
                && !RULE_TEMP_C.contains(&value)
            {
                return Err(ConfigError::OutOfRange {
                    field: format!("{key} of the rule for '{}'", rule.sensor),
                    value: value.into(),
                    allowed: "between 0 and 150",
                });
            }
        }
        if !HYSTERESIS_C.contains(&rule.hysteresis_c) {
            return Err(ConfigError::OutOfRange {
                field: format!("hysteresis_c of the rule for '{}'", rule.sensor),
                value: rule.hysteresis_c.into(),
                allowed: "between 0 and 15",
            });
        }
        if rule.target_c >= rule.ceiling_c {
            return Err(ConfigError::TargetAboveCeiling {
                sensor: rule.sensor.clone(),
                target: rule.target_c,
                ceiling: rule.ceiling_c,
            });
        }
        if let Some(limit) = rule.hard_limit_c
            && limit <= rule.ceiling_c
        {
            return Err(ConfigError::HardLimitBelowCeiling {
                sensor: rule.sensor.clone(),
                limit,
                ceiling: rule.ceiling_c,
            });
        }

        require_group(fan_groups, &rule.primary, &rule.sensor)?;
        let secondary = match &rule.secondary {
            None => None,
            Some(secondary) => {
                require_group(fan_groups, &secondary.group, &rule.sensor)?;
                if !secondary.weight.is_finite()
                    || secondary.weight <= 0.0
                    || secondary.weight > 1.0
                {
                    return Err(ConfigError::InvalidWeight {
                        weight: secondary.weight,
                    });
                }
                Some(SecondaryGroup {
                    group: GroupId::from(secondary.group.clone()),
                    weight: secondary.weight,
                })
            }
        };

        validate_curve(&rule.curve, &rule.sensor)?;

        let average = raw.sensors[&rule.sensor]
            .detail()
            .average_secs
            .unwrap_or(DEFAULT_AVERAGE_SECS);

        rules.push(RuleConfig {
            sensor_alias: rule.sensor.clone(),
            sensor_id: sensor.id.clone(),
            target_c: Celsius(rule.target_c),
            ceiling_c: Celsius(rule.ceiling_c),
            curve: rule.curve.clone(),
            average: Duration::from_secs(average.into()),
            hysteresis_c: rule.hysteresis_c,
            hard_limit_c: rule.hard_limit_c.map(Celsius),
            primary: GroupId::from(rule.primary.clone()),
            secondary,
        });
    }
    Ok(rules)
}

/// Return an [`ConfigError::UndefinedGroup`] if `group` is not a known group.
fn require_group(
    fan_groups: &IndexMap<GroupId, FanGroupConfig>,
    group: &str,
    sensor: &str,
) -> Result<(), ConfigError> {
    if fan_groups.contains_key(&GroupId::from(group.to_owned())) {
        Ok(())
    } else {
        Err(ConfigError::UndefinedGroup {
            sensor: sensor.to_owned(),
            group: group.to_owned(),
        })
    }
}

/// Validate a piecewise curve: at least two breakpoints, strictly increasing
/// temperatures, non-decreasing duty fractions, all duties in `[0, 1]`.
///
/// The non-decreasing-duty requirement goes slightly beyond the written rule;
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

/// Ensure every fan group is referenced by at least one rule.
fn check_all_groups_referenced(
    fan_groups: &IndexMap<GroupId, FanGroupConfig>,
    rules: &[RuleConfig],
) -> Result<(), ConfigError> {
    let mut referenced: HashSet<&GroupId> = HashSet::new();
    for rule in rules {
        referenced.insert(&rule.primary);
        if let Some(secondary) = &rule.secondary {
            referenced.insert(&secondary.group);
        }
    }
    for group_id in fan_groups.keys() {
        if !referenced.contains(group_id) {
            return Err(ConfigError::UnreferencedGroup {
                group: group_id.0.clone(),
            });
        }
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
cpu = "k10temp:Tctl"
gpu = "amdgpu:junction"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
tach_channel = { hwmon = "nct6798", fan = 1 }
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30

[[fan_group]]
id = "top"
channels = [{ hwmon = "nct6798", pwm = 2 }]
floor = 50
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30

[[rule]]
sensor = "cpu"
target_c = 75.0
ceiling_c = 90.0
hysteresis_c = 2.0
hard_limit_c = 95.0
primary = "front"
secondary = { group = "top", weight = 0.4 }

[[rule]]
sensor = "gpu"
target_c = 70.0
ceiling_c = 95.0
curve = { type = "quadratic" }
hysteresis_c = 3.0
primary = "top"
"#;

    #[test]
    fn valid_config_passes() {
        let config = parse(VALID).expect("valid config");
        assert_eq!(config.fan_groups.len(), 2);
        assert_eq!(config.rules.len(), 2);
        assert_eq!(config.rules[0].hard_limit_c, Some(Celsius(95.0)));
        assert_eq!(
            config.rules[0]
                .secondary
                .as_ref()
                .expect("secondary")
                .weight,
            0.4,
        );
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
    fn rule_with_undefined_sensor_alias_is_rejected() {
        let toml = VALID.replace(r#"sensor = "cpu""#, r#"sensor = "ghost""#);
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::UndefinedSensorInRule { .. }),
        ));
    }

    #[test]
    fn target_above_ceiling_is_rejected() {
        let toml = VALID.replace("target_c = 75.0", "target_c = 99.0");
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::TargetAboveCeiling { .. }),
        ));
    }

    #[test]
    fn hard_limit_below_ceiling_is_rejected() {
        let toml = VALID.replace("hard_limit_c = 95.0", "hard_limit_c = 85.0");
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::HardLimitBelowCeiling { .. }),
        ));
    }

    #[test]
    fn rule_with_unknown_primary_group_is_rejected() {
        let toml = VALID.replace(r#"primary = "front""#, r#"primary = "ghost""#);
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::UndefinedGroup { .. })
        ));
    }

    #[test]
    fn secondary_weight_out_of_range_is_rejected() {
        let toml = VALID.replace("weight = 0.4", "weight = 1.5");
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::InvalidWeight { .. })
        ));
        let zero = VALID.replace("weight = 0.4", "weight = 0.0");
        assert!(matches!(
            parse(&zero),
            Err(ConfigError::InvalidWeight { .. })
        ));
    }

    #[test]
    fn unreferenced_group_is_rejected() {
        // Drop the rule that references the "top" group.
        let toml = VALID.replace(
            "[[rule]]\nsensor = \"gpu\"\ntarget_c = 70.0\nceiling_c = 95.0\ncurve = { type = \"quadratic\" }\nhysteresis_c = 3.0\nprimary = \"top\"\n",
            "",
        );
        // Also drop the secondary so "top" is truly unreferenced.
        let toml = toml.replace(r#"secondary = { group = "top", weight = 0.4 }"#, "");
        assert!(matches!(
            parse(&toml),
            Err(ConfigError::UnreferencedGroup { .. })
        ));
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
            config.rules[1].curve,
            ResponseCurve::Piecewise { .. },
        ));
    }
}
