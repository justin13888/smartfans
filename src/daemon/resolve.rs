//! Resolve name-based configuration references into concrete hwmon paths.
//!
//! The configuration refers to PWM and tachometer channels by hwmon *chip
//! name* (so it survives `hwmonN` renumbering across boots). At daemon startup
//! those names are resolved against the live hwmon tree into [`PwmChannel`]s.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use indexmap::IndexMap;

use crate::actuator::Actuator;
use crate::config::{Config, ConfigError};
use crate::health::{Health, Severity};
use crate::hwmon::{Catalogue, HwmonError};
use crate::safety::SafetyConfig;
use crate::sensor::{self, SensorDescriptor};
use crate::types::{Celsius, GroupId, PwmChannel, SensorId};

use super::DaemonError;

/// The PWM channels and tachometer channel resolved for one fan group.
#[derive(Debug, Clone)]
pub struct ResolvedGroup {
    /// PWM channels driven together for this group.
    pub channels: Vec<PwmChannel>,
    /// Tachometer channel used for health monitoring, if configured.
    pub tach: Option<PwmChannel>,
}

/// Every fan group's resolved channels, in declaration order.
#[derive(Debug, Clone, Default)]
pub struct ResolvedChannels {
    /// Resolved channels keyed by group identifier.
    pub groups: IndexMap<GroupId, ResolvedGroup>,
}

impl ResolvedChannels {
    /// Every distinct PWM channel across all groups.
    #[must_use]
    pub fn all_channels(&self) -> Vec<PwmChannel> {
        let mut seen: HashSet<PwmChannel> = HashSet::new();
        for group in self.groups.values() {
            for channel in &group.channels {
                seen.insert(channel.clone());
            }
        }
        seen.into_iter().collect()
    }
}

/// What to do about a chip that is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absent {
    /// Fail: a fan that should be cooled would not be.
    Reject,
    /// Leave its channels out, when only observing.
    Skip,
}

impl Absent {
    /// The right choice for an actuator.
    #[must_use]
    pub fn for_actuator(actuator: &dyn Actuator) -> Self {
        if actuator.observes_only() {
            Self::Skip
        } else {
            Self::Reject
        }
    }
}

/// Resolve every fan group's name-based channels into hwmon paths.
///
/// # Errors
///
/// Returns [`DaemonError::Hwmon`] if the tree cannot be scanned, or the config
/// names a chip that is absent or ambiguous, and [`DaemonError::Config`] if two
/// references turn out to be the same channel.
pub fn resolve_channels(
    config: &Config,
    hwmon_root: &Path,
    absent: Absent,
) -> Result<ResolvedChannels, DaemonError> {
    let catalogue = Catalogue::scan(hwmon_root)?;
    let resolve_dir = |chip: &str| match catalogue.find(chip) {
        Err(HwmonError::ChipNotFound { .. }) if absent == Absent::Skip => Ok(None),
        found => found.map(|chip| Some(chip.dir.clone())),
    };

    let mut claimed = HashSet::new();
    let mut groups = IndexMap::new();
    for (id, group) in &config.fan_groups {
        let mut channels = Vec::with_capacity(group.channels.len());
        for spec in &group.channels {
            let Some(dir) = resolve_dir(&spec.hwmon_chip)? else {
                continue;
            };
            let channel = PwmChannel::new(dir, spec.pwm_index);
            // One chip can be named in several ways, which parsing cannot see.
            if !claimed.insert(channel.clone()) {
                return Err(ConfigError::Duplicate(format!("channel {channel}")).into());
            }
            channels.push(channel);
        }
        let tach = match &group.tach_channel {
            None => None,
            Some(tach) => {
                resolve_dir(&tach.hwmon_chip)?.map(|dir| PwmChannel::new(dir, tach.fan_index))
            }
        };
        groups.insert(id.clone(), ResolvedGroup { channels, tach });
    }
    Ok(ResolvedChannels { groups })
}

/// Derive the monitor's thresholds.
///
/// A rule without a `hard_limit_c` uses the critical temperature its sensor
/// reports, if any. When rules share a sensor the lowest limit wins.
#[must_use]
pub fn safety_config_from(
    config: &Config,
    available: &[SensorDescriptor],
    health: &Health,
) -> SafetyConfig {
    let mut unlimited = Vec::new();
    let mut hard_limits: HashMap<SensorId, Celsius> = HashMap::new();
    for rule in &config.rules {
        let reported = || {
            sensor::find(available, &rule.sensor_id)
                .and_then(|sensor| sensor.limits.crit)
                .filter(|crit| crit.0 > rule.ceiling_c.0)
        };
        let Some(limit) = rule.hard_limit_c.or_else(reported) else {
            unlimited.push(rule.sensor_alias.clone());
            continue;
        };
        hard_limits
            .entry(rule.sensor_id.clone())
            .and_modify(|lowest| lowest.0 = lowest.0.min(limit.0))
            .or_insert(limit);
    }
    if unlimited.is_empty() {
        health.clear("no-limit");
    } else {
        health.raise(
            "no-limit",
            Severity::Warning,
            format!("No hard limit for: {}", unlimited.join(", ")),
            "Its driver reports none, so set hard_limit_c in the configuration",
        );
    }
    SafetyConfig {
        max_sensor_misses: config.safety.max_sensor_misses,
        heartbeat_timeout: config.safety.heartbeat_timeout,
        stall_tolerance: config.safety.stall_tolerance,
        hard_limits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::sensor::{RealHwmonSource, SensorSource as _};
    use crate::testkit::FakeSysfs;

    const CONFIG: &str = r#"
[sensors]
cpu = "k10temp:Tctl"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
tach_channel = { hwmon = "nct6798", fan = 1 }
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30

[[rule]]
sensor = "cpu"
target_c = 75.0
ceiling_c = 90.0
hard_limit_c = 95.0
hysteresis_c = 2.0
primary = "front"
"#;

    #[test]
    fn resolve_channels_maps_chip_names_to_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::typical(dir.path()).expect("tree");
        let cfg = config::parse(CONFIG).expect("config");

        let resolved = resolve_channels(&cfg, dir.path(), Absent::Reject).expect("resolve");
        let front = &resolved.groups[&GroupId::from("front")];
        assert_eq!(front.channels.len(), 1);
        assert_eq!(front.channels[0].index, 1);
        assert!(front.channels[0].hwmon_path.ends_with("hwmon3"));
        assert!(front.tach.is_some());
        assert_eq!(resolved.all_channels().len(), 1);
    }

    #[test]
    fn resolve_channels_reports_an_unknown_chip() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::create(dir.path()).expect("empty tree");
        let cfg = config::parse(CONFIG).expect("config");
        assert!(matches!(
            resolve_channels(&cfg, dir.path(), Absent::Reject),
            Err(DaemonError::Hwmon(HwmonError::ChipNotFound { .. })),
        ));
    }

    #[test]
    fn safety_config_folds_rule_hard_limits() {
        let cfg = config::parse(CONFIG).expect("config");
        let safety = safety_config_from(&cfg, &[], &Health::default());
        assert_eq!(
            safety.hard_limits[&SensorId::from("k10temp:Tctl")],
            Celsius(95.0),
        );
    }

    #[test]
    fn a_rule_without_a_limit_uses_the_one_its_sensor_reports() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let chip = tree.add_chip("k10temp").expect("chip");
        chip.add_temp(1, Some("Tctl"), 50_000).expect("temp");
        chip.write_raw("temp1_crit", "98000").expect("crit");
        let available = RealHwmonSource::new(dir.path())
            .discover()
            .expect("discover");
        let cfg = config::parse(&CONFIG.replace("hard_limit_c = 95.0", "")).expect("config");
        assert_eq!(
            safety_config_from(&cfg, &available, &Health::default()).hard_limits
                [&SensorId::from("k10temp:Tctl")],
            Celsius(98.0),
        );
    }
}
