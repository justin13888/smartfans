//! [`RealHwmonActuator`] — the only code that writes PWM attributes.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use crate::hwmon::{HwmonError, attr};
use crate::types::{DutyCycle, PwmChannel, PwmMode, Rpm};

use super::originals::{Original, Originals};
use super::registers::{Registers, Sysfs};
use super::{Actuator, ActuatorError, Interference};

/// `pwmN_enable` value for software control.
const MANUAL: u8 = 1;
/// `pwmN_enable` value for "fan at full speed, no control".
const UNCONTROLLED: u8 = 0;
/// How long to wait for another thread's hardware write before giving up. It
/// may be waiting for full speed to be confirmed.
const LOCK_PATIENCE: Duration = Duration::from_secs(4);

/// Duties may read back this far from what was written, as some chips have
/// fewer than 256 steps.
const QUANTISATION: u8 = 8;

/// How long a chip may take to do as it is told.
///
/// `pwmN` often reads the chip's output rather than the last value written, and
/// drivers cache it for a second or two.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Patience {
    /// How long a duty may still read as an earlier one.
    pub settle: Duration,
    /// How long to wait for full speed to read back.
    pub confirm: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self {
            settle: Duration::from_secs(5),
            confirm: Duration::from_secs(3),
        }
    }
}

/// The channels under control.
struct Owned {
    /// What to restore.
    originals: Originals,
    /// What each channel has been told.
    orders: HashMap<PwmChannel, Orders>,
}

/// The duties a channel was given, and what it made of them.
#[derive(Debug)]
struct Orders {
    /// Recent duties and when they were written, oldest first. Never empty.
    recent: VecDeque<(Instant, DutyCycle)>,
    /// What the latest duty reads back as, on a chip with fewer steps.
    reads_as: Option<DutyCycle>,
}

impl Orders {
    /// A channel known to be running at `duty`.
    fn starting_at(now: Instant, duty: DutyCycle) -> Self {
        Self {
            recent: VecDeque::from([(now, duty)]),
            reads_as: None,
        }
    }

    /// Note a write.
    fn push(&mut self, now: Instant, duty: DutyCycle) {
        self.recent.push_back((now, duty));
        self.reads_as = None;
    }

    /// Whether `found` can be explained by the duties written, given that the
    /// chip may be up to `settle` behind and pass through values in between.
    fn explain(&mut self, found: DutyCycle, now: Instant, settle: Duration) -> bool {
        // Keep the duty that was in force when the window began.
        while self
            .recent
            .get(1)
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= settle)
        {
            self.recent.pop_front();
        }
        let duties = || self.recent.iter().map(|(_, duty)| duty.0);
        let low = duties().min().unwrap_or(0).saturating_sub(QUANTISATION);
        let high = duties().max().unwrap_or(255).saturating_add(QUANTISATION);
        let explained = (low..=high).contains(&found.0);
        if explained && self.recent.len() == 1 {
            self.reads_as = Some(found);
        }
        explained
    }

    /// Whether the chip has this duty, or has been told and is getting there.
    fn has(&self, duty: DutyCycle, found: DutyCycle) -> bool {
        self.recent.back().is_some_and(|(_, last)| *last == duty)
            && (found == duty || self.reads_as == Some(found) || self.recent.len() > 1)
    }
}

/// Drives PWM channels through sysfs.
///
/// A channel is owned from the moment its original state is safely on disk
/// until that state is confirmed restored, across restarts of the daemon.
pub struct RealHwmonActuator {
    /// Owned channels and what to restore. The lock is held across hardware
    /// writes, so writes from different threads cannot interleave.
    owned: Mutex<Owned>,
    /// Once set, the only duty this actuator writes is full speed.
    latched: AtomicBool,
    /// The chips.
    registers: Arc<dyn Registers>,
    /// How long they may take.
    patience: Patience,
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
        Self::with_registers(originals_path, Arc::new(Sysfs), Patience::default())
    }

    /// Like [`new`](Self::new), for chips reached some other way.
    ///
    /// # Errors
    ///
    /// As for [`new`](Self::new).
    pub(crate) fn with_registers(
        originals_path: impl Into<PathBuf>,
        registers: Arc<dyn Registers>,
        patience: Patience,
    ) -> Result<Self, ActuatorError> {
        let originals = Originals::load(originals_path.into()).map_err(ActuatorError::Record)?;
        Ok(Self {
            owned: Mutex::new(Owned {
                originals,
                orders: HashMap::new(),
            }),
            latched: AtomicBool::new(false),
            registers,
            patience,
        })
    }

    /// Lock the owned channels. The map is valid even if a holder panicked.
    fn lock(&self) -> MutexGuard<'_, Owned> {
        self.owned.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Owned {
    /// Check that a channel may be written to.
    fn require(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        if self.originals.get(channel).is_some() {
            Ok(())
        } else {
            Err(ActuatorError::NotOwned {
                channel: channel.clone(),
            })
        }
    }
}

impl Actuator for RealHwmonActuator {
    fn take_control(&self, channel: &PwmChannel) -> Result<DutyCycle, ActuatorError> {
        let mut owned = self.lock();
        let duty = self.registers.read(&channel.pwm_path())?;
        owned.orders.insert(
            channel.clone(),
            Orders::starting_at(Instant::now(), DutyCycle(duty)),
        );
        // A channel still owned from before a crash is in manual mode now;
        // recording that would lose what the firmware was doing.
        if owned.originals.get(channel).is_none() {
            let original = Original {
                enable: self.registers.read(&channel.enable_path())?,
                duty,
                mode: self.registers.read(&channel.mode_path()).ok(),
            };
            owned
                .originals
                .insert(channel, original)
                .map_err(ActuatorError::Record)?;
        }
        self.registers.write(&channel.enable_path(), MANUAL)?;
        let enable = self.registers.read(&channel.enable_path())?;
        if enable == MANUAL {
            Ok(DutyCycle(duty))
        } else {
            Err(ActuatorError::ControlRefused {
                channel: channel.clone(),
                enable,
            })
        }
    }

    fn set_mode(&self, channel: &PwmChannel, mode: PwmMode) -> Result<(), ActuatorError> {
        let owned = self.lock();
        owned.require(channel)?;
        let path = channel.mode_path();
        if self.registers.read(&path)? != mode as u8 {
            self.registers.write(&path, mode as u8)?;
        }
        if self.registers.read(&path)? == mode as u8 {
            Ok(())
        } else {
            Err(ActuatorError::ModeRefused {
                channel: channel.clone(),
                mode,
            })
        }
    }

    fn set_duty(
        &self,
        channel: &PwmChannel,
        duty: DutyCycle,
    ) -> Result<Option<Interference>, ActuatorError> {
        let mut owned = self.lock();
        owned.require(channel)?;
        let registers = self.registers.as_ref();
        let found = Interference {
            enable: registers.read(&channel.enable_path())?,
            duty: DutyCycle(registers.read(&channel.pwm_path())?),
        };
        if self.latched.load(Ordering::SeqCst) {
            if found.is_full_speed() {
                return Ok(None);
            }
            command_full_speed(registers, channel)?;
            return Ok(Some(found));
        }
        let now = Instant::now();
        let orders = owned
            .orders
            .entry(channel.clone())
            .or_insert_with(|| Orders::starting_at(now, found.duty));
        let disturbed =
            found.enable != MANUAL || !orders.explain(found.duty, now, self.patience.settle);
        if disturbed {
            *orders = Orders::starting_at(now, found.duty);
        } else if orders.has(duty, found.duty) {
            // On some chips a write stalls the bus for milliseconds.
            return Ok(None);
        }
        if found.enable != MANUAL {
            registers.write(&channel.enable_path(), MANUAL)?;
        }
        registers.write(&channel.pwm_path(), duty.0)?;
        orders.push(now, duty);
        Ok(disturbed.then_some(found))
    }

    fn full_speed(&self) -> Result<(), ActuatorError> {
        // A panic hook may run while this very thread holds the lock, so give
        // up rather than deadlock. The fail-safe unit hook covers that case.
        let deadline = Instant::now() + LOCK_PATIENCE;
        let mut owned = loop {
            match self.owned.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => {
                    tracing::error!("could not force full speed: the fan driver is not responding");
                    return Err(ActuatorError::Unresponsive);
                }
            }
        };
        let channels = owned.originals.channels();
        let now = Instant::now();
        for channel in &channels {
            let orders = Orders::starting_at(now, DutyCycle::MAX);
            owned.orders.insert(channel.clone(), orders);
        }
        let failures = drive_full_speed(self.registers.as_ref(), &channels, self.patience.confirm);
        let mut outcome = Ok(());
        for (channel, error) in failures {
            tracing::error!("could not force {channel} to full speed: {error}");
            outcome = Err(error);
        }
        outcome
    }

    fn latch_full_speed(&self) -> Result<(), ActuatorError> {
        // Set first: a write already in progress finishes before full_speed
        // gets the lock, and every later one sees the latch.
        self.latched.store(true, Ordering::SeqCst);
        self.full_speed()
    }

    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        let mut owned = self.lock();
        let Some(original) = owned.originals.get(channel) else {
            return Ok(());
        };
        if let Err(error) = restore(self.registers.as_ref(), channel, original) {
            // Neither we nor the firmware can be relied on to drive it now.
            let channel = std::slice::from_ref(channel);
            let failures =
                drive_full_speed(self.registers.as_ref(), channel, self.patience.confirm);
            return Err(failures
                .into_iter()
                .next()
                .map_or(error, |(_, worse)| worse));
        }
        // Only now is it safe to forget how the firmware had it.
        owned.orders.remove(channel);
        owned
            .originals
            .remove(channel)
            .map_err(ActuatorError::Record)
    }

    fn tach(&self, channel: &PwmChannel) -> Result<Rpm, ActuatorError> {
        Ok(Rpm(attr::read(&channel.tach_path())?))
    }

    fn owned_channels(&self) -> Vec<PwmChannel> {
        self.lock().originals.channels()
    }
}

impl Interference {
    /// Whether the fan gets all the power there is.
    fn is_full_speed(self) -> bool {
        self.enable == UNCONTROLLED || (self.enable == MANUAL && self.duty == DutyCycle::MAX)
    }
}

/// Force channels to full speed and confirm it, returning those that could not
/// be confirmed and why.
///
/// All of them are told before waiting for any, since the chip may take `confirm`
/// to show it.
pub(crate) fn drive_full_speed(
    registers: &dyn Registers,
    channels: &[PwmChannel],
    confirm: Duration,
) -> Vec<(PwmChannel, ActuatorError)> {
    let mut failures = Vec::new();
    let mut waiting = Vec::new();
    for channel in channels {
        match command_full_speed(registers, channel) {
            Ok(()) => waiting.push(channel),
            Err(error) => failures.push((channel.clone(), error)),
        }
    }
    let look = |channel: &PwmChannel| -> Result<Interference, HwmonError> {
        Ok(Interference {
            enable: registers.read(&channel.enable_path())?,
            // Without control, the duty means nothing and may be unreadable.
            duty: DutyCycle(registers.read(&channel.pwm_path()).unwrap_or(0)),
        })
    };
    let deadline = Instant::now() + confirm;
    loop {
        waiting.retain(|channel| !look(channel).is_ok_and(Interference::is_full_speed));
        if waiting.is_empty() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20).min(confirm));
    }
    for channel in waiting {
        if give_up_control(registers, channel).is_ok() {
            continue;
        }
        // Not every driver can let go. Leave it told, and say it did not listen.
        let failure = command_full_speed(registers, channel)
            .and_then(|()| Ok(look(channel)?))
            .map_or_else(
                |error| error,
                |found| ActuatorError::NotFullSpeed {
                    channel: channel.clone(),
                    enable: found.enable,
                    duty: found.duty,
                },
            );
        failures.push((channel.clone(), failure));
    }
    failures
}

/// Tell a channel to run at full speed.
///
/// Prefers manual mode at maximum duty, because that reads back as a duty.
fn command_full_speed(
    registers: &dyn Registers,
    channel: &PwmChannel,
) -> Result<(), ActuatorError> {
    let manual = || -> Result<bool, HwmonError> {
        registers.write(&channel.enable_path(), MANUAL)?;
        registers.write(&channel.pwm_path(), DutyCycle::MAX.0)?;
        Ok(registers.read(&channel.enable_path())? == MANUAL)
    };
    if matches!(manual(), Ok(true)) {
        Ok(())
    } else {
        give_up_control(registers, channel)
    }
}

/// Set `pwmN_enable = 0`, which means "no control, full speed" in the hwmon
/// ABI. Some drivers reject it.
fn give_up_control(registers: &dyn Registers, channel: &PwmChannel) -> Result<(), ActuatorError> {
    registers.write(&channel.enable_path(), UNCONTROLLED)?;
    let enable = registers.read(&channel.enable_path())?;
    if enable == UNCONTROLLED {
        Ok(())
    } else {
        Err(ActuatorError::ControlRefused {
            channel: channel.clone(),
            enable,
        })
    }
}

/// Put a channel back as it was and confirm the chip agrees.
fn restore(
    registers: &dyn Registers,
    channel: &PwmChannel,
    original: Original,
) -> Result<(), ActuatorError> {
    if let Some(mode) = original.mode
        && registers.read(&channel.mode_path())? != mode
    {
        registers.write(&channel.mode_path(), mode)?;
    }
    if original.enable == MANUAL {
        registers.write(&channel.pwm_path(), original.duty)?;
    }
    registers.write(&channel.enable_path(), original.enable)?;
    let enable = registers.read(&channel.enable_path())?;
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
        assert!(
            !bench.channel.enable_path().exists(),
            "never creates attributes"
        );
        assert!(bench.record().exists());
        assert_eq!(
            actuator.owned_channels(),
            std::slice::from_ref(&bench.channel)
        );
    }

    #[test]
    fn interference_is_undone_and_reported() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        let set = |duty| {
            actuator
                .set_duty(&bench.channel, DutyCycle(duty))
                .expect("set")
        };
        actuator.take_control(&bench.channel).expect("take");
        assert_eq!(set(100), None);
        bench.chip.add_pwm(1, 98, 1).expect("a coarse chip");
        assert_eq!(set(100), None);

        bench.chip.add_pwm(1, 40, 5).expect("firmware takes over");
        let found = set(100).expect("noticed");
        assert_eq!((found.enable, found.duty), (5, DutyCycle(40)));
        assert_eq!(bench.hardware(), (1, 100));

        // Within a few seconds, 40 could still be the chip catching up.
        bench.chip.add_pwm(1, 20, 1).expect("another tool writes");
        assert!(set(100).is_some());
        assert_eq!(bench.hardware(), (1, 100));
        assert_eq!(set(120), None);
    }

    #[test]
    fn the_output_mode_is_set_and_restored() {
        let bench = Bench::new();
        bench.chip.write_raw("pwm1_mode", "1").expect("mode");
        let mode = || attr::read::<u8>(&bench.channel.mode_path()).expect("read");
        let actuator = bench.actuator();
        actuator.take_control(&bench.channel).expect("take");
        actuator
            .set_mode(&bench.channel, PwmMode::Dc)
            .expect("set mode");
        assert_eq!(mode(), 0);
        actuator.release(&bench.channel).expect("release");
        assert_eq!(mode(), 1);
    }

    #[test]
    fn a_header_without_output_modes_refuses_one() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        actuator.take_control(&bench.channel).expect("take");
        assert!(actuator.set_mode(&bench.channel, PwmMode::Dc).is_err());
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
    fn full_speed_is_forced_whatever_the_mode() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        actuator.take_control(&bench.channel).expect("take");
        bench
            .chip
            .add_pwm(1, 60, 5)
            .expect("firmware grabs it back");
        actuator.full_speed().expect("full speed");
        assert_eq!(bench.hardware(), (1, 255));

        // Without the latch, normal control may resume.
        actuator
            .set_duty(&bench.channel, DutyCycle(80))
            .expect("set");
        assert_eq!(bench.hardware(), (1, 80));
    }

    #[test]
    fn once_latched_no_lower_duty_reaches_the_hardware() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        actuator.take_control(&bench.channel).expect("take");
        actuator.latch_full_speed().expect("full speed");
        bench
            .chip
            .add_pwm(1, 60, 5)
            .expect("firmware grabs it back");
        actuator
            .set_duty(&bench.channel, DutyCycle(60))
            .expect("set");
        assert_eq!(bench.hardware(), (1, 255));

        actuator
            .release_all()
            .expect("an operator may still hand back");
        assert_eq!(bench.hardware().0, 5);
    }

    #[test]
    fn a_chip_that_will_not_take_a_duty_is_switched_to_uncontrolled() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        actuator.take_control(&bench.channel).expect("take");
        std::fs::remove_file(bench.channel.pwm_path()).expect("break the duty register");
        actuator.full_speed().expect("full speed");
        let enable: u8 = attr::read(&bench.channel.enable_path()).expect("read");
        assert_eq!(enable, UNCONTROLLED);
    }

    #[test]
    fn a_stuck_lock_cannot_hang_the_panic_hook() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        let _held = actuator.lock();
        assert!(matches!(
            actuator.full_speed(),
            Err(ActuatorError::Unresponsive)
        ));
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
    fn an_unreadable_tachometer_is_an_error() {
        let bench = Bench::new();
        let actuator = bench.actuator();
        assert_eq!(actuator.tach(&bench.channel).expect("read"), Rpm(1_200));
        let absent = PwmChannel::new(bench.chip.dir(), 2);
        assert!(actuator.tach(&absent).is_err());
    }

    /// The quirks of the `nct6687` driver, at a fiftieth of their real pace.
    mod lagging_chip {
        use super::*;
        use crate::testkit::Nct6687;

        const LAG: Duration = Duration::from_millis(30);
        const PATIENCE: Patience = Patience {
            settle: Duration::from_millis(100),
            confirm: Duration::from_millis(60),
        };

        /// The chip and an actuator that owns its one channel, running at 100.
        fn taken() -> (
            tempfile::TempDir,
            Arc<Nct6687>,
            RealHwmonActuator,
            PwmChannel,
        ) {
            let dir = tempfile::tempdir().expect("tempdir");
            let channel = PwmChannel::new(dir.path().join("hwmon0"), 3);
            let chip = Arc::new(Nct6687::new(LAG));
            chip.add_channel(channel.pwm_path(), 100);
            let record = dir.path().join("originals.json");
            let actuator = RealHwmonActuator::with_registers(record, chip.clone(), PATIENCE)
                .expect("actuator");
            let running = actuator.take_control(&channel).expect("take");
            assert_eq!(running, DutyCycle(100));
            (dir, chip, actuator, channel)
        }

        #[test]
        fn a_slow_answer_to_a_big_change_is_not_interference() {
            let (_dir, chip, actuator, channel) = taken();
            for step in 0..60_u8 {
                let duty = DutyCycle(100 + step.min(30) * 5);
                assert_eq!(actuator.set_duty(&channel, duty).expect("set"), None);
                std::thread::sleep(Duration::from_millis(4));
            }
            assert_eq!(chip.state(&channel.pwm_path()).1, 250);
        }

        #[test]
        fn an_unchanged_duty_is_written_once() {
            let (_dir, chip, actuator, channel) = taken();
            for _ in 0..40 {
                actuator.set_duty(&channel, DutyCycle(180)).expect("set");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(chip.state(&channel.pwm_path()), (1, 180, 1));
        }

        #[test]
        fn the_firmware_taking_over_is_undone_at_once() {
            let (_dir, chip, actuator, channel) = taken();
            actuator.set_duty(&channel, DutyCycle(180)).expect("set");
            chip.firmware_takes(&channel.pwm_path(), 30);
            let found = actuator.set_duty(&channel, DutyCycle(180)).expect("set");
            assert_eq!(found.map(|found| found.enable), Some(2));
            assert_eq!(
                actuator.set_duty(&channel, DutyCycle(180)).expect("set"),
                None
            );
            std::thread::sleep(LAG);
            assert_eq!(chip.state(&channel.pwm_path()).1, 180);
        }

        #[test]
        fn a_header_that_ignores_duties_keeps_being_reported() {
            let (_dir, chip, actuator, channel) = taken();
            chip.ignore_writes(&channel.pwm_path());
            let mut reports = 0;
            for _ in 0..50 {
                let found = actuator.set_duty(&channel, DutyCycle(200)).expect("set");
                reports += usize::from(found.is_some());
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(reports >= 3, "{reports}");
        }

        #[test]
        fn full_speed_is_confirmed_although_the_driver_cannot_let_go() {
            let (_dir, chip, actuator, channel) = taken();
            let path = channel.enable_path();
            assert!(chip.write(&path, UNCONTROLLED).is_err());
            let channels = std::slice::from_ref(&channel);
            let failures = drive_full_speed(chip.as_ref(), channels, PATIENCE.confirm);
            assert!(failures.is_empty(), "{failures:?}");
            assert_eq!(chip.state(&channel.pwm_path()).1, 255);

            actuator.latch_full_speed().expect("full speed");
            actuator.set_duty(&channel, DutyCycle(60)).expect("set");
            std::thread::sleep(LAG);
            assert_eq!(chip.state(&channel.pwm_path()).1, 255);
        }

        #[test]
        fn a_channel_that_does_not_reach_full_speed_is_an_error() {
            let (_dir, chip, _actuator, channel) = taken();
            let channels = std::slice::from_ref(&channel);
            let failure = || {
                drive_full_speed(chip.as_ref(), channels, PATIENCE.confirm)
                    .pop()
                    .map(|(_, error)| error)
            };
            chip.ignore_writes(&channel.pwm_path());
            assert!(matches!(
                failure(),
                Some(ActuatorError::NotFullSpeed {
                    duty: DutyCycle(100),
                    ..
                })
            ));
            chip.break_writes(&channel.pwm_path());
            assert!(matches!(failure(), Some(ActuatorError::Hwmon(_))));
        }

        #[test]
        fn the_firmware_gets_the_channel_back() {
            let (_dir, chip, actuator, channel) = taken();
            actuator.set_duty(&channel, DutyCycle(180)).expect("set");
            actuator.release(&channel).expect("release");
            assert_eq!(chip.state(&channel.pwm_path()).0, 2);
        }
    }
}
