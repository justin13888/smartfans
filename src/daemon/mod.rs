//! Daemon module: the control-loop tick, the supervisor, and lifecycle wiring.
//!
//! [`control_tick`] is the testable heart of the loop. [`run`] wires every
//! subsystem together — safety monitor, IPC server, config watcher, signal
//! handling — and runs the control loop. If ticks fail, the fans go to full speed
//! while it retries; if they keep failing, it exits and leaves them there.

pub(crate) mod characterize;
pub mod check;
mod commands;
mod failsafe;
mod hardware;
mod loopctx;
mod outputs;
mod resolve;
mod signals;
pub mod singleton;
pub(crate) mod sysnotify;
mod tick;
mod watch;

pub use failsafe::failsafe;
pub use hardware::wait as wait_for_hardware;
pub use loopctx::{ActiveOverride, LoopCtx};
pub use resolve::{Absent, ResolvedChannels, ResolvedGroup, resolve_channels, safety_config_from};
pub use tick::control_tick;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use crate::actuator::Actuator;
use crate::config::{self, Config};
use crate::health::{Health, Severity};
use crate::ipc::{Command, DaemonState, IpcServer};
use crate::safety;
use crate::sensor::SensorSource;

use commands::ConfigSource;

/// Errors that abort daemon startup or end the supervisor.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// The configuration is invalid.
    #[error("{0}")]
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

    /// The safety monitor is not there to take new thresholds.
    #[error(transparent)]
    Monitor(#[from] crate::safety::MonitorGone),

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
}

/// Where the daemon finds and puts things.
#[derive(Debug, Clone)]
pub struct Paths {
    /// The configuration file.
    pub config: PathBuf,
    /// Root of the hwmon tree.
    pub hwmon: PathBuf,
    /// Directory for characterization results.
    pub state: PathBuf,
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
    paths: Paths,
    sensor: Arc<dyn SensorSource>,
    actuator: Arc<dyn Actuator>,
    state: Arc<RwLock<DaemonState>>,
    health: Health,
    shutdown: CancellationToken,
) -> Result<(), DaemonError> {
    let mut config = config;
    config.adopt_reported_limits(&sensor.discover()?)?;
    let config = Arc::new(config);
    let shared_toml = Arc::new(RwLock::new(config_toml));

    let (commands, mut inbox) = mpsc::channel::<Command>(32);

    let (watchdog, safety_verdict, _monitor) = safety::spawn(
        resolve::safety_config_from(&config),
        Arc::clone(&actuator),
        health.clone(),
        sysnotify::watchdog_ping,
    )?;

    // IPC server on its own task.
    let ipc = IpcServer::new(
        config.daemon.ipc_socket_path.clone(),
        Arc::clone(&state),
        Arc::clone(&shared_toml),
        commands.clone(),
        health.clone(),
    );
    tokio::spawn(ipc.run(shutdown.clone()));

    tokio::spawn(watch::watch(
        paths.config.clone(),
        Arc::clone(&shared_toml),
        commands.clone(),
        health.clone(),
    ));
    signals::install(shutdown.clone(), commands)?;

    let mut ctx = LoopCtx::build(
        Arc::clone(&config),
        &paths.hwmon,
        sensor,
        Arc::clone(&actuator),
        Arc::clone(&state),
        health.clone(),
        watchdog,
        safety_verdict,
    )?;

    let source = ConfigSource {
        path: paths.config,
        hwmon_root: paths.hwmon,
        state_dir: paths.state,
        active: shared_toml,
    };
    let mut failures = 0_u32;
    let mut ready = false;
    let mut period = config.daemon.poll_interval_ms;
    let mut interval = ticker(period);
    let outcome = loop {
        tokio::select! {
            _ = interval.tick() => match control_tick(&mut ctx, Instant::now()).await {
                Ok(()) => {
                    failures = 0;
                    health.clear("control-loop");
                    if !ready {
                        ready = true;
                        sysnotify::ready();
                        health.note(Severity::Notice, "Ready");
                    }
                }
                Err(error) => {
                    failures += 1;
                    health.raise(
                        "control-loop",
                        Severity::Critical,
                        format!("The control loop failed, so the fans are at full speed: {error}"),
                        "It retries a few times, then restarts",
                    );
                    health.check_full_speed(&actuator.full_speed());
                    ctx.resume_from_full_speed();
                    if failures >= ctx.config.daemon.max_consecutive_failures {
                        break Err(DaemonError::ControlLoop(error));
                    }
                }
            },
            () = shutdown.cancelled() => break Ok(()),
            Some(command) = inbox.recv() => {
                commands::apply(&mut ctx, command, &source).await;
                if ctx.config.daemon.poll_interval_ms != period {
                    period = ctx.config.daemon.poll_interval_ms;
                    interval = ticker(period);
                }
            }
        }
    };

    sysnotify::stopping();
    if outcome.is_err() {
        health.check_full_speed(&actuator.latch_full_speed());
        return outcome;
    }
    Ok(actuator.release_all()?)
}

/// Tick every `period_ms`, skipping ticks missed while busy.
fn ticker(period_ms: u64) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(Duration::from_millis(period_ms));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval
}
