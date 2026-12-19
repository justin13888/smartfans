//! [`RealHwmonActuator`] — the only code that writes PWM attributes.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::hwmon::{HwmonError, attr};
use crate::types::{DutyCycle, PwmChannel, Rpm};

use super::originals::{Original, Originals};
use super::{Actuator, ActuatorError};

/// `pwmN_enable` value for software control.
const MANUAL: u8 = 1;

/// Drives PWM channels through sysfs.
///
/// A channel is owned from the moment its original state is safely on disk
/// until that state is confirmed restored, across restarts of the daemon.
pub struct RealHwmonActuator {
    /// Owned channels and what to restore. The lock is held across hardware
    /// writes, so writes from different threads cannot interleave.
    originals: Mutex<Originals>,
}

impl RealHwmonActuator {
    /// Construct the actuator, taking over any channels a killed predecessor
    /// left behind in the record at `originals_path`.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError::Record`] if such a record exists but is
    /// unusable.
    pub fn new(originals_path: impl Into<PathBuf>) -> Result<Self, ActuatorError> {
        let originals = Originals::load(originals_path.into()).map_err(ActuatorError::Record)?;
        Ok(Self {
            originals: Mutex::new(originals),
        })
    }

    /// Lock the owned channels. The map is valid even if a holder panicked.
    fn lock(&self) -> MutexGuard<'_, Originals> {
        self.originals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Actuator for RealHwmonActuator {
    fn take_control(&self, channel: &PwmChannel) -> Result<DutyCycle, ActuatorError> {
        let mut originals = self.lock();
        let duty = attr::read(&channel.pwm_path())?;
        // A channel still owned from before a crash is in manual mode now;
        // recording that would lose what the firmware was doing.
        if originals.get(channel).is_none() {
            let enable = attr::read(&channel.enable_path())?;
            originals
                .insert(channel, Original { enable, duty })
                .map_err(ActuatorError::Record)?;
        }
        attr::write(&channel.enable_path(), MANUAL)?;
        let enable: u8 = attr::read(&channel.enable_path())?;
        if enable == MANUAL {
            Ok(DutyCycle(duty))
        } else {
            Err(ActuatorError::ControlRefused {
                channel: channel.clone(),
                enable,
            })
        }
    }

    fn set_duty(&self, channel: &PwmChannel, duty: DutyCycle) -> Result<(), ActuatorError> {
        let originals = self.lock();
        if originals.get(channel).is_none() {
            return Err(ActuatorError::NotOwned {
                channel: channel.clone(),
            });
        }
        Ok(attr::write(&channel.pwm_path(), duty.0)?)
    }

    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        let mut originals = self.lock();
        let Some(original) = originals.get(channel) else {
            return Ok(());
        };
        restore(channel, original)?;
        // Only now is it safe to forget how the firmware had it.
        originals.remove(channel).map_err(ActuatorError::Record)
    }

    fn tach(&self, channel: &PwmChannel) -> Option<Rpm> {
        attr::read(&channel.tach_path()).ok().map(Rpm)
    }

    fn owned_channels(&self) -> Vec<PwmChannel> {
        self.lock().channels()
    }
}

/// Put a channel back as it was and confirm the chip agrees.
fn restore(channel: &PwmChannel, original: Original) -> Result<(), ActuatorError> {
    if original.enable == MANUAL {
        attr::write(&channel.pwm_path(), original.duty)?;
    }
    attr::write(&channel.enable_path(), original.enable)?;
    let enable: u8 = attr::read(&channel.enable_path())?;
    if enable == original.enable {
        Ok(())
    } else {
        Err(ActuatorError::NotRestored {
            channel: channel.clone(),
            expected: original.enable,
            enable,
        })
    }
}

impl From<HwmonError> for ActuatorError {
    fn from(error: HwmonError) -> Self {
        Self::Hwmon(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{FakeChip, FakeSysfs};

    /// One nct6798 channel at duty 128 under firmware control, and the path
    /// for its record.
    struct Bench {
        dir: tempfile::TempDir,
        chip: FakeChip,
        channel: PwmChannel,
    }

    impl Bench {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut tree = FakeSysfs::create(dir.path()).expect("tree");
            let chip = tree.add_chip("nct6798").expect("chip");
            chip.add_pwm(1, 128, 5).expect("pwm");
            chip.add_fan(1, 1_200).expect("fan");
            let channel = PwmChannel::new(chip.dir(), 1);
            Self { dir, chip, channel }
        }

        /// A daemon process's view of the hardware.
        fn actuator(&self) -> RealHwmonActuator {
            RealHwmonActuator::new(self.record()).expect("actuator")
        }

        fn record(&self) -> PathBuf {
            self.dir.path().join("run/originals.json")
        }

        /// `(pwm1_enable, pwm1)` as the chip has them.
        fn hardware(&self) -> (u8, u8) {
            let read = |file| attr::read(&self.chip.dir().join(file)).expect("read");
            (read("pwm1_enable"), read("pwm1"))
        }
    }

    #[test]
    fn control_is_taken_at_the_current_duty_and_handed_back() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        let duty = actuator.take_control(&bench.channel).expect("take");
        assert_eq!(duty, DutyCycle(128));
        assert_eq!(bench.hardware(), (1, 128));
        assert!(bench.record().exists());

        actuator
            .set_duty(&bench.channel, DutyCycle(200))
            .expect("set");
        assert_eq!(bench.hardware(), (1, 200));

        actuator.release(&bench.channel).expect("release");
        assert_eq!(bench.hardware().0, 5);
        assert!(!bench.record().exists());
        assert!(actuator.owned_channels().is_empty());
    }

    #[test]
    fn a_restart_after_a_kill_still_restores_the_firmware_mode() {
        let bench = Bench::new();
        let killed = bench.actuator();
        killed.take_control(&bench.channel).expect("take");
        drop(killed);
        assert_eq!(bench.hardware().0, 1);

        let restarted = bench.actuator();
        assert_eq!(
            restarted.owned_channels(),
            std::slice::from_ref(&bench.channel)
        );
        restarted.take_control(&bench.channel).expect("retake");
        restarted.release(&bench.channel).expect("release");
        assert_eq!(bench.hardware().0, 5);
    }

    #[test]
    fn a_channel_that_was_already_manual_gets_its_duty_back() {
        let bench = Bench::new();
        bench.chip.add_pwm(1, 90, 1).expect("pwm");
        let actuator = bench.actuator();
        actuator.take_control(&bench.channel).expect("take");
        actuator
            .set_duty(&bench.channel, DutyCycle(255))
            .expect("set");
        actuator.release(&bench.channel).expect("release");
        assert_eq!(bench.hardware(), (1, 90));
    }

    #[test]
    fn a_failed_restore_keeps_the_record() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        actuator.take_control(&bench.channel).expect("take");
        std::fs::remove_file(bench.channel.enable_path()).expect("break the chip");
        assert!(actuator.release(&bench.channel).is_err());
        assert!(bench.record().exists());
        assert_eq!(
            actuator.owned_channels(),
            std::slice::from_ref(&bench.channel)
        );
    }

    #[test]
    fn a_channel_must_be_taken_before_it_is_driven() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        assert!(matches!(
            actuator.set_duty(&bench.channel, DutyCycle(100)),
            Err(ActuatorError::NotOwned { .. }),
        ));
        assert_eq!(bench.hardware(), (5, 128));
        actuator
            .release(&bench.channel)
            .expect("nothing to release");
    }

    #[test]
    fn a_missing_channel_is_an_error_and_is_not_recorded() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        let absent = PwmChannel::new(bench.chip.dir(), 7);
        assert!(actuator.take_control(&absent).is_err());
        assert!(actuator.owned_channels().is_empty());
    }

    #[test]
    fn a_fan_without_a_tachometer_has_no_speed() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        assert_eq!(actuator.tach(&bench.channel), Some(Rpm(1_200)));
        assert_eq!(actuator.tach(&PwmChannel::new(bench.chip.dir(), 2)), None);
    }
}
