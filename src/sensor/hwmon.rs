//! [`RealHwmonSource`] — temperature sensors from the kernel's hwmon tree.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::hwmon::{Catalogue, Chip, HwmonError, attr};
use crate::types::{Celsius, SensorId, SensorReading, SensorReadings, unix_millis_now};

use super::{Limits, SensorDescriptor, SensorError, SensorSource, SensorSpec};

/// Readings outside this range are sensor faults, not temperatures. The top
/// sits above every part's shutdown point so a genuine overheat still counts
/// as a reading.
const PLAUSIBLE_C: std::ops::RangeInclusive<f32> = -40.0..=150.0;
/// How often to look again for a watched sensor that is missing.
const RESCAN_INTERVAL: Duration = Duration::from_secs(2);
/// `drivetemp` queries the disk itself, which can keep it from spinning down.
const DRIVETEMP_POLL: Duration = Duration::from_secs(60);

/// Reads the watched temperature inputs of an hwmon tree.
pub struct RealHwmonSource {
    /// Normally [`crate::hwmon::SYSFS_ROOT`].
    root: PathBuf,
    /// What to read, and what was last read.
    state: Mutex<State>,
}

/// Mutable polling state.
#[derive(Default)]
struct State {
    /// One entry per watched sensor.
    watched: Vec<Watched>,
    /// When the tree was last searched for missing sensors.
    last_scan: Option<Instant>,
}

/// One watched sensor.
struct Watched {
    /// What was asked for.
    spec: SensorSpec,
    /// Where it currently lives, or `None` while it is missing.
    found: Option<SensorDescriptor>,
    /// The last good reading and when it was taken.
    latest: Option<(Instant, SensorReading)>,
    /// The value last seen, and since when it has been the same.
    unchanged: Option<(Celsius, Instant)>,
}

impl RealHwmonSource {
    /// Create a source over an hwmon root. It reads nothing until told what to
    /// [`watch`](SensorSource::watch).
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            state: Mutex::default(),
        }
    }
}

impl SensorSource for RealHwmonSource {
    fn discover(&self) -> Result<Vec<SensorDescriptor>, SensorError> {
        Ok(describe(&Catalogue::scan(&self.root)?))
    }

    fn watch(&self, specs: &[SensorSpec]) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        *state = State {
            watched: specs
                .iter()
                .map(|spec| Watched {
                    spec: spec.clone(),
                    found: None,
                    latest: None,
                    unchanged: None,
                })
                .collect(),
            last_scan: None,
        };
    }

    fn read(&self, now: Instant) -> Result<SensorReadings, SensorError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let rescan_due = state
            .last_scan
            .is_none_or(|last| now.saturating_duration_since(last) >= RESCAN_INTERVAL);
        if rescan_due && state.watched.iter().any(|watched| watched.found.is_none()) {
            state.last_scan = Some(now);
            let available = self.discover()?;
            for watched in state.watched.iter_mut().filter(|w| w.found.is_none()) {
                watched.found = super::find(&available, &watched.spec.id).cloned();
                if let Some(found) = &watched.found {
                    tracing::info!(
                        "found sensor {} at {}",
                        watched.spec.id,
                        found.sysfs_path.display()
                    );
                }
            }
        }
        Ok(state
            .watched
            .iter_mut()
            .filter_map(|watched| watched.poll(now))
            .map(|reading| (reading.id.clone(), reading))
            .collect())
    }
}

impl Watched {
    /// Return the current reading, taking a fresh one if it is due.
    fn poll(&mut self, now: Instant) -> Option<SensorReading> {
        let found = self.found.as_ref()?;
        let interval = self
            .spec
            .poll_interval
            .unwrap_or_else(|| default_poll(&found.chip_name));
        if let Some((at, reading)) = &self.latest
            && now.saturating_duration_since(*at) < interval
        {
            return Some(reading.clone());
        }
        match sample(found).and_then(|value| self.reject_if_stuck(value, now)) {
            Ok(value) => {
                let reading = SensorReading {
                    id: self.spec.id.clone(),
                    value,
                    timestamp_ms: unix_millis_now(),
                };
                self.latest = Some((now, reading.clone()));
                Some(reading)
            }
            Err(error) => {
                tracing::warn!("could not read sensor {}: {error}", self.spec.id);
                // The driver may have been reloaded under another hwmonN.
                self.found = None;
                self.latest = None;
                None
            }
        }
    }
}

impl Watched {
    /// Fail a value that has been frozen for longer than the sensor allows.
    fn reject_if_stuck(&mut self, value: Celsius, now: Instant) -> Result<Celsius, SensorError> {
        let since = match self.unchanged {
            Some((previous, since)) if previous == value => since,
            _ => now,
        };
        self.unchanged = Some((value, since));
        let frozen = now.saturating_duration_since(since);
        match self.spec.stuck_after {
            Some(limit) if frozen >= limit => Err(SensorError::Stuck {
                id: self.spec.id.clone(),
                value: value.0,
                secs: frozen.as_secs(),
            }),
            _ => Ok(value),
        }
    }
}

/// How often to poll a chip when the configuration does not say.
fn default_poll(chip_name: &str) -> Duration {
    if chip_name == "drivetemp" {
        DRIVETEMP_POLL
    } else {
        Duration::ZERO
    }
}

/// Take one reading, rejecting faults and impossible values.
fn sample(sensor: &SensorDescriptor) -> Result<Celsius, SensorError> {
    let value = read_celsius(&sensor.sysfs_path)?;
    let fault = sensor
        .sysfs_path
        .with_file_name(format!("temp{}_fault", sensor.index));
    if attr::read::<u8>(&fault).is_ok_and(|flag| flag != 0) {
        return Err(SensorError::Faulty {
            id: sensor.id.clone(),
        });
    }
    if PLAUSIBLE_C.contains(&value.0) {
        Ok(value)
    } else {
        Err(SensorError::BogusReading {
            id: sensor.id.clone(),
            value: value.0,
        })
    }
}

/// Read a millidegree attribute.
fn read_celsius(path: &Path) -> Result<Celsius, HwmonError> {
    attr::read::<i64>(path).map(|millidegrees| Celsius(millidegrees as f32 / 1000.0))
}

/// Describe every temperature input in a catalogue.
///
/// An ID is `"{chip}:{label}"`, where the chip is qualified with its device
/// identity if its name is not unique. A label repeated within one chip gets
/// its index appended.
fn describe(catalogue: &Catalogue) -> Vec<SensorDescriptor> {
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
                qualified_id: SensorId(format!("{}:{label}{suffix}", chip.qualified)),
                label: label.clone(),
                index: *index,
                sysfs_path: chip.dir.join(format!("temp{index}_input")),
                chip_name: chip.name.clone(),
                limits: Limits {
                    max: limit(chip, *index, "max"),
                    crit: limit(chip, *index, "crit"),
                },
            });
        }
    }
    descriptors.sort_by(|a, b| a.id.cmp(&b.id));
    descriptors
}

/// A driver-reported limit. Unset limits are often absurd (NVMe reports
/// 65261 °C), so anything that could not be a real threshold is dropped.
fn limit(chip: &Chip, index: u8, kind: &str) -> Option<Celsius> {
    read_celsius(&chip.dir.join(format!("temp{index}_{kind}")))
        .ok()
        .filter(|limit| limit.0 > 0.0 && PLAUSIBLE_C.contains(&limit.0))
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
    use crate::testkit::{FakeChip, FakeSysfs};

    const TCTL: &str = "k10temp:Tctl";

    /// A tree with one CPU sensor, and a source watching the given specs.
    fn cpu(specs: &[SensorSpec]) -> (tempfile::TempDir, FakeChip, RealHwmonSource) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let chip = tree.add_chip("k10temp").expect("chip");
        chip.add_temp(1, Some("Tctl"), 72_500).expect("temp");
        let source = RealHwmonSource::new(dir.path());
        source.watch(specs);
        (dir, chip, source)
    }

    /// The watched CPU temperature, if it is readable.
    fn value(source: &RealHwmonSource, now: Instant) -> Option<f32> {
        let readings = source.read(now).expect("read");
        readings.get(&SensorId::from(TCTL)).map(|r| r.value.0)
    }

    #[test]
    fn only_watched_sensors_are_read() {
        let (_dir, chip, source) = cpu(&[SensorSpec::every_tick(TCTL)]);
        chip.add_temp(3, Some("Tccd1"), 50_000).expect("temp");
        let readings = source.read(Instant::now()).expect("read");
        assert_eq!(readings.len(), 1);
        assert_eq!(readings[&SensorId::from(TCTL)].value, Celsius(72.5));
    }

    #[test]
    fn a_qualified_id_is_honoured_and_echoed_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let chip = tree.add_chip("nvme").expect("chip");
        chip.add_temp(1, Some("Composite"), 41_000).expect("temp");
        chip.set_device("nvme0", &[("serial", "S1")])
            .expect("device");
        let source = RealHwmonSource::new(dir.path());
        source.watch(&[SensorSpec::every_tick("nvme@S1:Composite")]);
        let readings = source.read(Instant::now()).expect("read");
        assert!(readings.contains_key(&SensorId::from("nvme@S1:Composite")));
    }

    #[test]
    fn a_slow_sensor_is_cached_between_polls() {
        let mut spec = SensorSpec::every_tick(TCTL);
        spec.poll_interval = Some(Duration::from_secs(60));
        let (_dir, chip, source) = cpu(&[spec]);
        let start = Instant::now();
        assert_eq!(value(&source, start), Some(72.5));

        chip.add_temp(1, None, 80_000).expect("temp");
        assert_eq!(value(&source, start + Duration::from_secs(59)), Some(72.5));
        assert_eq!(value(&source, start + Duration::from_secs(60)), Some(80.0));
    }

    #[test]
    fn a_frozen_sensor_fails_until_it_moves_again() {
        let mut spec = SensorSpec::every_tick(TCTL);
        spec.stuck_after = Some(Duration::from_secs(30));
        let (_dir, chip, source) = cpu(&[spec]);
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);

        assert_eq!(value(&source, at(0)), Some(72.5));
        assert_eq!(value(&source, at(29)), Some(72.5));
        assert_eq!(value(&source, at(30)), None);
        assert_eq!(value(&source, at(40)), None);

        chip.add_temp(1, None, 72_600).expect("temp");
        assert_eq!(value(&source, at(50)), Some(72.6));
    }

    #[test]
    fn a_sensor_that_arrives_late_or_moves_is_picked_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let source = RealHwmonSource::new(dir.path());
        source.watch(&[SensorSpec::every_tick(TCTL)]);
        let start = Instant::now();
        assert_eq!(value(&source, start), None);

        let first = tree.add_chip("k10temp").expect("chip");
        first.add_temp(1, Some("Tctl"), 50_000).expect("temp");
        assert_eq!(value(&source, start + RESCAN_INTERVAL), Some(50.0));

        // A driver reload gives the same chip a new hwmonN.
        std::fs::remove_dir_all(first.dir()).expect("unload");
        let second = tree.add_chip("k10temp").expect("chip");
        second.add_temp(1, Some("Tctl"), 51_000).expect("temp");
        assert_eq!(value(&source, start + RESCAN_INTERVAL * 2), None);
        assert_eq!(value(&source, start + RESCAN_INTERVAL * 3), Some(51.0));
    }

    #[test]
    fn disks_are_polled_slowly_by_default() {
        assert_eq!(default_poll("drivetemp"), DRIVETEMP_POLL);
        assert_eq!(default_poll("k10temp"), Duration::ZERO);
    }

    #[test]
    fn faults_and_impossible_values_are_omitted() {
        let (_dir, chip, source) = cpu(&[SensorSpec::every_tick(TCTL)]);
        let start = Instant::now();
        chip.add_temp(1, None, 200_000).expect("temp");
        assert_eq!(value(&source, start), None);

        chip.add_temp(1, None, 60_000).expect("temp");
        chip.write_raw("temp1_fault", "1").expect("fault");
        assert_eq!(value(&source, start + RESCAN_INTERVAL), None);

        chip.write_raw("temp1_fault", "0").expect("fault");
        assert_eq!(value(&source, start + RESCAN_INTERVAL * 2), Some(60.0));
    }

    #[test]
    fn an_overheating_part_is_still_a_reading() {
        let (_dir, chip, source) = cpu(&[SensorSpec::every_tick(TCTL)]);
        chip.add_temp(1, None, 125_000).expect("temp");
        assert_eq!(value(&source, Instant::now()), Some(125.0));
    }

    #[test]
    fn limits_come_from_the_driver_unless_they_are_placeholders() {
        let (_dir, chip, source) = cpu(&[]);
        chip.write_raw("temp1_crit", "84850").expect("crit");
        chip.write_raw("temp1_max", "65261850").expect("max");
        let sensors = source.discover().expect("discover");
        assert_eq!(sensors[0].limits.crit, Some(Celsius(84.85)));
        assert_eq!(sensors[0].limits.max, None);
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
        let sensors = RealHwmonSource::new(dir.path())
            .discover()
            .expect("discover");
        let ids: Vec<&str> = sensors.iter().map(|sensor| sensor.id.as_str()).collect();
        assert_eq!(
            ids,
            ["drivetemp@naa.5000AA:temp1", "drivetemp@naa.5000BB:temp1"]
        );
    }

    #[test]
    fn a_label_repeated_within_a_chip_keeps_ids_unique() {
        let (_dir, chip, source) = cpu(&[]);
        chip.add_temp(2, Some("Tctl"), 40_000).expect("temp");
        let sensors = source.discover().expect("discover");
        assert_eq!(sensors[0].id, SensorId::from("k10temp:Tctl#1"));
        assert_eq!(sensors[1].id, SensorId::from("k10temp:Tctl#2"));
    }

    #[test]
    fn a_missing_hwmon_root_is_an_error() {
        let source = RealHwmonSource::new("/nonexistent/hwmon/root");
        assert!(matches!(source.discover(), Err(SensorError::Hwmon(_))));
    }
}
