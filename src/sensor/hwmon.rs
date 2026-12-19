//! [`RealHwmonSource`] — reads temperature sensors from the kernel `hwmon`
//! sysfs tree.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::PoisonError;

use crate::hwmon::{Catalogue, Chip, attr};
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

/// Scan an hwmon root and describe every temperature input.
///
/// An ID is `"{chip}:{label}"`, where the chip is qualified with its device
/// identity if its name is not unique. A label repeated within one chip gets
/// its index appended.
fn discover_sensors(hwmon_root: &Path) -> Result<Vec<SensorDescriptor>, SensorError> {
    let catalogue = Catalogue::scan(hwmon_root)?;
    let mut descriptors = Vec::new();
    for chip in catalogue.chips() {
        let inputs: Vec<(u8, String)> = chip
            .indices("temp", "_input")
            .into_iter()
            .map(|index| (index, label(chip, index)))
            .collect();
        for (index, label) in &inputs {
            let repeated = inputs.iter().filter(|(_, other)| other == label).count() > 1;
            let suffix = if repeated {
                format!("#{index}")
            } else {
                String::new()
            };
            descriptors.push(SensorDescriptor {
                id: SensorId(format!("{}:{label}{suffix}", catalogue.reference(chip))),
                label: label.clone(),
                sysfs_path: chip.dir.join(format!("temp{index}_input")),
                chip_name: chip.name.clone(),
            });
        }
    }
    descriptors.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(descriptors)
}

/// A temperature input's label, or `tempN` when the driver gives none.
fn label(chip: &Chip, index: u8) -> String {
    attr::read_string(&chip.dir.join(format!("temp{index}_label")))
        .ok()
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| format!("temp{index}"))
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
    fn same_named_chips_are_told_apart_by_device() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        for wwid in ["naa.5000AA", "naa.5000BB"] {
            let chip = tree.add_chip("drivetemp").expect("chip");
            chip.add_temp(1, None, 31_000).expect("temp");
            chip.set_device(wwid, &[("wwid", wwid)]).expect("device");
        }
        let ids: Vec<SensorId> = RealHwmonSource::new(dir.path(), 0)
            .expect("source")
            .discover()
            .expect("discover")
            .into_iter()
            .map(|descriptor| descriptor.id)
            .collect();
        assert_eq!(
            ids,
            ["naa.5000AA", "naa.5000BB"].map(|wwid| SensorId(format!("drivetemp@{wwid}:temp1"))),
        );
    }

    #[test]
    fn a_label_repeated_within_a_chip_keeps_ids_unique() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let chip = tree.add_chip("nct6798").expect("chip");
        chip.add_temp(1, Some("AUX"), 30_000).expect("temp");
        chip.add_temp(2, Some("AUX"), 40_000).expect("temp");
        let source = RealHwmonSource::new(dir.path(), 0).expect("source");
        let readings = source.read().expect("read");
        assert_eq!(readings[&SensorId::from("nct6798:AUX#2")].value.0, 40.0);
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
        assert!(matches!(err, Err(SensorError::Hwmon(_))));
    }

    #[test]
    fn parse_helpers_behave() {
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
    }
}
