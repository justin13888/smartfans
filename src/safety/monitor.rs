//! The monitor thread.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;
use std::time::Instant;

use tokio::sync::watch;

use crate::actuator::Actuator;
use crate::health::{Health, Severity};

use super::{Assessor, Fault, Heartbeat, SafetyConfig, Verdict};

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
    health: Health,
    keep_alive: impl Fn() + Send + 'static,
) -> std::io::Result<(WatchdogHandle, watch::Receiver<Verdict>, JoinHandle<()>)> {
    let (sender, receiver) = sync_channel(QUEUE);
    let (verdict_tx, verdict_rx) = watch::channel(Verdict::default());
    let thread = std::thread::Builder::new()
        .name("safety".to_owned())
        .spawn(move || {
            run(
                Assessor::new(config),
                actuator.as_ref(),
                &health,
                &receiver,
                &verdict_tx,
                keep_alive,
            )
        })?;
    Ok((WatchdogHandle { sender }, verdict_rx, thread))
}

/// Judge heartbeats until every handle is dropped.
fn run(
    mut assessor: Assessor,
    actuator: &dyn Actuator,
    health: &Health,
    messages: &Receiver<Message>,
    verdict: &watch::Sender<Verdict>,
    keep_alive: impl Fn(),
) {
    let mut last = Instant::now();
    let mut deadline = last + assessor.config().heartbeat_timeout;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        let faults = match messages.recv_timeout(wait) {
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
                vec![Fault::LoopSilent(now.saturating_duration_since(last))]
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        act(faults, actuator, health, verdict);
    }
}

/// Act on the faults found and report them. A latched failure stays latched, but
/// what else is wrong is still reported.
fn act(
    faults: Vec<Fault>,
    actuator: &dyn Actuator,
    health: &Health,
    verdict: &watch::Sender<Verdict>,
) {
    let previous = verdict.borrow().clone();
    let critical = faults
        .iter()
        .find(|fault| fault.severity() == Severity::Critical);
    if let Some(fault) = critical
        && previous.latched.is_none()
    {
        health.check_full_speed(&actuator.latch_full_speed());
        let what = if actuator.observes_only() {
            "Every fan would be at full speed until a restart"
        } else {
            "Every fan is at full speed until a restart"
        };
        health.raise(
            "full-speed",
            Severity::Critical,
            format!("{what}: {fault}"),
            "Fix the cause, then: sudo systemctl restart smartfansd",
        );
    }
    for fault in &faults {
        let (key, text) = (fault.key(), fault.to_string());
        health.raise(key, fault.severity(), text, fault.remedy());
    }
    let current: Vec<_> = faults.iter().map(Fault::key).collect();
    health.clear_others("fault:", &current);
    let next = Verdict {
        latched: previous.latched.clone().or_else(|| critical.cloned()),
        faults,
    };
    if next != previous {
        verdict.send_replace(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actuator::MockActuator;
    use crate::types::{Celsius, DutyCycle, GroupId, PwmChannel, SensorId};
    use std::collections::HashMap;
    use std::time::Duration;

    /// A monitor over one owned channel, with a 95 °C limit on `cpu`.
    fn start(
        timeout: Duration,
    ) -> (
        Arc<MockActuator>,
        PwmChannel,
        WatchdogHandle,
        watch::Receiver<Verdict>,
    ) {
        let actuator = Arc::new(MockActuator::empty());
        let channel = PwmChannel::new("/fake/hwmon0", 1);
        actuator.take_control(&channel).expect("take");
        let config = SafetyConfig {
            heartbeat_timeout: timeout,
            hard_limits: HashMap::from([(SensorId::from("cpu"), Celsius(95.0))]),
            ..SafetyConfig::default()
        };
        let (handle, status, _thread) =
            spawn(config, actuator.clone(), Health::default(), || ()).expect("spawn");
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
        assert!(status.borrow().latched.is_some());
        assert_eq!(actuator.duty_log()[&channel], DutyCycle::MAX);

        // Cooling down changes nothing, and neither does the control loop.
        handle.ping(at_temperature(40.0)).expect("ping");
        actuator.set_duty(&channel, DutyCycle(60)).expect("set");
        assert_eq!(actuator.duty_log()[&channel], DutyCycle::MAX);

        // What is wrong now is still reported next to what latched.
        let mut blind = at_temperature(40.0);
        blind.tach_misses.insert(GroupId::from("rear"), 5);
        handle.ping(blind).expect("ping");
        let seen =
            status.wait_for(|verdict| matches!(verdict.faults[..], [Fault::TachLost { .. }]));
        let reported = seen.await.expect("status").status().to_string();
        assert!(
            reported.contains("hard limit") && reported.contains("tachometer"),
            "{reported}"
        );
    }

    #[tokio::test]
    async fn a_silent_control_loop_latches_full_speed() {
        let (actuator, channel, _handle, mut status) = start(Duration::from_millis(50));
        status.changed().await.expect("status");
        assert!(status.borrow().latched.is_some());
        assert_eq!(actuator.duty_log()[&channel], DutyCycle::MAX);
    }

    #[test]
    fn dropping_the_handle_stops_the_monitor_quietly() {
        let actuator = Arc::new(MockActuator::empty());
        let (handle, status, thread) =
            spawn(SafetyConfig::default(), actuator, Health::default(), || ()).expect("spawn");
        drop(handle);
        thread.join().expect("clean exit");
        assert_eq!(*status.borrow(), Verdict::default());
    }

    #[test]
    fn only_heartbeats_keep_systemd_satisfied() {
        let actuator = Arc::new(MockActuator::empty());
        let (alive, pings) = std::sync::mpsc::channel();
        let config = SafetyConfig {
            heartbeat_timeout: Duration::from_millis(20),
            ..SafetyConfig::default()
        };
        let (handle, _status, _thread) = spawn(config, actuator, Health::default(), move || {
            alive.send(()).expect("the test is listening");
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
