//! [`MockActuator`] — an in-memory actuator for unit tests.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::types::{DutyCycle, PwmChannel, PwmMode, Rpm};

use super::{Actuator, ActuatorError, Interference};

/// In-memory actuator that records duty writes and never touches the
/// filesystem.
pub struct MockActuator {
    /// Channels currently under control.
    owned: Mutex<HashSet<PwmChannel>>,
    /// The most recent duty written to each channel.
    duties: Mutex<HashMap<PwmChannel, DutyCycle>>,
    /// Canned tachometer responses, keyed by channel.
    tach_values: HashMap<PwmChannel, Rpm>,
    /// Whether [`Actuator::release_all`] has been called at least once.
    released_all: Mutex<bool>,
    /// Whether full speed is latched.
    latched: AtomicBool,
}

impl MockActuator {
    /// Construct with a set of canned tachometer responses.
    #[must_use]
    pub fn new(tach_values: HashMap<PwmChannel, Rpm>) -> Self {
        Self {
            owned: Mutex::new(HashSet::new()),
            duties: Mutex::new(HashMap::new()),
            tach_values,
            released_all: Mutex::new(false),
            latched: AtomicBool::new(false),
        }
    }

    /// Construct with no tachometer data (every `tach` call fails).
    #[must_use]
    pub fn empty() -> Self {
        Self::new(HashMap::new())
    }

    /// Snapshot of the most recent duty written to each channel.
    #[must_use]
    pub fn duty_log(&self) -> HashMap<PwmChannel, DutyCycle> {
        self.duties
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether [`Actuator::release_all`] has been called at least once.
    #[must_use]
    pub fn was_released(&self) -> bool {
        *self
            .released_all
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Actuator for MockActuator {
    fn take_control(&self, channel: &PwmChannel) -> Result<DutyCycle, ActuatorError> {
        self.owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(channel.clone());
        Ok(self
            .duty_log()
            .get(channel)
            .copied()
            .unwrap_or(DutyCycle::MIN))
    }

    fn set_mode(&self, _channel: &PwmChannel, _mode: PwmMode) -> Result<(), ActuatorError> {
        Ok(())
    }

    fn set_duty(
        &self,
        channel: &PwmChannel,
        duty: DutyCycle,
    ) -> Result<Option<Interference>, ActuatorError> {
        if !self
            .owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(channel)
        {
            return Err(ActuatorError::NotOwned {
                channel: channel.clone(),
            });
        }
        self.duties
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                channel.clone(),
                if self.latched.load(Ordering::SeqCst) {
                    DutyCycle::MAX
                } else {
                    duty
                },
            );
        Ok(None)
    }

    fn full_speed(&self) -> Result<(), ActuatorError> {
        for channel in self.owned_channels() {
            self.duties
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(channel, DutyCycle::MAX);
        }
        Ok(())
    }

    fn latch_full_speed(&self) -> Result<(), ActuatorError> {
        self.latched.store(true, Ordering::SeqCst);
        self.full_speed()
    }

    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        self.owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(channel);
        Ok(())
    }

    fn release_all(&self) -> Result<(), ActuatorError> {
        self.owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        *self
            .released_all
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        Ok(())
    }

    fn tach(&self, channel: &PwmChannel) -> Result<Rpm, ActuatorError> {
        self.tach_values
            .get(channel)
            .copied()
            .ok_or_else(|| ActuatorError::NotOwned {
                channel: channel.clone(),
            })
    }

    fn owned_channels(&self) -> Vec<PwmChannel> {
        self.owned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel() -> PwmChannel {
        PwmChannel::new("/sys/class/hwmon/hwmon3", 1)
    }

    #[test]
    fn set_duty_requires_control() {
        let actuator = MockActuator::empty();
        assert!(matches!(
            actuator.set_duty(&channel(), DutyCycle(120)),
            Err(ActuatorError::NotOwned { .. }),
        ));

        actuator.take_control(&channel()).expect("take control");
        actuator
            .set_duty(&channel(), DutyCycle(120))
            .expect("set duty");
        assert_eq!(actuator.duty_log()[&channel()], DutyCycle(120));
    }

    #[test]
    fn release_all_sets_released_flag() {
        let actuator = MockActuator::empty();
        assert!(!actuator.was_released());
        actuator.release_all().expect("release");
        assert!(actuator.was_released());
    }

    #[test]
    fn tach_returns_canned_values() {
        let mut tachs = HashMap::new();
        tachs.insert(channel(), Rpm(900));
        let actuator = MockActuator::new(tachs);
        assert_eq!(actuator.tach(&channel()).expect("canned"), Rpm(900));
        let other = PwmChannel::new("/sys/class/hwmon/hwmon3", 9);
        assert!(actuator.tach(&other).is_err());
    }

    #[test]
    fn owned_channels_tracks_control() {
        let actuator = MockActuator::empty();
        actuator.take_control(&channel()).expect("take control");
        assert_eq!(actuator.owned_channels(), vec![channel()]);
        actuator.release(&channel()).expect("release");
        assert!(actuator.owned_channels().is_empty());
    }
}
