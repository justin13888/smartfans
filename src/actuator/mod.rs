//! Actuator subsystem: own PWM channels, set duties, read tachometers.

mod hwmon;
mod mock;
mod observe;
mod originals;

pub use hwmon::RealHwmonActuator;
pub(crate) use hwmon::drive_full_speed;
pub use mock::MockActuator;
pub use observe::ObservingActuator;

use std::path::Path;

use crate::hwmon::HwmonError;
use crate::types::{DutyCycle, PwmChannel, PwmMode, Rpm};

/// Errors produced by the actuator subsystem.
#[derive(Debug, thiserror::Error)]
pub enum ActuatorError {
    /// A sysfs attribute could not be read or written.
    #[error(transparent)]
    Hwmon(HwmonError),

    /// The record of firmware settings could not be read or written.
    #[error("the record of firmware fan settings is unusable: {0}")]
    Record(std::io::Error),

    /// A channel was used without [`Actuator::take_control`].
    #[error("channel {channel} is not under our control")]
    NotOwned {
        /// The channel.
        channel: PwmChannel,
    },

    /// The chip would not switch a channel to manual control.
    #[error("channel {channel} refused manual control (pwm enable stayed {enable})")]
    ControlRefused {
        /// The channel.
        channel: PwmChannel,
        /// The `pwmN_enable` value read back.
        enable: u8,
    },

    /// A header does not support the requested output type.
    #[error("channel {channel} cannot be switched to {mode:?} mode")]
    ModeRefused {
        /// The channel.
        channel: PwmChannel,
        /// The mode asked for.
        mode: PwmMode,
    },

    /// The chip would not go back to its original mode.
    #[error("channel {channel} was not restored: wanted pwm enable {expected}, found {enable}")]
    NotRestored {
        /// The channel.
        channel: PwmChannel,
        /// The original `pwmN_enable` value.
        expected: u8,
        /// The value read back.
        enable: u8,
    },
}

/// Evidence that something else is driving a channel too, usually the firmware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interference {
    /// The `pwmN_enable` value found.
    pub enable: u8,
    /// The `pwmN` value found.
    pub duty: DutyCycle,
}

/// The channels a record says are under manual control.
///
/// # Errors
///
/// Returns [`ActuatorError::Record`] if a record exists but is unusable.
pub(crate) fn recorded_channels(path: &Path) -> Result<Vec<PwmChannel>, ActuatorError> {
    let originals = originals::Originals::load(path.into()).map_err(ActuatorError::Record)?;
    Ok(originals.channels())
}

/// Controls a set of PWM fan channels.
///
/// Shared between the control loop and the safety monitor, which may call it
/// at the same time.
pub trait Actuator: Send + Sync {
    /// Whether commands have no effect on the hardware.
    fn observes_only(&self) -> bool {
        false
    }

    /// Take a channel over from the firmware, returning the duty it is running
    /// at. Its original state is made durable first.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError`] if the channel cannot be read, recorded or
    /// switched. It may still be owned, so the caller must release it or fail
    /// safe.
    fn take_control(&self, channel: &PwmChannel) -> Result<DutyCycle, ActuatorError>;

    /// Choose how an owned channel drives its fan, until it is released.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError`] if the channel is not owned, or the header
    /// does not support the mode.
    fn set_mode(&self, channel: &PwmChannel, mode: PwmMode) -> Result<(), ActuatorError>;

    /// Set an owned channel's duty, first checking that the previous one is
    /// still in force. If something else has changed the channel, control is
    /// taken back and the interference reported.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError`] if the channel is not owned or the write
    /// fails.
    fn set_duty(
        &self,
        channel: &PwmChannel,
        duty: DutyCycle,
    ) -> Result<Option<Interference>, ActuatorError>;

    /// Drive every owned channel at full speed, best effort, without waiting on
    /// anything that could hang for long. Safe to call from a panic hook.
    fn full_speed(&self);

    /// Like [`full_speed`](Actuator::full_speed), and from now on
    /// [`set_duty`](Actuator::set_duty) does the same whatever it is asked.
    fn latch_full_speed(&self);

    /// Hand a channel back to the firmware. Does nothing if it is not owned.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError`] if the original state could not be confirmed;
    /// the channel then stays owned.
    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError>;

    /// Hand every channel back, attempting all of them.
    ///
    /// # Errors
    ///
    /// Returns the last failure.
    fn release_all(&self) -> Result<(), ActuatorError> {
        let mut outcome = Ok(());
        for channel in self.owned_channels() {
            if let Err(error) = self.release(&channel) {
                tracing::error!(%channel, %error, "could not hand a channel back to the firmware");
                outcome = Err(error);
            }
        }
        outcome
    }

    /// Read a tachometer.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError`] if it cannot be read.
    fn tach(&self, channel: &PwmChannel) -> Result<Rpm, ActuatorError>;

    /// Every channel currently owned.
    fn owned_channels(&self) -> Vec<PwmChannel>;
}
