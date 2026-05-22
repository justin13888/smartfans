//! Resolve name-based configuration references into concrete hwmon paths.
//!
//! The configuration refers to PWM and tachometer channels by hwmon *chip
//! name* (so it survives `hwmonN` renumbering across boots). At daemon startup
//! those names are resolved against the live hwmon tree into [`PwmChannel`]s.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::config::Config;
use crate::safety::SafetyConfig;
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

/// Scan an hwmon root, mapping each chip's `name`-file contents to its
/// directory.
///
/// # Errors
///
/// Returns [`DaemonError::Io`] if the hwmon root cannot be enumerated.
pub fn build_chip_map(hwmon_root: &Path) -> Result<HashMap<String, PathBuf>, DaemonError> {
    let mut map = HashMap::new();
    for entry in fs::read_dir(hwmon_root)?.flatten() {
        let dir = entry.path();
        if let Ok(name) = fs::read_to_string(dir.join("name")) {
            map.insert(name.trim().to_owned(), dir);
        }
    }
    Ok(map)
}

/// Resolve every fan group's name-based channels into hwmon paths.
///
/// # Errors
///
/// Returns [`DaemonError::UnknownChip`] if the config names a chip absent from
/// the hwmon tree, or [`DaemonError::Io`] if the tree cannot be scanned.
pub fn resolve_channels(
    config: &Config,
    hwmon_root: &Path,
) -> Result<ResolvedChannels, DaemonError> {
    let chip_map = build_chip_map(hwmon_root)?;
    let resolve_dir = |chip: &str| -> Result<PathBuf, DaemonError> {
        chip_map
            .get(chip)
            .cloned()
            .ok_or_else(|| DaemonError::UnknownChip {
                chip: chip.to_owned(),
            })
    };

    let mut groups = IndexMap::new();
    for (id, group) in &config.fan_groups {
        let mut channels = Vec::with_capacity(group.channels.len());
        for spec in &group.channels {
            channels.push(PwmChannel::new(
                resolve_dir(&spec.hwmon_chip)?,
                spec.pwm_index,
            ));
        }
        let tach = match &group.tach_channel {
            None => None,
            Some(tach) => Some(PwmChannel::new(
                resolve_dir(&tach.hwmon_chip)?,
                tach.fan_index,
            )),
        };
        groups.insert(id.clone(), ResolvedGroup { channels, tach });
    }
    Ok(ResolvedChannels { groups })
}

/// Build a [`SafetyConfig`] from a validated [`Config`].
///
/// Each rule's `hard_limit_c` is folded into the safety monitor's per-sensor
/// hard-limit map; when two rules share a sensor the lower (more conservative)
/// limit wins. Non-config-derived fields take their defaults.
#[must_use]
pub fn safety_config_from(config: &Config) -> SafetyConfig {
    let mut hard_limits: HashMap<SensorId, Celsius> = HashMap::new();
    for rule in &config.rules {
        if let Some(limit) = rule.hard_limit_c {
            hard_limits
                .entry(rule.sensor_id.clone())
                .and_modify(|existing| {
                    if limit.0 < existing.0 {
                        *existing = limit;
                    }
                })
                .or_insert(limit);
        }
    }
    SafetyConfig {
        hard_limits,
        ..SafetyConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::testkit::FakeSysfs;

    const CONFIG: &str = r#"
[sensor_aliases]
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
    fn build_chip_map_indexes_by_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::typical(dir.path()).expect("tree");
        let map = build_chip_map(dir.path()).expect("map");
        assert!(map.contains_key("k10temp"));
        assert!(map.contains_key("nct6798"));
    }

    #[test]
    fn resolve_channels_maps_chip_names_to_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::typical(dir.path()).expect("tree");
        let cfg = config::parse(CONFIG).expect("config");

        let resolved = resolve_channels(&cfg, dir.path()).expect("resolve");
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
            resolve_channels(&cfg, dir.path()),
            Err(DaemonError::UnknownChip { .. }),
        ));
    }

    #[test]
    fn safety_config_folds_rule_hard_limits() {
        let cfg = config::parse(CONFIG).expect("config");
        let safety = safety_config_from(&cfg);
        assert_eq!(
            safety.hard_limits[&SensorId::from("k10temp:Tctl")],
            Celsius(95.0),
        );
    }
}
