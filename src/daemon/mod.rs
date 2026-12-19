//! Daemon module: the control-loop tick, the supervisor, and lifecycle wiring.
//!
//! [`control_tick`] is the testable heart of the loop. [`run`] wires every
//! subsystem together — safety monitor, IPC server, config watcher, signal
//! handling — and runs the control loop. If ticks fail, the fans go to full speed
//! while it retries; if they keep failing, it exits and leaves them there.

pub(crate) mod characterize;
mod hardware;
mod loopctx;
mod resolve;
mod signals;
pub mod singleton;
mod sysnotify;
mod tick;

pub use hardware::wait as wait_for_hardware;
pub use loopctx::{ActiveOverride, LoopCtx};
pub use resolve::{ResolvedChannels, ResolvedGroup, resolve_channels, safety_config_from};
pub use tick::control_tick;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use crate::actuator::Actuator;
use crate::config::{self, Config};
use crate::ipc::{
    CharacterizationCommand, CharacterizationStartResult, DaemonState, IpcServer, OverrideCommand,
    ReloadRequest, ReloadSource,
};
use crate::safety;
use crate::sensor::SensorSource;

use characterize::CharacterizationJob;

/// Errors that abort daemon startup or end the supervisor.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// The configuration is invalid.
    #[error("configuration error: {0}")]
    Config(#[from] config::ConfigError),

    /// The hwmon tree does not provide what the configuration names.
    #[error(transparent)]
    Hwmon(#[from] crate::hwmon::HwmonError),

    /// A sensor-subsystem error.
    #[error("sensor error: {0}")]
    Sensor(#[from] crate::sensor::SensorError),

    /// An actuator-subsystem error.
    #[error("actuator error: {0}")]
    Actuator(#[from] crate::actuator::ActuatorError),

    /// A telemetry-subsystem error.
    #[error("telemetry error: {0}")]
    Telemetry(#[from] crate::telemetry::TelemetryError),

    /// An I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Another `smartfansd` instance already holds the singleton lock.
    #[error("another smartfansd instance is already running")]
    AlreadyRunning,

    /// The control loop failed past the retry limit.
    #[error("the control loop failed repeatedly: {0}")]
    ControlLoop(#[from] ControlLoopError),
}

/// Errors raised by a single control-loop iteration.
#[derive(Debug, thiserror::Error)]
pub enum ControlLoopError {
    /// Reading the sensors failed.
    #[error("sensor read failed: {0}")]
    Sensor(#[from] crate::sensor::SensorError),

    /// Nothing is checking the loop's work.
    #[error(transparent)]
    Monitor(#[from] crate::safety::MonitorGone),

    /// Every actuator write attempted this tick failed.
    #[error("every actuator write failed this tick")]
    ActuatorFailure,

    /// Writing the telemetry CSV failed.
    #[error("telemetry write failed: {0}")]
    Telemetry(#[from] crate::telemetry::TelemetryError),
}

/// Run the daemon: wire every subsystem together and supervise the control
/// loop until a shutdown is requested.
///
/// # Errors
///
/// Returns [`DaemonError`] if startup fails or the control loop fails past the
/// configured retry limit.
#[allow(clippy::too_many_arguments)] // the daemon's single wiring entry point
pub async fn run(
    config: Config,
    config_toml: String,
    config_path: PathBuf,
    hwmon_root: PathBuf,
    sensor: Arc<dyn SensorSource>,
    actuator: Arc<dyn Actuator>,
    state: Arc<RwLock<DaemonState>>,
    shutdown: CancellationToken,
) -> Result<(), DaemonError> {
    let config = Arc::new(config);
    let shared_toml = Arc::new(RwLock::new(config_toml));

    let (reload_tx, mut reload_rx) = mpsc::channel::<ReloadRequest>(32);
    let (override_tx, mut override_rx) = mpsc::channel::<OverrideCommand>(32);
    let (characterization_tx, mut characterization_rx) =
        mpsc::channel::<CharacterizationCommand>(8);

    let (watchdog, safety_status, _monitor) = safety::spawn(
        resolve::safety_config_from(&config, &sensor.discover()?),
        Arc::clone(&actuator),
        sysnotify::watchdog_ping,
    )?;

    // IPC server on its own task.
    let ipc = IpcServer::new(
        config.daemon.ipc_socket_path.clone(),
        Arc::clone(&state),
        Arc::clone(&shared_toml),
        reload_tx.clone(),
        override_tx,
        characterization_tx,
    );
    let ipc_shutdown = shutdown.clone();
    tokio::spawn(async move {
        if let Err(err) = ipc.run(ipc_shutdown).await {
            tracing::error!(error = %err, "ipc server exited with an error");
        }
    });

    // Config-file watcher bridged onto the single reload channel.
    match config::watch(config_path.clone(), Arc::clone(&config)) {
        Ok(mut watch_rx) => {
            let bridge = reload_tx.clone();
            tokio::spawn(async move {
                while watch_rx.changed().await.is_ok() {
                    let _ = bridge
                        .send(ReloadRequest {
                            source: ReloadSource::FromDisk,
                        })
                        .await;
                }
            });
        }
        Err(err) => tracing::warn!(
            error = %err,
            "config file watch unavailable; reload via SIGHUP or IPC only",
        ),
    }

    signals::install(shutdown.clone(), reload_tx.clone())?;

    let mut ctx = LoopCtx::build(
        Arc::clone(&config),
        &hwmon_root,
        sensor,
        Arc::clone(&actuator),
        Arc::clone(&state),
        watchdog,
        safety_status,
    )?;

    let max_failures = config.daemon.max_consecutive_failures;
    let mut failures = 0_u32;
    let mut ready = false;
    let mut interval = tokio::time::interval(Duration::from_millis(config.daemon.poll_interval_ms));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let outcome = loop {
        tokio::select! {
            _ = interval.tick() => match control_tick(&mut ctx, Instant::now()).await {
                Ok(()) => {
                    failures = 0;
                    if !ready {
                        ready = true;
                        sysnotify::ready();
                        tracing::info!("smartfansd ready");
                    }
                }
                Err(error) => {
                    failures += 1;
                    tracing::error!(%error, failures, "control tick failed; fans at full speed");
                    actuator.full_speed();
                    if failures >= max_failures {
                        break Err(DaemonError::ControlLoop(error));
                    }
                }
            },
            () = shutdown.cancelled() => break Ok(()),
            Some(request) = reload_rx.recv() => {
                apply_reload(&mut ctx, &request, &config_path, &hwmon_root, &shared_toml).await;
            }
            Some(command) = override_rx.recv() => apply_override(&mut ctx, command),
            Some(command) = characterization_rx.recv() => {
                apply_characterization_command(&mut ctx, command);
            }
        }
    };

    sysnotify::stopping();
    if outcome.is_err() {
        actuator.latch_full_speed();
        return outcome;
    }
    Ok(actuator.release_all()?)
}

/// Handle a characterization command from the IPC layer.
///
/// `Start` validates the request, opens the CSV, and replaces
/// `ctx.characterization` with the new job. `Cancel` marks any active job for
/// termination on the next tick (the final CSV row is still written before
/// the job is dropped).
fn apply_characterization_command(ctx: &mut LoopCtx, command: CharacterizationCommand) {
    match command {
        CharacterizationCommand::Start { params, reply } => {
            if ctx.characterization.is_some() {
                let _ = reply.send(Err("a characterization job is already running".to_owned()));
                return;
            }
            let current = ctx.ctrl_state.current_duty.clone();
            let result = CharacterizationJob::start(params, &ctx.config, &current, Instant::now());
            match result {
                Ok((job, started)) => {
                    tracing::info!(
                        csv = %job.csv_path().display(),
                        total_secs = job.total_secs(),
                        "characterization started",
                    );
                    ctx.characterization = Some(job);
                    let _ = reply.send(Ok(CharacterizationStartResult {
                        csv_path: started.csv_path,
                        total_secs: started.total_secs,
                    }));
                }
                Err(message) => {
                    let _ = reply.send(Err(message));
                }
            }
        }
        CharacterizationCommand::Cancel => {
            if let Some(job) = ctx.characterization.as_mut() {
                tracing::info!("characterization cancelled");
                job.cancel();
            }
        }
    }
}

/// Load and apply a configuration reload, keeping the current config on error.
async fn apply_reload(
    ctx: &mut LoopCtx,
    request: &ReloadRequest,
    config_path: &Path,
    hwmon_root: &Path,
    shared_toml: &Arc<RwLock<String>>,
) {
    if ctx.characterization.is_some() {
        tracing::warn!("rejecting config reload while characterization is running");
        return;
    }
    let loaded = match &request.source {
        ReloadSource::FromDisk => match std::fs::read_to_string(config_path) {
            Ok(text) => config::parse(&text).map(|cfg| (cfg, text)),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "reading the config file for reload failed",
                );
                return;
            }
        },
        ReloadSource::Inline(text) => config::parse(text).map(|cfg| (cfg, text.clone())),
    };
    let (new_config, new_toml) = match loaded {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "the reloaded config is invalid; keeping the current one",
            );
            return;
        }
    };
    match ctx.rebuild_for_config(Arc::new(new_config), hwmon_root) {
        Ok(()) => {
            *shared_toml.write().await = new_toml;
            tracing::info!("configuration reloaded");
        }
        Err(err) => tracing::error!(
            error = %err,
            "applying the reloaded configuration failed",
        ),
    }
}

/// Apply or cancel a fan-group override.
fn apply_override(ctx: &mut LoopCtx, command: OverrideCommand) {
    match command.duty_fraction {
        None => {
            ctx.overrides.remove(&command.group);
            tracing::info!(group = %command.group, "override cleared");
        }
        Some(fraction) => {
            let expires_at = command
                .timeout_secs
                .map(|secs| Instant::now() + Duration::from_secs(secs));
            tracing::info!(
                group = %command.group,
                fraction,
                "override set",
            );
            ctx.overrides.insert(
                command.group,
                ActiveOverride {
                    fraction,
                    expires_at,
                },
            );
        }
    }
}
