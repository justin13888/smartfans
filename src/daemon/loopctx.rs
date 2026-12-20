//! [`LoopCtx`] — all state the control loop carries from one tick to the next.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{RwLock, watch};

use crate::actuator::Actuator;
use crate::config::Config;
use crate::control::{Controller, ControllerState};
use crate::health::{Health, Severity};
use crate::ipc::{DaemonState, ReloadOutcome};
use crate::safety::{Verdict, WatchdogHandle};
use crate::sensor::{SensorSource, SensorSpec};
use crate::telemetry::RingBuffer;
use crate::types::{GroupId, PwmChannel, Rpm, SensorId};

use super::DaemonError;
use super::characterize::CharacterizationJob;
use super::outputs::Outputs;
use super::resolve::{Absent, ResolvedChannels, resolve_channels, safety_config_from};

/// History window retained in the telemetry ring buffer.
const HISTORY_WINDOW_SECS: u64 = 1800;

/// A duty override currently pinned on a fan group.
#[derive(Debug, Clone)]
pub struct ActiveOverride {
    /// Duty as a fraction in `[0, 1]`.
    pub fraction: f32,
    /// When the override lapses.
    pub expires_at: Instant,
}

/// All state the control loop owns and threads through every tick.
pub struct LoopCtx {
    /// The active configuration.
    pub(crate) config: Arc<Config>,
    /// Temperature sensor source.
    pub(crate) sensor: Arc<dyn SensorSource>,
    /// PWM actuator, shared with the safety monitor.
    pub(crate) actuator: Arc<dyn Actuator>,
    /// The control engine.
    pub(crate) controller: Controller,
    /// Carried-forward controller state.
    pub(crate) ctrl_state: ControllerState,
    /// Resolved hwmon channels per group.
    pub(crate) resolved: ResolvedChannels,
    /// Rolling telemetry history.
    pub(crate) ring: RingBuffer,
    /// Telemetry files.
    pub(crate) outputs: Outputs,
    /// The most recent attempt to reload the configuration.
    pub(crate) last_reload: Option<ReloadOutcome>,
    /// Shared snapshot read by the IPC server.
    pub(crate) state: Arc<RwLock<DaemonState>>,
    /// Where problems are reported.
    pub(crate) health: Health,
    /// Heartbeat sender to the safety monitor.
    pub(crate) watchdog: WatchdogHandle,
    /// What the safety monitor currently finds wrong.
    pub(crate) safety_verdict: watch::Receiver<Verdict>,
    /// Active duty overrides per group.
    pub(crate) overrides: HashMap<GroupId, ActiveOverride>,
    /// Consecutive read-failure count per sensor.
    pub(crate) miss_counts: HashMap<SensorId, u32>,
    /// Consecutive read-failure count per fan group with a tachometer.
    pub(crate) tach_misses: HashMap<GroupId, u32>,
    /// The previous tick's tachometer readings (for the heartbeat).
    pub(crate) last_tachs: HashMap<GroupId, Option<Rpm>>,
    /// Channels whose write failed or was undone on the previous tick.
    pub(crate) bad_writes: Vec<PwmChannel>,
    /// When each recently troublesome channel last misbehaved.
    pub(crate) last_bad_write: HashMap<PwmChannel, Instant>,
    /// In-progress characterization job, if any.
    pub(crate) characterization: Option<CharacterizationJob>,
}

impl LoopCtx {
    /// Build the loop context: resolve channels, take control of them, and
    /// construct the controller and telemetry buffers.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError`] if channels cannot be resolved or acquired. Some
    /// may already be owned by then, so the caller must fail safe.
    #[allow(clippy::too_many_arguments)] // each is a separate subsystem
    pub fn build(
        config: Arc<Config>,
        hwmon_root: &Path,
        sensor: Arc<dyn SensorSource>,
        actuator: Arc<dyn Actuator>,
        state: Arc<RwLock<DaemonState>>,
        health: Health,
        watchdog: WatchdogHandle,
        safety_verdict: watch::Receiver<Verdict>,
    ) -> Result<Self, DaemonError> {
        let absent = Absent::for_actuator(actuator.as_ref());
        let resolved = resolve_channels(&config, hwmon_root, absent)?;
        // Channels a killed predecessor was driving but this configuration
        // does not mention would otherwise stay where it left them.
        let wanted = resolved.all_channels();
        for channel in actuator.owned_channels() {
            if !wanted.contains(&channel) {
                actuator.release(&channel)?;
            }
        }
        let mut ctrl_state = ControllerState::initial(&config);
        take_channels(&resolved, &config, actuator.as_ref(), &mut ctrl_state)?;

        report_absent(&resolved, &config, &health);
        sensor.watch(&watched(&config));
        let capacity =
            RingBuffer::capacity_for_window(config.daemon.poll_interval_ms, HISTORY_WINDOW_SECS);

        Ok(Self {
            controller: Controller::new(Arc::clone(&config)),
            ctrl_state,
            sensor,
            actuator,
            resolved,
            ring: RingBuffer::new(capacity.max(1)),
            outputs: Outputs::new(config.telemetry.clone(), health.clone()),
            last_reload: None,
            config,
            state,
            health,
            watchdog,
            safety_verdict,
            overrides: HashMap::new(),
            miss_counts: HashMap::new(),
            tach_misses: HashMap::new(),
            last_tachs: HashMap::new(),
            bad_writes: Vec::new(),
            last_bad_write: HashMap::new(),
            characterization: None,
        })
    }

    /// Switch to a new configuration, safety thresholds included. Groups that
    /// survive keep their current duty.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError`] if the hardware does not provide what the new
    /// configuration names. The old one then stays in force.
    pub fn rebuild_for_config(
        &mut self,
        config: Arc<Config>,
        hwmon_root: &Path,
    ) -> Result<(), DaemonError> {
        let available = self.sensor.discover()?;
        config.validate_sensor_ids(&available)?;
        let absent = Absent::for_actuator(self.actuator.as_ref());
        let resolved = resolve_channels(&config, hwmon_root, absent)?;
        let old: HashSet<_> = self.resolved.all_channels().into_iter().collect();
        let new: HashSet<_> = resolved.all_channels().into_iter().collect();

        let mut ctrl_state = ControllerState::initial(&config);
        for (group, ramp) in &self.ctrl_state.ramps {
            ctrl_state.resume_from(group, ramp.duty());
        }
        let acquired = take_channels(&resolved, &config, self.actuator.as_ref(), &mut ctrl_state)
            .and_then(|()| {
                let safety = safety_config_from(&config, &available, &self.health);
                Ok(self.watchdog.reconfigure(safety)?)
            });
        if let Err(error) = acquired {
            self.release(new.difference(&old));
            return Err(error);
        }

        // Nothing below can fail.
        report_absent(&resolved, &config, &self.health);
        self.release(old.difference(&new));
        self.sensor.watch(&watched(&config));
        self.miss_counts
            .retain(|id, _| config.rules.iter().any(|rule| rule.sensor_id == *id));
        self.tach_misses.clear();
        if config.telemetry != self.config.telemetry {
            self.outputs = Outputs::new(config.telemetry.clone(), self.health.clone());
        }
        self.controller = Controller::new(Arc::clone(&config));
        self.ctrl_state = ctrl_state;
        self.resolved = resolved;
        self.config = config;
        self.overrides.clear();
        Ok(())
    }

    /// Note that every fan was just forced to full speed, so that control comes
    /// down from there slowly if the next tick works.
    pub(crate) fn resume_from_full_speed(&mut self) {
        for (id, group) in &self.config.fan_groups {
            self.ctrl_state.resume_from(id, group.ceiling);
        }
    }

    /// Hand channels back to the firmware. One that will not go back is left
    /// at full speed by the actuator.
    fn release<'a>(&self, channels: impl Iterator<Item = &'a PwmChannel>) {
        for channel in channels {
            if let Err(error) = self.actuator.release(channel) {
                self.health.note(
                    Severity::Critical,
                    format!("Could not hand {channel} back to the firmware: {error}"),
                );
            }
        }
    }
}

/// Take every channel and start each group no lower than its fastest channel is
/// already running, so a hot machine does not lose airflow at the handover.
fn take_channels(
    resolved: &ResolvedChannels,
    config: &Config,
    actuator: &dyn Actuator,
    ctrl_state: &mut ControllerState,
) -> Result<(), DaemonError> {
    for (id, group) in &resolved.groups {
        for channel in &group.channels {
            let running = actuator.take_control(channel)?;
            let Some(group) = config.fan_groups.get(id) else {
                continue;
            };
            if let Some(mode) = group.pwm_mode {
                actuator.set_mode(channel, mode)?;
            }
            if let Some(duty) = ctrl_state.duty(id) {
                let start = running.max(duty).clamp(group.floor, group.ceiling);
                ctrl_state.resume_from(id, start);
            }
        }
    }
    Ok(())
}

/// Report channels that were left out because their chip is missing, which is
/// only allowed while observing.
fn report_absent(resolved: &ResolvedChannels, config: &Config, health: &Health) {
    let missing: Vec<_> = config
        .fan_groups
        .iter()
        .filter(|(id, group)| {
            resolved
                .groups
                .get(*id)
                .is_none_or(|found| found.channels.len() < group.channels.len())
        })
        .map(|(id, _)| id.to_string())
        .collect();
    if missing.is_empty() {
        health.clear("absent-channels");
    } else {
        health.raise(
            "absent-channels",
            Severity::Notice,
            format!(
                "No fan chip for: {}. Duties are only simulated",
                missing.join(", ")
            ),
            "Load the board's fan driver, then check with: smartfansctl fans",
        );
    }
}

/// The sensors some rule depends on. Aliases nothing uses are never read, so
/// naming a disk does not keep it awake.
fn watched(config: &Config) -> Vec<SensorSpec> {
    config
        .sensors
        .values()
        .filter(|spec| config.rules.iter().any(|rule| rule.sensor_id == spec.id))
        .cloned()
        .collect()
}
