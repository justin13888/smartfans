//! The monitor thread.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::Instant;

use tokio::sync::watch;

use crate::actuator::Actuator;
use crate::ipc::SafetyStatus;

use super::{Assessor, Fault, Heartbeat, SafetyConfig, Severity};

/// Heartbeats that may queue before the loop starts dropping them.
const QUEUE: usize = 32;

/// The monitor thread has ended while the control loop still needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the safety monitor is not running")]
pub struct MonitorGone;

/// What the control loop tells the monitor.
enum Message {
    /// A tick has run.
    Heartbeat(Heartbeat),
    /// Judge by new thresholds from now on.
    Configure(SafetyConfig),
}

/// The control loop's end of the channel to the monitor.
#[derive(Clone)]
pub struct WatchdogHandle {
    /// Closed when the last handle is dropped, which stops the monitor.
    sender: SyncSender<Message>,
}

impl WatchdogHandle {
    /// Report a tick. Never blocks: if the monitor is lagging, a heartbeat is
    /// dropped, and enough of those in a row count as silence.
    ///
    /// # Errors
    ///
    /// Returns [`MonitorGone`] if nobody is watching any more.
    pub fn ping(&self, heartbeat: Heartbeat) -> Result<(), MonitorGone> {
        match self.sender.try_send(Message::Heartbeat(heartbeat)) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => Err(MonitorGone),
        }
    }

    /// Replace the thresholds, starting with the next heartbeat sent. Anything
    /// already latched stays latched.
    ///
    /// # Errors
    ///
    /// Returns [`MonitorGone`] if the monitor is not keeping up, in which case
    /// the old thresholds stay.
    pub fn reconfigure(&self, config: SafetyConfig) -> Result<(), MonitorGone> {
        self.sender
            .try_send(Message::Configure(config))
            .map_err(|_| MonitorGone)
    }
}

/// Start the monitor.
///
/// It gets its own OS thread rather than a Tokio task, so a runtime wedged by
/// a hung driver cannot take it down too.
///
/// `keep_alive` runs once per heartbeat received. It is what feeds the systemd
/// watchdog, so systemd restarts the daemon if either thread stops.
///
/// # Errors
///
/// Returns an I/O error if the thread cannot be created.
pub fn spawn(
    config: SafetyConfig,
    actuator: Arc<dyn Actuator>,
    keep_alive: impl Fn() + Send + 'static,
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
                keep_alive,
            )
        })?;
    Ok((WatchdogHandle { sender }, status_rx, thread))
}

/// Judge heartbeats until every handle is dropped.
fn run(
    mut assessor: Assessor,
    actuator: &dyn Actuator,
    messages: &Receiver<Message>,
    status: &watch::Sender<SafetyStatus>,
    keep_alive: impl Fn(),
) {
    let mut last = Instant::now();
    let mut deadline = last + assessor.config().heartbeat_timeout;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let fault = match messages.recv_timeout(wait) {
            Ok(Message::Heartbeat(heartbeat)) => {
                keep_alive();
                last = heartbeat.at;
                deadline = last + assessor.config().heartbeat_timeout;
                assessor.assess(&heartbeat)
            }
            Ok(Message::Configure(config)) => {
                assessor.reconfigure(config);
                deadline = last + assessor.config().heartbeat_timeout;
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                deadline = now + assessor.config().heartbeat_timeout;
                Some(Fault::LoopSilent(now.saturating_duration_since(last)))
            }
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
        let (handle, status, _thread) = spawn(config, actuator.clone(), || ()).expect("spawn");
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
        handle.ping(at_temperature(96.0)).expect("ping");
        status.changed().await.expect("status");
        assert!(matches!(*status.borrow(), SafetyStatus::FullSpeed { .. }));
        assert_eq!(actuator.duty_log()[&channel], DutyCycle::MAX);

        // Cooling down changes nothing, and neither does the control loop.
        handle.ping(at_temperature(40.0)).expect("ping");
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
        let (handle, status, thread) =
            spawn(SafetyConfig::default(), actuator, || ()).expect("spawn");
        drop(handle);
        thread.join().expect("clean exit");
        assert_eq!(*status.borrow(), SafetyStatus::Ok);
    }

    #[test]
    fn only_heartbeats_keep_systemd_satisfied() {
        let actuator = Arc::new(MockActuator::empty());
        let (alive, pings) = std::sync::mpsc::channel();
        let config = SafetyConfig {
            heartbeat_timeout: Duration::from_millis(20),
            ..SafetyConfig::default()
        };
        let (handle, _status, _thread) = spawn(config, actuator, move || {
            let _ = alive.send(());
        })
        .expect("spawn");
        handle.ping(Heartbeat::empty(Instant::now())).expect("ping");
        pings.recv_timeout(Duration::from_secs(5)).expect("fed");
        assert!(pings.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn a_dead_monitor_is_an_error_for_the_control_loop() {
        let (sender, receiver) = sync_channel(1);
        drop(receiver);
        let handle = WatchdogHandle { sender };
        assert_eq!(
            handle.ping(Heartbeat::empty(Instant::now())),
            Err(MonitorGone)
        );
    }
}
