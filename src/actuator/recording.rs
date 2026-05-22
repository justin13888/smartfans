//! [`RecordingActuator`] — wraps an actuator and logs every mutating call.

use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use crate::types::{DutyCycle, PwmChannel, Rpm};

use super::{Actuator, ActuatorError};

/// One recorded mutating actuator call.
#[derive(Debug, Clone)]
pub enum ActuatorEvent {
    /// [`Actuator::take_control`] was called.
    TakeControl {
        /// The channel acquired.
        channel: PwmChannel,
        /// When the call was made.
        at: Instant,
    },
    /// [`Actuator::set_duty`] was called.
    SetDuty {
        /// The channel written.
        channel: PwmChannel,
        /// The duty cycle requested.
        duty: DutyCycle,
        /// When the call was made.
        at: Instant,
    },
    /// [`Actuator::release`] was called.
    Release {
        /// The channel released.
        channel: PwmChannel,
        /// When the call was made.
        at: Instant,
    },
    /// [`Actuator::release_all`] was called.
    ReleaseAll {
        /// When the call was made.
        at: Instant,
    },
}

/// Wraps another [`Actuator`] and records every mutating call for later
/// inspection by tests. Read-only calls (`tach`, `owned_channels`) are
/// forwarded without being logged.
pub struct RecordingActuator<A: Actuator> {
    /// The wrapped actuator that performs the real work.
    inner: A,
    /// The call log, in invocation order.
    log: Mutex<Vec<ActuatorEvent>>,
}

impl<A: Actuator> RecordingActuator<A> {
    /// Wrap `inner`, starting with an empty log.
    #[must_use]
    pub fn new(inner: A) -> Self {
        Self {
            inner,
            log: Mutex::new(Vec::new()),
        }
    }

    /// Consume the wrapper and return the full event log.
    #[must_use]
    pub fn into_log(self) -> Vec<ActuatorEvent> {
        self.log
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Return a snapshot of the event log without consuming the wrapper.
    #[must_use]
    pub fn snapshot_log(&self) -> Vec<ActuatorEvent> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Borrow the wrapped actuator.
    #[must_use]
    pub fn inner(&self) -> &A {
        &self.inner
    }

    /// Append an event to the log.
    fn record(&self, event: ActuatorEvent) {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

impl<A: Actuator> Actuator for RecordingActuator<A> {
    fn take_control(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        self.record(ActuatorEvent::TakeControl {
            channel: channel.clone(),
            at: Instant::now(),
        });
        self.inner.take_control(channel)
    }

    fn set_duty(&self, channel: &PwmChannel, duty: DutyCycle) -> Result<(), ActuatorError> {
        self.record(ActuatorEvent::SetDuty {
            channel: channel.clone(),
            duty,
            at: Instant::now(),
        });
        self.inner.set_duty(channel, duty)
    }

    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError> {
        self.record(ActuatorEvent::Release {
            channel: channel.clone(),
            at: Instant::now(),
        });
        self.inner.release(channel)
    }

    fn release_all(&self) {
        self.record(ActuatorEvent::ReleaseAll { at: Instant::now() });
        self.inner.release_all();
    }

    fn tach(&self, channel: &PwmChannel) -> Result<Option<Rpm>, ActuatorError> {
        self.inner.tach(channel)
    }

    fn owned_channels(&self) -> Vec<PwmChannel> {
        self.inner.owned_channels()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actuator::MockActuator;

    fn channel() -> PwmChannel {
        PwmChannel::new("/sys/class/hwmon/hwmon3", 1)
    }

    #[test]
    fn records_calls_in_order() {
        let recording = RecordingActuator::new(MockActuator::empty());
        recording.take_control(&channel()).expect("take control");
        recording
            .set_duty(&channel(), DutyCycle(80))
            .expect("set duty");
        recording
            .set_duty(&channel(), DutyCycle(90))
            .expect("set duty");
        recording.release_all();

        let log = recording.into_log();
        assert_eq!(log.len(), 4);
        assert!(matches!(log[0], ActuatorEvent::TakeControl { .. }));
        assert!(matches!(
            log[1],
            ActuatorEvent::SetDuty {
                duty: DutyCycle(80),
                ..
            },
        ));
        assert!(matches!(
            log[2],
            ActuatorEvent::SetDuty {
                duty: DutyCycle(90),
                ..
            },
        ));
        assert!(matches!(log[3], ActuatorEvent::ReleaseAll { .. }));
    }

    #[test]
    fn snapshot_does_not_consume() {
        let recording = RecordingActuator::new(MockActuator::empty());
        recording.take_control(&channel()).expect("take control");
        assert_eq!(recording.snapshot_log().len(), 1);
        assert_eq!(recording.snapshot_log().len(), 1);
    }

    #[test]
    fn delegates_to_inner_actuator() {
        let recording = RecordingActuator::new(MockActuator::empty());
        recording.take_control(&channel()).expect("take control");
        recording
            .set_duty(&channel(), DutyCycle(64))
            .expect("set duty");
        assert_eq!(recording.inner().duty_log()[&channel()], DutyCycle(64),);
    }

    #[test]
    fn read_only_calls_are_not_logged() {
        let recording = RecordingActuator::new(MockActuator::empty());
        let _ = recording.tach(&channel());
        let _ = recording.owned_channels();
        assert!(recording.snapshot_log().is_empty());
    }
}
