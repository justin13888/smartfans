//! [`SafetyMonitor`] — watches heartbeats and escalates on detected failures.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::actuator::Actuator;
use crate::ipc::SafetyStatus;
use crate::types::{DutyCycle, GroupId, Rpm};

use super::{Clock, Escalation, Heartbeat, SafetyConfig, SafetyError};

/// Handle the control loop uses to send heartbeats to the monitor.
///
/// Cloning yields an additional sender. [`ping`](WatchdogHandle::ping) never
/// blocks: if the monitor is lagging the heartbeat is dropped, and the monitor
/// detects the resulting gap from the heartbeats' `tick_number`s.
#[derive(Clone)]
pub struct WatchdogHandle {
    /// Bounded channel to the monitor.
    sender: mpsc::Sender<Heartbeat>,
}

impl WatchdogHandle {
    /// Send a heartbeat, dropping it if the monitor's channel is full.
    pub fn ping(&self, heartbeat: Heartbeat) {
        let _ = self.sender.try_send(heartbeat);
    }
}

/// Monitors the control loop and escalates on detected failures.
///
/// Runs as a Tokio task; construct it with [`SafetyMonitor::new`] and spawn
/// [`run`](SafetyMonitor::run). `A` is `?Sized` so the daemon can share a
/// `dyn Actuator` with the control loop.
pub struct SafetyMonitor<A: Actuator + ?Sized, C: Clock> {
    /// Tuning parameters.
    config: SafetyConfig,
    /// Actuator driven on `SafeHigh` and `ReleaseAll` escalations.
    actuator: Arc<A>,
    /// Clock, injectable for deterministic tests.
    clock: C,
    /// Heartbeat channel from the control loop.
    receiver: mpsc::Receiver<Heartbeat>,
    /// Publishes the current safety status for the IPC snapshot.
    status_tx: watch::Sender<SafetyStatus>,
    /// Cancelled on a `ReleaseAll` escalation to signal daemon shutdown.
    shutdown: CancellationToken,
}

impl<A: Actuator + ?Sized + 'static, C: Clock> SafetyMonitor<A, C> {
    /// Construct the monitor.
    ///
    /// Returns the monitor, a [`WatchdogHandle`] for the control loop, and a
    /// [`watch::Receiver`] that tracks the current [`SafetyStatus`]. Spawn
    /// [`run`](SafetyMonitor::run) as a Tokio task; `shutdown` is cancelled if
    /// the monitor escalates to `ReleaseAll`.
    #[must_use]
    pub fn new(
        config: SafetyConfig,
        actuator: Arc<A>,
        clock: C,
        channel_capacity: usize,
        shutdown: CancellationToken,
    ) -> (Self, WatchdogHandle, watch::Receiver<SafetyStatus>) {
        let (heartbeat_tx, heartbeat_rx) = mpsc::channel(channel_capacity.max(1));
        let (status_tx, status_rx) = watch::channel(SafetyStatus::Ok);
        let monitor = Self {
            config,
            actuator,
            clock,
            receiver: heartbeat_rx,
            status_tx,
            shutdown,
        };
        (
            monitor,
            WatchdogHandle {
                sender: heartbeat_tx,
            },
            status_rx,
        )
    }

    /// Evaluate one heartbeat, returning the escalation to apply (if any).
    ///
    /// A pure function — its only input beyond the arguments is the injected
    /// clock. `current` is the escalation already in force; a candidate that
    /// is not strictly higher yields `None` (escalation is monotone).
    #[must_use]
    pub fn evaluate(
        &self,
        heartbeat: &Heartbeat,
        last_heartbeat_at: Instant,
        stall_starts: &HashMap<GroupId, Option<Instant>>,
        current: Option<Escalation>,
    ) -> Option<(Escalation, SafetyError)> {
        let candidate = self.detect(heartbeat, last_heartbeat_at, stall_starts)?;
        if Some(candidate.0) > current {
            Some(candidate)
        } else {
            None
        }
    }

    /// Run the monitor loop until the heartbeat channel closes or a
    /// `ReleaseAll` escalation fires.
    pub async fn run(mut self) {
        let mut current: Option<Escalation> = None;
        let mut last_heartbeat_at = self.clock.now();
        let mut last_heartbeat: Option<Heartbeat> = None;
        let mut stall_starts: HashMap<GroupId, Option<Instant>> = HashMap::new();
        let watchdog = Duration::from_millis(self.config.watchdog_timeout_ms.max(1));

        loop {
            match tokio::time::timeout(watchdog, self.receiver.recv()).await {
                // Every WatchdogHandle was dropped — a clean shutdown.
                Ok(None) => break,
                Ok(Some(heartbeat)) => {
                    last_heartbeat_at = heartbeat.at;
                    update_stall_starts(
                        &mut stall_starts,
                        &heartbeat,
                        self.clock.now(),
                        &self.config,
                    );
                    last_heartbeat = Some(heartbeat);
                }
                // The watchdog interval elapsed with no heartbeat.
                Err(_) => {}
            }

            let heartbeat = last_heartbeat
                .clone()
                .unwrap_or_else(|| Heartbeat::empty(self.clock.now()));
            if let Some((escalation, error)) =
                self.evaluate(&heartbeat, last_heartbeat_at, &stall_starts, current)
            {
                log_escalation(escalation, &error);
                current = Some(escalation);
                let _ = self.status_tx.send(status_for(escalation, &error));
            }

            match current {
                // Re-assert safe-high every tick: the control loop keeps
                // issuing its own duties, so the monitor must override them.
                Some(Escalation::SafeHigh) => self.apply_safe_high(),
                Some(Escalation::ReleaseAll) => {
                    let _ = self.actuator.release_all();
                    self.shutdown.cancel();
                    break;
                }
                Some(Escalation::Warn) | None => {}
            }
        }
    }

    /// Run the ordered failure checks, returning the first match.
    fn detect(
        &self,
        heartbeat: &Heartbeat,
        last_heartbeat_at: Instant,
        stall_starts: &HashMap<GroupId, Option<Instant>>,
    ) -> Option<(Escalation, SafetyError)> {
        // 1. A crossed hard limit → ReleaseAll.
        for (id, limit) in &self.config.hard_limits {
            if let Some(value) = heartbeat.sensor_values.get(id)
                && value.0 >= limit.0
            {
                return Some((
                    Escalation::ReleaseAll,
                    SafetyError::HardLimitCrossed {
                        id: id.clone(),
                        threshold: *limit,
                        value: *value,
                    },
                ));
            }
        }

        // 2. Too many consecutive sensor failures → SafeHigh.
        if self.config.max_consecutive_sensor_failures > 0 {
            for (id, count) in &heartbeat.sensor_miss_counts {
                if *count >= self.config.max_consecutive_sensor_failures {
                    return Some((
                        Escalation::SafeHigh,
                        SafetyError::ConsecutiveSensorFailures {
                            id: id.clone(),
                            count: *count,
                        },
                    ));
                }
            }
        }

        // 3. A fan stalled past tolerance → Warn.
        let now = self.clock.now();
        let tolerance = Duration::from_secs(u64::from(self.config.stall_tolerance_secs));
        for (group, tach) in &heartbeat.tach_readings {
            let duty = heartbeat
                .current_duties
                .get(group)
                .copied()
                .unwrap_or(DutyCycle::MIN);
            if *tach == Some(Rpm(0))
                && duty > self.config.stall_floor
                && let Some(Some(started)) = stall_starts.get(group)
                && now.saturating_duration_since(*started) >= tolerance
            {
                return Some((
                    Escalation::Warn,
                    SafetyError::FanStalled {
                        group: group.clone(),
                        duty,
                    },
                ));
            }
        }

        // 4. The control loop missed its heartbeat deadline → SafeHigh.
        let timeout = Duration::from_millis(self.config.watchdog_timeout_ms);
        let elapsed = now.saturating_duration_since(last_heartbeat_at);
        if elapsed > timeout {
            let overrun = elapsed.saturating_sub(timeout).as_millis();
            return Some((
                Escalation::SafeHigh,
                SafetyError::DeadlineMissed {
                    overrun_ms: u64::try_from(overrun).unwrap_or(u64::MAX),
                },
            ));
        }

        None
    }

    /// Force every owned channel to the configured safe-high duty.
    fn apply_safe_high(&self) {
        for channel in self.actuator.owned_channels() {
            if let Err(err) = self.actuator.set_duty(&channel, self.config.safe_high_duty) {
                tracing::error!(
                    channel = %channel,
                    error = %err,
                    "safe-high set_duty failed",
                );
            }
        }
    }
}

/// Maintain, per group, the instant a still-ongoing stall began.
fn update_stall_starts(
    stall_starts: &mut HashMap<GroupId, Option<Instant>>,
    heartbeat: &Heartbeat,
    now: Instant,
    config: &SafetyConfig,
) {
    for (group, tach) in &heartbeat.tach_readings {
        let duty = heartbeat
            .current_duties
            .get(group)
            .copied()
            .unwrap_or(DutyCycle::MIN);
        let stalling = *tach == Some(Rpm(0)) && duty > config.stall_floor;
        if stalling {
            let slot = stall_starts.entry(group.clone()).or_insert(None);
            if slot.is_none() {
                *slot = Some(now);
            }
        } else {
            stall_starts.insert(group.clone(), None);
        }
    }
}

/// Log an escalation at a severity matching its level.
fn log_escalation(escalation: Escalation, error: &SafetyError) {
    match escalation {
        Escalation::Warn => {
            tracing::warn!(error = %error, "safety warning");
        }
        Escalation::SafeHigh => tracing::error!(
            error = %error,
            "safety escalation — forcing safe-high duty",
        ),
        Escalation::ReleaseAll => tracing::error!(
            error = %error,
            "safety escalation — releasing all channels",
        ),
    }
}

/// Map an escalation and its cause to a [`SafetyStatus`].
fn status_for(escalation: Escalation, error: &SafetyError) -> SafetyStatus {
    let message = error.to_string();
    match escalation {
        Escalation::Warn => SafetyStatus::Warning { message },
        Escalation::SafeHigh => SafetyStatus::SafeHigh { reason: message },
        Escalation::ReleaseAll => SafetyStatus::Released { reason: message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actuator::MockActuator;
    use crate::safety::{FakeClock, SystemClock};
    use crate::types::{Celsius, PwmChannel, SensorId};

    fn build(
        config: SafetyConfig,
        clock: FakeClock,
    ) -> (SafetyMonitor<MockActuator, FakeClock>, Arc<MockActuator>) {
        let actuator = Arc::new(MockActuator::empty());
        let (monitor, _handle, _status) = SafetyMonitor::new(
            config,
            Arc::clone(&actuator),
            clock,
            8,
            CancellationToken::new(),
        );
        (monitor, actuator)
    }

    #[test]
    fn hard_limit_crossing_escalates_to_release_all() {
        let clock = FakeClock::new(Instant::now());
        let mut config = SafetyConfig::default();
        config
            .hard_limits
            .insert(SensorId::from("k10temp:Tctl"), Celsius(95.0));
        let (monitor, _actuator) = build(config, clock.clone());

        let mut heartbeat = Heartbeat::empty(clock.now());
        heartbeat
            .sensor_values
            .insert(SensorId::from("k10temp:Tctl"), Celsius(96.0));
        let result = monitor.evaluate(&heartbeat, clock.now(), &HashMap::new(), None);
        assert!(matches!(
            result,
            Some((Escalation::ReleaseAll, SafetyError::HardLimitCrossed { .. })),
        ));
    }

    #[test]
    fn hard_limit_not_crossed_yields_nothing() {
        let clock = FakeClock::new(Instant::now());
        let mut config = SafetyConfig::default();
        config
            .hard_limits
            .insert(SensorId::from("gpu"), Celsius(105.0));
        let (monitor, _actuator) = build(config, clock.clone());

        let mut heartbeat = Heartbeat::empty(clock.now());
        heartbeat
            .sensor_values
            .insert(SensorId::from("gpu"), Celsius(104.9));
        assert!(
            monitor
                .evaluate(&heartbeat, clock.now(), &HashMap::new(), None)
                .is_none()
        );
    }

    #[test]
    fn consecutive_sensor_failures_escalate_to_safe_high() {
        let clock = FakeClock::new(Instant::now());
        let (monitor, _actuator) = build(SafetyConfig::default(), clock.clone());

        let mut heartbeat = Heartbeat::empty(clock.now());
        heartbeat
            .sensor_miss_counts
            .insert(SensorId::from("k10temp:Tctl"), 5);
        let result = monitor.evaluate(&heartbeat, clock.now(), &HashMap::new(), None);
        assert!(matches!(
            result,
            Some((
                Escalation::SafeHigh,
                SafetyError::ConsecutiveSensorFailures { .. },
            )),
        ));
    }

    #[test]
    fn stalled_fan_escalates_to_warn_after_tolerance() {
        let clock = FakeClock::new(Instant::now());
        let (monitor, _actuator) = build(SafetyConfig::default(), clock.clone());

        let group = GroupId::from("front");
        let mut heartbeat = Heartbeat::empty(clock.now());
        heartbeat.tach_readings.insert(group.clone(), Some(Rpm(0)));
        heartbeat
            .current_duties
            .insert(group.clone(), DutyCycle(150));

        let mut stall_starts = HashMap::new();
        // The stall began well over the tolerance window ago.
        stall_starts.insert(group.clone(), Some(clock.now() - Duration::from_secs(30)));

        let result = monitor.evaluate(&heartbeat, clock.now(), &stall_starts, None);
        assert!(matches!(
            result,
            Some((Escalation::Warn, SafetyError::FanStalled { .. })),
        ));
    }

    #[test]
    fn stalled_fan_below_floor_is_not_a_stall() {
        let clock = FakeClock::new(Instant::now());
        let (monitor, _actuator) = build(SafetyConfig::default(), clock.clone());

        let group = GroupId::from("front");
        let mut heartbeat = Heartbeat::empty(clock.now());
        heartbeat.tach_readings.insert(group.clone(), Some(Rpm(0)));
        // Duty at the floor — the fan may be intentionally stopped.
        heartbeat
            .current_duties
            .insert(group.clone(), DutyCycle(10));
        let mut stall_starts = HashMap::new();
        stall_starts.insert(group.clone(), Some(clock.now() - Duration::from_secs(30)));

        assert!(
            monitor
                .evaluate(&heartbeat, clock.now(), &stall_starts, None)
                .is_none()
        );
    }

    #[test]
    fn watchdog_timeout_escalates_to_safe_high() {
        let clock = FakeClock::new(Instant::now());
        let (monitor, _actuator) = build(SafetyConfig::default(), clock.clone());

        let last_heartbeat_at = clock.now();
        clock.advance(Duration::from_millis(
            SafetyConfig::default().watchdog_timeout_ms + 1,
        ));
        let result = monitor.evaluate(
            &Heartbeat::empty(clock.now()),
            last_heartbeat_at,
            &HashMap::new(),
            None,
        );
        assert!(matches!(
            result,
            Some((Escalation::SafeHigh, SafetyError::DeadlineMissed { .. })),
        ));
    }

    #[test]
    fn escalation_does_not_downgrade() {
        let clock = FakeClock::new(Instant::now());
        let (monitor, _actuator) = build(SafetyConfig::default(), clock.clone());

        let group = GroupId::from("front");
        let mut heartbeat = Heartbeat::empty(clock.now());
        heartbeat.tach_readings.insert(group.clone(), Some(Rpm(0)));
        heartbeat
            .current_duties
            .insert(group.clone(), DutyCycle(150));
        let mut stall_starts = HashMap::new();
        stall_starts.insert(group.clone(), Some(clock.now() - Duration::from_secs(30)));

        // A Warn-level condition cannot downgrade an in-force SafeHigh.
        let result = monitor.evaluate(
            &heartbeat,
            clock.now(),
            &stall_starts,
            Some(Escalation::SafeHigh),
        );
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn run_forces_safe_high_on_sensor_failures() {
        let actuator = Arc::new(MockActuator::empty());
        let channel = PwmChannel::new("/fake/hwmon0", 1);
        actuator.take_control(&channel).expect("take control");
        let (monitor, handle, _status) = SafetyMonitor::new(
            SafetyConfig::default(),
            Arc::clone(&actuator),
            SystemClock,
            8,
            CancellationToken::new(),
        );
        let task = tokio::spawn(monitor.run());

        let mut heartbeat = Heartbeat::empty(Instant::now());
        heartbeat
            .sensor_miss_counts
            .insert(SensorId::from("k10temp:Tctl"), 5);
        handle.ping(heartbeat);
        drop(handle); // close the channel so run exits after processing

        task.await.expect("monitor task");
        assert_eq!(
            actuator.duty_log()[&channel],
            SafetyConfig::default().safe_high_duty,
        );
    }

    #[tokio::test]
    async fn run_releases_all_and_signals_shutdown_on_hard_limit() {
        let actuator = Arc::new(MockActuator::empty());
        let mut config = SafetyConfig::default();
        config
            .hard_limits
            .insert(SensorId::from("gpu"), Celsius(100.0));
        let token = CancellationToken::new();
        let (monitor, handle, _status) =
            SafetyMonitor::new(config, Arc::clone(&actuator), SystemClock, 8, token.clone());
        let task = tokio::spawn(monitor.run());

        let mut heartbeat = Heartbeat::empty(Instant::now());
        heartbeat
            .sensor_values
            .insert(SensorId::from("gpu"), Celsius(105.0));
        handle.ping(heartbeat);

        task.await.expect("monitor task");
        assert!(actuator.was_released());
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn run_exits_cleanly_when_the_channel_closes() {
        let actuator = Arc::new(MockActuator::empty());
        let (monitor, handle, _status) = SafetyMonitor::new(
            SafetyConfig::default(),
            Arc::clone(&actuator),
            SystemClock,
            8,
            CancellationToken::new(),
        );
        let task = tokio::spawn(monitor.run());
        drop(handle); // close the channel immediately

        task.await.expect("monitor task");
        assert!(!actuator.was_released());
    }
}
