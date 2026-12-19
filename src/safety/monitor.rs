//! The monitor thread.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Instant;

use tokio::sync::watch;

use crate::actuator::Actuator;
use crate::ipc::SafetyStatus;

use super::{Assessor, Fault, Heartbeat, SafetyConfig, Severity};

/// Heartbeats that may queue before the loop starts dropping them.
const QUEUE: usize = 32;

/// The control loop's end of the channel to the monitor.
#[derive(Clone)]
pub struct WatchdogHandle {
    /// Closed when the last handle is dropped, which stops the monitor.
    sender: SyncSender<Heartbeat>,
}

impl WatchdogHandle {
    /// Report a tick. Never blocks: if the monitor is lagging, a heartbeat is
    /// dropped, and enough of those in a row count as silence.
    pub fn ping(&self, heartbeat: Heartbeat) {
        let _ = self.sender.try_send(heartbeat);
    }
}

/// Start the monitor.
///
/// It gets its own OS thread rather than a Tokio task, so a runtime wedged by
/// a hung driver cannot take it down too.
///
/// # Errors
///
/// Returns an I/O error if the thread cannot be created.
pub fn spawn(
    config: SafetyConfig,
    actuator: Arc<dyn Actuator>,
) -> std::io::Result<(
    WatchdogHandle,
    watch::Receiver<SafetyStatus>,
    JoinHandle<()>,
)> {
    let (sender, receiver) = sync_channel(QUEUE);
    let (status_tx, status_rx) = watch::channel(SafetyStatus::Ok);
    let thread = std::thread::Builder::new()
        .name("safety".to_owned())
        .spawn(move || {
            run(
                Assessor::new(config),
                actuator.as_ref(),
                &receiver,
                &status_tx,
            )
        })?;
    Ok((WatchdogHandle { sender }, status_rx, thread))
}

/// Judge heartbeats until every handle is dropped.
fn run(
    mut assessor: Assessor,
    actuator: &dyn Actuator,
    heartbeats: &Receiver<Heartbeat>,
    status: &watch::Sender<SafetyStatus>,
) {
    let mut last = Instant::now();
    loop {
        let fault = match heartbeats.recv_timeout(assessor.config().heartbeat_timeout) {
            Ok(heartbeat) => {
                last = heartbeat.at;
                assessor.assess(&heartbeat)
            }
            Err(RecvTimeoutError::Timeout) => assessor.silence(last, Instant::now()),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        act(fault, actuator, status);
    }
}

/// Apply and publish a verdict. A latched failure is never downgraded.
fn act(fault: Option<Fault>, actuator: &dyn Actuator, status: &watch::Sender<SafetyStatus>) {
    if matches!(*status.borrow(), SafetyStatus::FullSpeed { .. }) {
        return;
    }
    let next = match fault {
        None => SafetyStatus::Ok,
        Some(fault) if fault.severity() == Severity::Warning => SafetyStatus::Warning {
            message: fault.to_string(),
        },
        Some(fault) => {
            actuator.latch_full_speed();
            tracing::error!(%fault, "forcing every fan to full speed until restarted");
            SafetyStatus::FullSpeed {
                reason: fault.to_string(),
            }
        }
    };
    status.send_if_modified(|current| {
        // The message carries live numbers; only a change of kind is news.
        if let (SafetyStatus::Ok, SafetyStatus::Warning { message }) = (&*current, &next) {
            tracing::warn!(fault = %message, "safety warning");
        }
        let changed = *current != next;
        *current = next;
        changed
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actuator::MockActuator;
    use crate::types::{Celsius, DutyCycle, PwmChannel, SensorId};
    use std::collections::HashMap;
    use std::time::Duration;

    /// A monitor over one owned channel, with a 95 °C limit on `cpu`.
    fn start(
        timeout: Duration,
    ) -> (
        Arc<MockActuator>,
        PwmChannel,
        WatchdogHandle,
        watch::Receiver<SafetyStatus>,
    ) {
        let actuator = Arc::new(MockActuator::empty());
        let channel = PwmChannel::new("/fake/hwmon0", 1);
        actuator.take_control(&channel).expect("take");
        let config = SafetyConfig {
            heartbeat_timeout: timeout,
            hard_limits: HashMap::from([(SensorId::from("cpu"), Celsius(95.0))]),
            ..SafetyConfig::default()
        };
        let (handle, status, _thread) = spawn(config, actuator.clone()).expect("spawn");
        (actuator, channel, handle, status)
    }

    fn at_temperature(value: f32) -> Heartbeat {
        let mut heartbeat = Heartbeat::empty(Instant::now());
        heartbeat
            .sensor_values
            .insert(SensorId::from("cpu"), Celsius(value));
        heartbeat
    }

    #[tokio::test]
    async fn a_critical_fault_latches_full_speed_for_good() {
        let (actuator, channel, handle, mut status) = start(Duration::from_secs(60));
        handle.ping(at_temperature(96.0));
        status.changed().await.expect("status");
        assert!(matches!(*status.borrow(), SafetyStatus::FullSpeed { .. }));
        assert_eq!(actuator.duty_log()[&channel], DutyCycle::MAX);

        // Cooling down changes nothing, and neither does the control loop.
        handle.ping(at_temperature(40.0));
        actuator.set_duty(&channel, DutyCycle(60)).expect("set");
        assert_eq!(actuator.duty_log()[&channel], DutyCycle::MAX);
    }

    #[tokio::test]
    async fn a_silent_control_loop_latches_full_speed() {
        let (actuator, channel, _handle, mut status) = start(Duration::from_millis(50));
        status.changed().await.expect("status");
        assert!(matches!(*status.borrow(), SafetyStatus::FullSpeed { .. }));
        assert_eq!(actuator.duty_log()[&channel], DutyCycle::MAX);
    }

    #[test]
    fn dropping_the_handle_stops_the_monitor_quietly() {
        let actuator = Arc::new(MockActuator::empty());
        let (handle, status, thread) = spawn(SafetyConfig::default(), actuator).expect("spawn");
        drop(handle);
        thread.join().expect("clean exit");
        assert_eq!(*status.borrow(), SafetyStatus::Ok);
    }
}
