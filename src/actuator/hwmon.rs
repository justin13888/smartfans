//! [`RealHwmonActuator`] — writes PWM channels in the kernel `hwmon` sysfs
//! tree.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

use crate::types::{DutyCycle, PwmChannel, Rpm};

use super::{Actuator, ActuatorError};

/// `pwmN_enable` value for software manual control.
const MANUAL_ENABLE: u8 = 1;

/// Actuator that writes `/sys/class/hwmon/hwmonX/pwmN`.
///
/// The original `pwmN_enable` value of every owned channel is mirrored to a
/// JSON file (`originals_path`) so that a supervisor or a fresh process can
/// restore the motherboard's automatic control after an unclean exit.
pub struct RealHwmonActuator {
    /// Path of the JSON file mirroring original `pwmN_enable` values.
    originals_path: PathBuf,
    /// Owned channels mapped to the `pwmN_enable` value to restore on release.
    owned: Mutex<HashMap<PwmChannel, u8>>,
}

/// One persisted `(channel, original enable value)` record.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OriginalEntry {
    /// hwmon directory of the channel.
    hwmon_path: PathBuf,
    /// PWM index of the channel.
    index: u8,
    /// The `pwmN_enable` value to restore.
    original_enable: u8,
}

impl RealHwmonActuator {
    /// Construct the actuator, loading any persisted originals for crash
    /// recovery.
    ///
    /// If `originals_path` already exists (a previous run crashed), its
    /// contents are loaded into the owned set so that [`Actuator::release_all`]
    /// can restore them even though [`Actuator::take_control`] was never called
    /// this session.
    ///
    /// # Errors
    ///
    /// Currently infallible, but returns [`Result`] so future path validation
    /// can be added without a breaking change.
    pub fn new(originals_path: impl Into<PathBuf>) -> Result<Self, ActuatorError> {
        let originals_path = originals_path.into();
        let mut owned = HashMap::new();
        for entry in load_originals(&originals_path) {
            owned.insert(
                PwmChannel::new(entry.hwmon_path, entry.index),
                entry.original_enable,
            );
        }
        Ok(Self {
            originals_path,
            owned: Mutex::new(owned),
        })
    }

    /// Lock the owned-channel map, recovering from a poisoned mutex.
    fn lock_owned(&self) -> MutexGuard<'_, HashMap<PwmChannel, u8>> {
        self.owned.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remove a channel from the owned set and re-persist (best-effort).
    fn forget(&self, channel: &PwmChannel) {
        let mut owned = self.lock_owned();
        owned.remove(channel);
        let _ = write_originals(&self.originals_path, &owned);
    }
}

impl Actuator for RealHwmonActuator {
    fn take_control(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        let original = read_enable(channel)?;

        // Persist BEFORE touching hardware: if the process dies between the
        // persist and the write, a supervisor can still restore the channel.
        {
            let mut owned = self.lock_owned();
            owned.insert(channel.clone(), original);
            write_originals(&self.originals_path, &owned).map_err(|source| ActuatorError::Io {
                channel: channel.clone(),
                source,
            })?;
        }

        if let Err(source) = write_value(&channel.enable_path(), MANUAL_ENABLE) {
            self.forget(channel);
            return Err(ActuatorError::Io {
                channel: channel.clone(),
                source,
            });
        }

        // Verify the chip accepted manual control; some fan headers revert.
        if let Ok(readback) = read_enable(channel)
            && readback != MANUAL_ENABLE
        {
            self.forget(channel);
            return Err(ActuatorError::TakeControlFailed {
                channel: channel.clone(),
                current: readback,
            });
        }

        Ok(())
    }

    fn set_duty(&self, channel: &PwmChannel, duty: DutyCycle) -> Result<(), ActuatorError> {
        if !self.lock_owned().contains_key(channel) {
            return Err(ActuatorError::NotOwned {
                channel: channel.clone(),
            });
        }
        write_value(&channel.pwm_path(), duty.0).map_err(|source| ActuatorError::Io {
            channel: channel.clone(),
            source,
        })
    }

    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        let original = {
            let mut owned = self.lock_owned();
            match owned.remove(channel) {
                Some(original) => {
                    let _ = write_originals(&self.originals_path, &owned);
                    original
                }
                // Idempotent: nothing to restore for an unowned channel.
                None => return Ok(()),
            }
        };
        write_value(&channel.enable_path(), original).map_err(|source| {
            ActuatorError::ReleaseFailed {
                channel: channel.clone(),
                source,
            }
        })
    }

    fn release_all(&self) {
        let mut owned = self.lock_owned();
        for (channel, &original) in owned.iter() {
            if let Err(err) = write_value(&channel.enable_path(), original) {
                tracing::error!(
                    channel = %channel,
                    error = %err,
                    "failed to restore pwm enable during release_all",
                );
            }
        }
        owned.clear();
        drop(owned);

        match fs::remove_file(&self.originals_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(
                error = %err,
                path = %self.originals_path.display(),
                "failed to remove pwm-originals file",
            ),
        }
    }

    fn tach(&self, channel: &PwmChannel) -> Result<Option<Rpm>, ActuatorError> {
        match fs::read_to_string(channel.tach_path()) {
            Ok(content) => Ok(content.trim().parse::<u32>().ok().map(Rpm)),
            // A missing or unreadable tach is normal (e.g. fan splitters).
            Err(_) => Ok(None),
        }
    }

    fn owned_channels(&self) -> Vec<PwmChannel> {
        self.lock_owned().keys().cloned().collect()
    }
}

/// Read and parse a channel's `pwmN_enable` value.
fn read_enable(channel: &PwmChannel) -> Result<u8, ActuatorError> {
    let content =
        fs::read_to_string(channel.enable_path()).map_err(|source| ActuatorError::Io {
            channel: channel.clone(),
            source,
        })?;
    content.trim().parse().map_err(|_| ActuatorError::Io {
        channel: channel.clone(),
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unparseable pwm enable value: {:?}", content.trim()),
        ),
    })
}

/// Write a `u8` value to a sysfs file, terminated with a newline.
fn write_value(path: &Path, value: u8) -> io::Result<()> {
    fs::write(path, format!("{value}\n"))
}

/// Atomically persist the owned-channel map to `path`.
fn write_originals(path: &Path, owned: &HashMap<PwmChannel, u8>) -> io::Result<()> {
    let entries: Vec<OriginalEntry> = owned
        .iter()
        .map(|(channel, &original_enable)| OriginalEntry {
            hwmon_path: channel.hwmon_path.clone(),
            index: channel.index,
            original_enable,
        })
        .collect();
    let json = serde_json::to_vec_pretty(&entries)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Write to a sibling temp file then rename, so a crash mid-write cannot
    // corrupt the file a supervisor relies on.
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &json)?;
    fs::rename(&tmp, path)
}

/// Load persisted originals, tolerating an absent or corrupt file.
fn load_originals(path: &Path) -> Vec<OriginalEntry> {
    let Ok(bytes) = fs::read(path) else {
        return Vec::new();
    };
    match serde_json::from_slice(&bytes) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %path.display(),
                "ignoring corrupt pwm-originals file",
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeSysfs;

    /// Build a fake tree with one `nct6798` chip and return `(dir, channel)`.
    fn one_channel() -> (tempfile::TempDir, PwmChannel) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let chip = tree.add_chip("nct6798").expect("chip");
        chip.add_pwm(1, 128, 5).expect("pwm");
        chip.add_fan(1, 1_200).expect("fan");
        let channel = PwmChannel::new(chip.dir(), 1);
        (dir, channel)
    }

    #[test]
    fn take_control_records_and_switches_to_manual() {
        let (dir, channel) = one_channel();
        let originals = dir.path().join("run/originals.json");
        let actuator = RealHwmonActuator::new(&originals).expect("actuator");

        actuator.take_control(&channel).expect("take control");
        assert_eq!(
            fs::read_to_string(channel.enable_path())
                .expect("read")
                .trim(),
            "1",
        );
        assert!(originals.exists());
        assert_eq!(actuator.owned_channels(), vec![channel]);
    }

    #[test]
    fn set_duty_writes_pwm_value() {
        let (dir, channel) = one_channel();
        let actuator = RealHwmonActuator::new(dir.path().join("o.json")).expect("actuator");
        actuator.take_control(&channel).expect("take control");

        actuator
            .set_duty(&channel, DutyCycle(200))
            .expect("set duty");
        assert_eq!(
            fs::read_to_string(channel.pwm_path()).expect("read").trim(),
            "200",
        );
    }

    #[test]
    fn set_duty_without_control_is_not_owned() {
        let (dir, channel) = one_channel();
        let actuator = RealHwmonActuator::new(dir.path().join("o.json")).expect("actuator");
        assert!(matches!(
            actuator.set_duty(&channel, DutyCycle(100)),
            Err(ActuatorError::NotOwned { .. }),
        ));
    }

    #[test]
    fn release_restores_original_enable() {
        let (dir, channel) = one_channel();
        let originals = dir.path().join("o.json");
        let actuator = RealHwmonActuator::new(&originals).expect("actuator");

        actuator.take_control(&channel).expect("take control");
        actuator.release(&channel).expect("release");
        assert_eq!(
            fs::read_to_string(channel.enable_path())
                .expect("read")
                .trim(),
            "5",
        );
        assert!(actuator.owned_channels().is_empty());
    }

    #[test]
    fn release_all_restores_and_removes_originals() {
        let (dir, channel) = one_channel();
        let originals = dir.path().join("o.json");
        let actuator = RealHwmonActuator::new(&originals).expect("actuator");

        actuator.take_control(&channel).expect("take control");
        actuator.release_all();
        assert_eq!(
            fs::read_to_string(channel.enable_path())
                .expect("read")
                .trim(),
            "5",
        );
        assert!(!originals.exists());
    }

    #[test]
    fn crash_recovery_restores_from_persisted_originals() {
        let (dir, channel) = one_channel();
        let originals = dir.path().join("o.json");

        // First "process": takes control, then "crashes" (drops without
        // releasing) leaving the channel in manual mode and the file on disk.
        {
            let actuator = RealHwmonActuator::new(&originals).expect("actuator");
            actuator.take_control(&channel).expect("take control");
        }
        assert_eq!(
            fs::read_to_string(channel.enable_path())
                .expect("read")
                .trim(),
            "1",
        );

        // Second "process": loads the persisted originals and restores.
        let recovered = RealHwmonActuator::new(&originals).expect("actuator");
        assert_eq!(recovered.owned_channels(), vec![channel.clone()]);
        recovered.release_all();
        assert_eq!(
            fs::read_to_string(channel.enable_path())
                .expect("read")
                .trim(),
            "5",
        );
    }

    #[test]
    fn release_of_unowned_channel_is_ok() {
        let (dir, channel) = one_channel();
        let actuator = RealHwmonActuator::new(dir.path().join("o.json")).expect("actuator");
        actuator.release(&channel).expect("release is idempotent");
    }

    #[test]
    fn tach_reads_fan_rpm() {
        let (dir, channel) = one_channel();
        let actuator = RealHwmonActuator::new(dir.path().join("o.json")).expect("actuator");
        assert_eq!(actuator.tach(&channel).expect("tach"), Some(Rpm(1_200)));
    }

    #[test]
    fn tach_of_missing_fan_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let chip = tree.add_chip("nct6798").expect("chip");
        chip.add_pwm(2, 0, 5).expect("pwm");
        let channel = PwmChannel::new(chip.dir(), 2);
        let actuator = RealHwmonActuator::new(dir.path().join("o.json")).expect("actuator");
        assert_eq!(actuator.tach(&channel).expect("tach"), None);
    }

    #[test]
    fn take_control_of_missing_channel_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let actuator = RealHwmonActuator::new(dir.path().join("o.json")).expect("actuator");
        let channel = PwmChannel::new(dir.path().join("hwmon9"), 1);
        assert!(matches!(
            actuator.take_control(&channel),
            Err(ActuatorError::Io { .. }),
        ));
    }

    #[test]
    fn corrupt_originals_file_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let originals = dir.path().join("o.json");
        fs::write(&originals, "not json").expect("write");
        let actuator = RealHwmonActuator::new(&originals).expect("actuator");
        assert!(actuator.owned_channels().is_empty());
    }
}
