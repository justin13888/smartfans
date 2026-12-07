//! [`RealHwmonSource`] — reads temperature sensors from the kernel `hwmon`
//! sysfs tree.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::PoisonError;

use crate::types::{Celsius, SensorId, SensorReading, SensorReadings, unix_millis_now};

use super::{SensorDescriptor, SensorError, SensorSource};

/// Lower plausible temperature bound, in degrees Celsius.
const MIN_PLAUSIBLE_C: f32 = -40.0;
/// Upper plausible temperature bound, in degrees Celsius.
const MAX_PLAUSIBLE_C: f32 = 120.0;

/// Reads temperature sensors from the kernel `hwmon` sysfs tree.
///
/// Discovery runs once, in [`RealHwmonSource::new`]; [`SensorSource::read`]
/// then reads the discovered `tempN_input` files on each call.
pub struct RealHwmonSource {
    /// Number of consecutive identical readings before a sensor is treated as
    /// stuck and omitted. `0` disables stuck detection.
    stuck_threshold: u32,
    /// Sensors discovered at construction time, sorted by identifier.
    sensors: Vec<SensorDescriptor>,
    /// Per-sensor stuck-detection state.
    stuck_state: Mutex<HashMap<SensorId, StuckState>>,
}

/// Per-sensor state used to detect a stuck (unchanging) sensor.
#[derive(Debug, Clone, Copy)]
struct StuckState {
    /// The most recently observed value.
    last_value: f32,
    /// Consecutive polls for which the value has not changed.
    same_count: u32,
}

/// One sensor found during discovery, before identifier disambiguation.
#[derive(Debug, Clone)]
struct RawSensorEntry {
    /// Contents of the chip's `name` file.
    chip_name: String,
    /// The `hwmonN` directory name (used to disambiguate colliding ids).
    hwmon_dir: String,
    /// The `N` in `tempN_input`.
    temp_index: u32,
    /// Label from `tempN_label`, or `"tempN"`.
    label: String,
    /// Absolute path to the `tempN_input` file.
    sysfs_path: PathBuf,
}

impl RealHwmonSource {
    /// Construct the source and immediately run hwmon discovery.
    ///
    /// `hwmon_root` is normally `/sys/class/hwmon`; tests pass a fake tree.
    /// `stuck_threshold` is the number of consecutive identical readings
    /// after which a sensor is treated as stuck (`0` disables the check).
    ///
    /// # Errors
    ///
    /// Returns [`SensorError::Io`] if the hwmon root cannot be enumerated.
    pub fn new(hwmon_root: impl AsRef<Path>, stuck_threshold: u32) -> Result<Self, SensorError> {
        let sensors = discover_sensors(hwmon_root.as_ref())?;
        Ok(Self {
            stuck_threshold,
            sensors,
            stuck_state: Mutex::new(HashMap::new()),
        })
    }
}

impl SensorSource for RealHwmonSource {
    fn discover(&self) -> Result<Vec<SensorDescriptor>, SensorError> {
        Ok(self.sensors.clone())
    }

    fn read(&self) -> Result<SensorReadings, SensorError> {
        let timestamp_ms = unix_millis_now();
        let mut readings = SensorReadings::new();
        let mut stuck = self
            .stuck_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        for desc in &self.sensors {
            let content = match fs::read_to_string(&desc.sysfs_path) {
                Ok(content) => content,
                Err(err) => {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        tracing::warn!(
                            error = %SensorError::DeviceGone {
                                path: desc.sysfs_path.clone(),
                            },
                            "sensor file disappeared; omitting",
                        );
                    } else {
                        tracing::warn!(
                            error = %SensorError::Io {
                                path: desc.sysfs_path.clone(),
                                source: err,
                            },
                            "sensor read failed; omitting",
                        );
                    }
                    continue;
                }
            };

            let Some(millidegrees) = parse_millidegrees(&content) else {
                tracing::warn!(
                    sensor = %desc.id,
                    raw = content.trim(),
                    "unparseable sensor value; omitting",
                );
                continue;
            };

            let celsius = millidegrees_to_celsius(millidegrees);
            if !is_plausible(celsius) {
                tracing::warn!(
                    error = %SensorError::BogusReading {
                        id: desc.id.clone(),
                        value: celsius.0,
                    },
                    "rejecting bogus reading; omitting",
                );
                continue;
            }

            if self.stuck_threshold > 0
                && update_stuck(&mut stuck, &desc.id, celsius.0) >= self.stuck_threshold
            {
                let polls = stuck.get(&desc.id).map_or(0, |s| s.same_count);
                if polls == self.stuck_threshold {
                    tracing::warn!(
                        error = %SensorError::StuckSensor {
                            id: desc.id.clone(),
                            polls,
                        },
                        "sensor appears stuck; omitting",
                    );
                }
                continue;
            }

            readings.insert(
                desc.id.clone(),
                SensorReading {
                    id: desc.id.clone(),
                    value: celsius,
                    timestamp_ms,
                },
            );
        }

        Ok(readings)
    }
}

/// Update the stuck-detection state for `id` with a new `value` and return the
/// resulting consecutive-identical-poll count.
fn update_stuck(stuck: &mut HashMap<SensorId, StuckState>, id: &SensorId, value: f32) -> u32 {
    match stuck.get_mut(id) {
        None => {
            stuck.insert(
                id.clone(),
                StuckState {
                    last_value: value,
                    same_count: 0,
                },
            );
            0
        }
        Some(state) => {
            if state.last_value.to_bits() == value.to_bits() {
                state.same_count += 1;
            } else {
                state.last_value = value;
                state.same_count = 0;
            }
            state.same_count
        }
    }
}

/// Parse the `N` out of a `tempN_input` file name.
fn parse_temp_input_index(file_name: &str) -> Option<u32> {
    file_name
        .strip_prefix("temp")?
        .strip_suffix("_input")?
        .parse()
        .ok()
}

/// Parse hwmon millidegrees from a `tempN_input` file's contents.
fn parse_millidegrees(content: &str) -> Option<i64> {
    content.trim().parse().ok()
}

/// Convert hwmon millidegrees to a typed [`Celsius`] value.
fn millidegrees_to_celsius(millidegrees: i64) -> Celsius {
    Celsius(millidegrees as f32 / 1000.0)
}

/// Return `true` if a temperature is within the plausible operating range.
fn is_plausible(value: Celsius) -> bool {
    (MIN_PLAUSIBLE_C..=MAX_PLAUSIBLE_C).contains(&value.0)
}

/// Assign stable, globally-unique [`SensorId`]s to discovered sensors.
///
/// The preferred form is `"{chip}:{label}"`. When two sensors would collide,
/// both are disambiguated to `"{chip}@{hwmonN}:{label}"`; in the (physically
/// impossible for real hardware, but defended against) event that this still
/// collides, the temperature index is appended.
fn assign_sensor_ids(raw: Vec<RawSensorEntry>) -> Vec<SensorDescriptor> {
    let mut naive_counts: HashMap<String, usize> = HashMap::new();
    for entry in &raw {
        *naive_counts
            .entry(format!("{}:{}", entry.chip_name, entry.label))
            .or_default() += 1;
    }

    let mut ids: Vec<String> = raw
        .iter()
        .map(|entry| {
            let naive = format!("{}:{}", entry.chip_name, entry.label);
            if naive_counts.get(&naive).copied().unwrap_or(0) > 1 {
                format!("{}@{}:{}", entry.chip_name, entry.hwmon_dir, entry.label)
            } else {
                naive
            }
        })
        .collect();

    let mut id_counts: HashMap<String, usize> = HashMap::new();
    for id in &ids {
        *id_counts.entry(id.clone()).or_default() += 1;
    }
    for (idx, entry) in raw.iter().enumerate() {
        if id_counts.get(&ids[idx]).copied().unwrap_or(0) > 1 {
            ids[idx] = format!("{}#{}", ids[idx], entry.temp_index);
        }
    }

    let mut descriptors: Vec<SensorDescriptor> = raw
        .into_iter()
        .zip(ids)
        .map(|(entry, id)| SensorDescriptor {
            id: SensorId(id),
            label: entry.label,
            sysfs_path: entry.sysfs_path,
            chip_name: entry.chip_name,
        })
        .collect();
    descriptors.sort_by(|a, b| a.id.cmp(&b.id));
    descriptors
}

/// Walk an hwmon root and build the sorted, disambiguated sensor catalogue.
fn discover_sensors(hwmon_root: &Path) -> Result<Vec<SensorDescriptor>, SensorError> {
    let entries = fs::read_dir(hwmon_root).map_err(|source| SensorError::Io {
        path: hwmon_root.to_path_buf(),
        source,
    })?;

    let mut raw: Vec<RawSensorEntry> = Vec::new();
    for entry in entries.flatten() {
        let chip_dir = entry.path();
        if !chip_dir.is_dir() {
            continue;
        }
        let hwmon_dir = entry.file_name().to_string_lossy().into_owned();

        let chip_name = match fs::read_to_string(chip_dir.join("name")) {
            Ok(name) => name.trim().to_owned(),
            // No `name` file: not an hwmon chip directory.
            Err(_) => continue,
        };

        let Ok(files) = fs::read_dir(&chip_dir) else {
            continue;
        };
        for file in files.flatten() {
            let file_name = file.file_name().to_string_lossy().into_owned();
            let Some(temp_index) = parse_temp_input_index(&file_name) else {
                continue;
            };
            let label = fs::read_to_string(chip_dir.join(format!("temp{temp_index}_label")))
                .ok()
                .map(|raw| raw.trim().to_owned())
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| format!("temp{temp_index}"));

            raw.push(RawSensorEntry {
                chip_name: chip_name.clone(),
                hwmon_dir: hwmon_dir.clone(),
                temp_index,
                label,
                sysfs_path: chip_dir.join(&file_name),
            });
        }
    }

    Ok(assign_sensor_ids(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeSysfs;
    use proptest::prelude::*;

    #[test]
    fn discovers_sensors_from_typical_tree() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::typical(dir.path()).expect("tree");
        let source = RealHwmonSource::new(dir.path(), 0).expect("source");

        let ids: Vec<String> = source
            .discover()
            .expect("discover")
            .into_iter()
            .map(|d| d.id.0)
            .collect();
        assert!(ids.contains(&"k10temp:Tctl".to_owned()));
        assert!(ids.contains(&"amdgpu:junction".to_owned()));
        assert!(ids.contains(&"nvme:Composite".to_owned()));
    }

    #[test]
    fn reads_and_parses_millidegrees() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        tree.add_chip("k10temp")
            .expect("chip")
            .add_temp(1, Some("Tctl"), 72_500)
            .expect("temp");

        let source = RealHwmonSource::new(dir.path(), 0).expect("source");
        let readings = source.read().expect("read");
        assert_eq!(
            readings[&SensorId::from("k10temp:Tctl")].value,
            Celsius(72.5),
        );
    }

    #[test]
    fn unlabeled_sensor_falls_back_to_temp_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        tree.add_chip("acpitz")
            .expect("chip")
            .add_temp(1, None, 40_000)
            .expect("temp");

        let source = RealHwmonSource::new(dir.path(), 0).expect("source");
        assert!(
            source
                .read()
                .expect("read")
                .contains_key(&SensorId::from("acpitz:temp1"))
        );
    }

    #[test]
    fn colliding_chip_and_label_get_disambiguated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        tree.add_chip("nvme")
            .expect("chip0")
            .add_temp(1, Some("Composite"), 41_000)
            .expect("temp");
        tree.add_chip("nvme")
            .expect("chip1")
            .add_temp(1, Some("Composite"), 39_000)
            .expect("temp");

        let source = RealHwmonSource::new(dir.path(), 0).expect("source");
        let ids: Vec<String> = source
            .discover()
            .expect("discover")
            .into_iter()
            .map(|d| d.id.0)
            .collect();
        assert_eq!(
            ids,
            vec![
                "nvme@hwmon0:Composite".to_owned(),
                "nvme@hwmon1:Composite".to_owned(),
            ]
        );
    }

    #[test]
    fn bogus_value_is_omitted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        tree.add_chip("k10temp")
            .expect("chip")
            .add_temp(1, Some("Tctl"), 150_000)
            .expect("temp");

        let source = RealHwmonSource::new(dir.path(), 0).expect("source");
        assert!(source.read().expect("read").is_empty());
    }

    #[test]
    fn stuck_sensor_is_omitted_after_threshold() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        tree.add_chip("k10temp")
            .expect("chip")
            .add_temp(1, Some("Tctl"), 60_000)
            .expect("temp");

        let source = RealHwmonSource::new(dir.path(), 3).expect("source");
        // Reads 1..=3 succeed; the 4th crosses the threshold and is omitted.
        for _ in 0..3 {
            assert!(!source.read().expect("read").is_empty());
        }
        assert!(source.read().expect("read").is_empty());
    }

    #[test]
    fn missing_hwmon_root_is_an_error() {
        let err = RealHwmonSource::new("/nonexistent/hwmon/root", 0);
        assert!(matches!(err, Err(SensorError::Io { .. })));
    }

    #[test]
    fn parse_helpers_behave() {
        assert_eq!(parse_temp_input_index("temp3_input"), Some(3));
        assert_eq!(parse_temp_input_index("temp1_label"), None);
        assert_eq!(parse_temp_input_index("pwm1"), None);
        assert_eq!(parse_millidegrees(" 72500\n"), Some(72_500));
        assert_eq!(parse_millidegrees("garbage"), None);
        assert_eq!(millidegrees_to_celsius(72_500), Celsius(72.5));
        assert!(is_plausible(Celsius(60.0)));
        assert!(!is_plausible(Celsius(200.0)));
    }

    proptest! {
        #[test]
        fn millidegrees_in_range_are_plausible(md in -40_000_i64..=120_000) {
            prop_assert!(is_plausible(millidegrees_to_celsius(md)));
        }

        #[test]
        fn extreme_millidegrees_are_implausible(
            md in prop_oneof![200_001_i64..=10_000_000, -10_000_000_i64..=-200_001],
        ) {
            prop_assert!(!is_plausible(millidegrees_to_celsius(md)));
        }

        #[test]
        fn assigned_ids_are_always_unique(
            entries in prop::collection::vec(
                (proptest::sample::select(vec!["k10temp", "amdgpu", "nvme"]),
                 proptest::sample::select(vec!["a", "b", "c"])),
                0..40,
            ),
        ) {
            let raw: Vec<RawSensorEntry> = entries
                .into_iter()
                .enumerate()
                .map(|(i, (chip, label))| RawSensorEntry {
                    chip_name: chip.to_owned(),
                    // Distinct (hwmon_dir, temp_index) per entry mirrors the
                    // real-world invariant of one `tempN_input` file per slot.
                    hwmon_dir: format!("hwmon{}", i / 8),
                    temp_index: (i % 8) as u32 + 1,
                    label: label.to_owned(),
                    sysfs_path: PathBuf::from(format!("/fake/{i}")),
                })
                .collect();
            let descriptors = assign_sensor_ids(raw);
            let mut ids: Vec<&str> =
                descriptors.iter().map(|d| d.id.as_str()).collect();
            let total = ids.len();
            ids.sort_unstable();
            ids.dedup();
            prop_assert_eq!(ids.len(), total);
        }
    }
}
