//! Actuator subsystem: own PWM channels, set duty cycles, read tachometers.
//!
//! This is the only subsystem that writes to `/sys/class/hwmon/*/pwmN`. It
//! must leave every channel it touched in a safe state no matter how the
//! process exits, which is why [`RealHwmonActuator`] persists the original
//! `pwmN_enable` values to disk *before* it writes anything.
//!
//! Three implementations are provided:
//!
//! - [`RealHwmonActuator`] — writes the kernel `hwmon` sysfs tree.
//! - [`MockActuator`] — in-memory, for unit tests.
//! - [`RecordingActuator`] — wraps any actuator and logs every call.

mod hwmon;
mod mock;
mod recording;

pub use hwmon::RealHwmonActuator;
pub use mock::MockActuator;
pub use recording::{ActuatorEvent, RecordingActuator};

use crate::types::{DutyCycle, PwmChannel, Rpm};

/// Errors produced by the actuator subsystem.
#[derive(Debug, thiserror::Error)]
pub enum ActuatorError {
    /// An I/O error occurred while reading or writing a sysfs file.
    #[error("I/O error on channel {channel}: {source}")]
    Io {
        /// The channel involved.
        channel: PwmChannel,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// An operation referenced a channel that was never acquired with
    /// [`Actuator::take_control`].
    #[error("channel {channel} is not under our control")]
    NotOwned {
        /// The channel that is not owned.
        channel: PwmChannel,
    },

    /// Manual control was requested but the chip did not accept it: after
    /// writing `1` to `pwmN_enable`, the value read back was different.
    #[error("channel {channel}: cannot take control — unexpected enable value {current}")]
    TakeControlFailed {
        /// The channel that refused manual control.
        channel: PwmChannel,
        /// The `pwmN_enable` value observed after the write attempt.
        current: u8,
    },

    /// A channel's original control mode could not be restored on release.
    #[error("failed to release channel {channel}: {source}")]
    ReleaseFailed {
        /// The channel that could not be released.
        channel: PwmChannel,
        /// The underlying I/O error.
        source: std::io::Error,
    },
}

/// Controls a set of PWM fan channels.
///
/// Implementations are `Send + Sync`: the control loop and the safety monitor
/// both hold an `Arc<dyn Actuator>` and may call [`Actuator::release_all`]
/// concurrently with [`Actuator::set_duty`].
pub trait Actuator: Send + Sync {
    /// Assert exclusive control over a PWM channel.
    ///
    /// Records the original `pwmN_enable` value, persists it durably, then
    /// switches the channel to manual control. Must be called before
    /// [`Actuator::set_duty`] for that channel.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError`] if the channel cannot be read, persisted, or
    /// switched to manual control.
    fn take_control(&self, channel: &PwmChannel) -> Result<(), ActuatorError>;

    /// Set the PWM duty cycle for an owned channel.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError::NotOwned`] if the channel was not acquired
    /// with [`Actuator::take_control`], or [`ActuatorError::Io`] on a write
    /// failure.
    fn set_duty(&self, channel: &PwmChannel, duty: DutyCycle) -> Result<(), ActuatorError>;

    /// Release control of a channel, restoring its original `pwmN_enable`.
    ///
    /// Releasing a channel that is not owned is a no-op and succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError::ReleaseFailed`] if the original control mode
    /// cannot be written back.
    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError>;

    /// Release every currently-owned channel, best-effort.
    ///
    /// Called from the shutdown path, the panic hook, and the supervisor's
    /// restart loop. Logs each error but never stops on the first failure and
    /// never panics.
    fn release_all(&self);

    /// Read the tachometer (fan RPM) for a channel.
    ///
    /// Returns `Ok(None)` when the channel has no `fanN_input` file or the
    /// read fails transiently — a missing tach is normal for fan splitters.
    ///
    /// # Errors
    ///
    /// Returns [`ActuatorError`] only for non-transient failures.
    fn tach(&self, channel: &PwmChannel) -> Result<Option<Rpm>, ActuatorError>;

    /// Return the set of channels currently under our control.
    fn owned_channels(&self) -> Vec<PwmChannel>;
}
