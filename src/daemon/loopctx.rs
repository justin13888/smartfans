//! [`LoopCtx`] — all state the control loop carries from one tick to the next.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{RwLock, watch};

use crate::actuator::Actuator;
use crate::config::Config;
use crate::control::{Controller, ControllerState};
use crate::ipc::{DaemonState, SafetyStatus};
use crate::safety::WatchdogHandle;
use crate::sensor::{SensorSource, SensorSpec};
use crate::telemetry::{CsvWriter, RingBuffer};
use crate::types::{GroupId, Rpm, SensorId};

use super::DaemonError;
use super::characterize::CharacterizationJob;
use super::resolve::{ResolvedChannels, resolve_channels};

/// History window retained in the telemetry ring buffer.
const HISTORY_WINDOW_SECS: u64 = 1800;
/// Size at which the telemetry CSV rotates (64 MiB).
const CSV_ROTATION_BYTES: u64 = 64 * 1024 * 1024;

/// A duty override currently pinned on a fan group.
#[derive(Debug, Clone)]
pub struct ActiveOverride {
    /// Duty as a fraction in `[0, 1]`.
    pub fraction: f32,
    /// When the override lapses; `None` means indefinite.
    pub expires_at: Option<Instant>,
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
    /// Optional telemetry CSV log.
    pub(crate) csv: Option<CsvWriter>,
    /// Whether the last CSV write failed.
    pub(crate) csv_failing: bool,
    /// Shared snapshot read by the IPC server.
    pub(crate) state: Arc<RwLock<DaemonState>>,
    /// Heartbeat sender to the safety monitor.
    pub(crate) watchdog: WatchdogHandle,
    /// Current safety status, published by the safety monitor.
    pub(crate) safety_status: watch::Receiver<SafetyStatus>,
    /// Active duty overrides per group.
    pub(crate) overrides: HashMap<GroupId, ActiveOverride>,
    /// Consecutive read-failure count per sensor.
    pub(crate) miss_counts: HashMap<SensorId, u32>,
    /// The previous tick's tachometer readings (for the heartbeat).
    pub(crate) last_tachs: HashMap<GroupId, Option<Rpm>>,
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
    pub fn build(
        config: Arc<Config>,
        hwmon_root: &Path,
        sensor: Arc<dyn SensorSource>,
        actuator: Arc<dyn Actuator>,
        state: Arc<RwLock<DaemonState>>,
        watchdog: WatchdogHandle,
        safety_status: watch::Receiver<SafetyStatus>,
    ) -> Result<Self, DaemonError> {
        let resolved = resolve_channels(&config, hwmon_root)?;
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

        sensor.watch(&watched(&config));
        let capacity =
            RingBuffer::capacity_for_window(config.daemon.poll_interval_ms, HISTORY_WINDOW_SECS);
        let csv = config.daemon.telemetry_csv_path.as_ref().and_then(|path| {
            CsvWriter::open(path.clone(), CSV_ROTATION_BYTES)
                .inspect_err(|error| tracing::warn!(%error, "telemetry is not being recorded"))
                .ok()
        });

        Ok(Self {
            controller: Controller::new(Arc::clone(&config)),
            ctrl_state,
            config,
            sensor,
            actuator,
            resolved,
            ring: RingBuffer::new(capacity.max(1)),
            csv,
            csv_failing: false,
            state,
            watchdog,
            safety_status,
            overrides: HashMap::new(),
            miss_counts: HashMap::new(),
            last_tachs: HashMap::new(),
            characterization: None,
        })
    }

    /// Re-apply a new configuration in place: re-resolve channels, re-sync
    /// actuator ownership, and rebuild the controller, carrying surviving
    /// groups' current duties across so fans do not drop to their floor.
    ///
    /// # Errors
    ///
    /// Returns [`DaemonError`] if the new config's channels cannot be resolved
    /// or newly-added channels cannot be acquired.
    pub fn rebuild_for_config(
        &mut self,
        config: Arc<Config>,
        hwmon_root: &Path,
    ) -> Result<(), DaemonError> {
        let resolved = resolve_channels(&config, hwmon_root)?;

        let old: HashSet<_> = self.resolved.all_channels().into_iter().collect();
        let new: HashSet<_> = resolved.all_channels().into_iter().collect();
        for channel in old.difference(&new) {
            if let Err(err) = self.actuator.release(channel) {
                tracing::warn!(
                    channel = %channel,
                    error = %err,
                    "releasing a dropped channel on reload failed",
                );
            }
        }
        self.sensor.watch(&watched(&config));
        let mut ctrl_state = ControllerState::initial(&config);
        for (group, duty) in &self.ctrl_state.current_duty {
            if ctrl_state.current_duty.contains_key(group) {
                ctrl_state.current_duty.insert(group.clone(), *duty);
            }
        }
        take_channels(&resolved, &config, self.actuator.as_ref(), &mut ctrl_state)?;

        self.controller = Controller::new(Arc::clone(&config));
        self.ctrl_state = ctrl_state;
        self.resolved = resolved;
        self.config = config;
        self.overrides.clear();
        Ok(())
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
            if let Some(duty) = ctrl_state.current_duty.get_mut(id)
                && let Some(limits) = config.fan_groups.get(id)
            {
                *duty = running.max(*duty).clamp(limits.floor, limits.ceiling);
            }
        }
    }
    Ok(())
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
