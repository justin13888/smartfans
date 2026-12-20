//! [`ObservingActuator`] — watches the fans without touching them.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::hwmon::attr;
use crate::types::{DutyCycle, PwmChannel, PwmMode, Rpm};

use super::{Actuator, ActuatorError, Interference};

/// Accepts every command and writes nothing, so the daemon can be tried out on
/// a machine whose fans it must not control. It contains no code that writes.
#[derive(Debug, Default)]
pub struct ObservingActuator {
    /// Channels that would be under control.
    owned: Mutex<HashSet<PwmChannel>>,
}

impl ObservingActuator {
    /// Lock the owned channels. The set is valid even if a holder panicked.
    fn lock(&self) -> MutexGuard<'_, HashSet<PwmChannel>> {
        self.owned.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Actuator for ObservingActuator {
    fn observes_only(&self) -> bool {
        true
    }

    fn take_control(&self, channel: &PwmChannel) -> Result<DutyCycle, ActuatorError> {
        let duty = DutyCycle(attr::read(&channel.pwm_path())?);
        self.lock().insert(channel.clone());
        Ok(duty)
    }

    fn set_mode(&self, _channel: &PwmChannel, _mode: PwmMode) -> Result<(), ActuatorError> {
        Ok(())
    }

    fn set_duty(
        &self,
        _channel: &PwmChannel,
        _duty: DutyCycle,
    ) -> Result<Option<Interference>, ActuatorError> {
        Ok(None)
    }

    fn full_speed(&self) -> Result<(), ActuatorError> {
        Ok(())
    }

    fn latch_full_speed(&self) -> Result<(), ActuatorError> {
        Ok(())
    }

    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        self.lock().remove(channel);
        Ok(())
    }

    fn tach(&self, channel: &PwmChannel) -> Result<Rpm, ActuatorError> {
        Ok(Rpm(attr::read(&channel.tach_path())?))
    }

    fn owned_channels(&self) -> Vec<PwmChannel> {
        self.lock().iter().cloned().collect()
    }
}
