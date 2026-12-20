//! `smartfansd` — the smartfans fan-control daemon.
//!
//! This binary is a thin shell: it parses arguments, installs the panic hook
//! and tracing, takes the singleton lock, loads the configuration, builds the
//! real hwmon sensor and actuator, and hands off to [`smartfans::daemon::run`].

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use eyre::WrapErr as _;
use smartfans::actuator::{Actuator, ObservingActuator, RealHwmonActuator};
use smartfans::config;
use smartfans::daemon;
use smartfans::health::{Health, Severity};
use smartfans::ipc::DaemonState;
use smartfans::sensor::{RealHwmonSource, SensorSource};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// Command-line arguments for `smartfansd`.
#[derive(Debug, Parser)]
#[command(
    name = "smartfansd",
    about = "The smartfans fan-control daemon",
    version = smartfans::VERSION
)]
struct Args {
    /// What to do instead of controlling the fans.
    #[command(subcommand)]
    command: Option<Command>,
    /// Path to the TOML configuration file.
    #[arg(long, global = true, default_value = "/etc/smartfans/config.toml")]
    config: PathBuf,
    /// hwmon sysfs root (override for hardware-free testing).
    #[arg(long, global = true, default_value = "/sys/class/hwmon")]
    hwmon_root: PathBuf,
    /// Runtime directory for the lock and PWM-originals files.
    #[arg(long, global = true, default_value = "/run/smartfans")]
    run_dir: PathBuf,
    /// Directory for characterization results.
    #[arg(long, env = "STATE_DIRECTORY", default_value = "/var/lib/smartfans")]
    state_dir: PathBuf,
    /// Watch the sensors and show what would be done, without touching a fan.
    #[arg(long)]
    observe: bool,
    /// Override the IPC socket path from the configuration.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Default log level used when `RUST_LOG` is unset.
    #[arg(long, default_value = "info")]
    log_level: String,
}

/// One-shot alternatives to running the daemon.
#[derive(Debug, Subcommand)]
enum Command {
    /// Force fans left behind by a dead daemon to full speed.
    Failsafe,
    /// Check a configuration file, then exit. Needs no privileges.
    CheckConfig {
        /// Also look for every sensor and fan channel on this machine.
        #[arg(long)]
        hardware: bool,
    },
}

/// Initialise tracing: the systemd journal when available, else stderr.
fn init_tracing(level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    let registry = tracing_subscriber::registry().with(filter);
    if let Ok(journald) = tracing_journald::layer() {
        registry.with(journald).init();
    } else {
        registry.with(tracing_subscriber::fmt::layer()).init();
    }
}

/// Force full speed on any panic, before the process aborts.
fn install_panic_hook(actuator: Arc<dyn Actuator>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The actuator has logged any failure, and more cannot be done here.
        drop(actuator.latch_full_speed());
        previous(info);
    }));
}

// One control loop and a few clients do not need a thread per core.
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> eyre::Result<ExitCode> {
    let args = Args::parse();
    color_eyre::install()?;
    init_tracing(&args.log_level);

    let record = args.run_dir.join("pwm_originals.json");
    match args.command {
        Some(Command::Failsafe) => {
            daemon::failsafe(&record, &args.config, &args.hwmon_root)
                .wrap_err("forcing the fans to full speed")?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::CheckConfig { hardware }) => {
            return check_config(&args.config, hardware.then_some(&args.hwmon_root));
        }
        None => {}
    }

    let _lock = daemon::singleton::acquire(&args.run_dir.join("lock"))
        .wrap_err("acquiring the smartfansd singleton lock")?;

    let actuator: Arc<dyn Actuator> = if args.observe {
        Arc::new(ObservingActuator::default())
    } else {
        match RealHwmonActuator::new(&record) {
            Ok(actuator) => Arc::new(actuator),
            Err(error) => {
                daemon::failsafe(&record, &args.config, &args.hwmon_root)?;
                return Err(error).wrap_err("initialising the hwmon actuator");
            }
        }
    };
    install_panic_hook(Arc::clone(&actuator));
    let health = Health::open(args.state_dir.join("events.jsonl"));
    if !actuator.owned_channels().is_empty() {
        health.note(
            Severity::Warning,
            "The previous run did not stop cleanly. The fans are at full speed until ready",
        );
        health.check_full_speed(&actuator.full_speed());
    }

    let outcome = serve(args, Arc::clone(&actuator), &health).await;
    match &outcome {
        Ok(()) => health.note(Severity::Notice, "Stopped"),
        Err(error) => {
            health.check_full_speed(&actuator.latch_full_speed());
            let text = format!("Stopped because of an error: {error:#}");
            health.note(Severity::Critical, text);
        }
    }
    health.flush();
    outcome.map(|()| ExitCode::SUCCESS)
}

/// Print what is wrong with a configuration, and fail if it would not run.
fn check_config(path: &Path, hwmon_root: Option<&PathBuf>) -> eyre::Result<ExitCode> {
    let config = match config::load(path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{}: {error}", path.display());
            return Ok(ExitCode::FAILURE);
        }
    };
    let report = daemon::check::check(&config, hwmon_root.map(PathBuf::as_path))?;
    print!("{report}");
    if report.passed() {
        println!("{} is valid", path.display());
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

/// Load the configuration, wait for the hardware and run until told to stop.
///
/// On an error, some channels may already have been taken from the firmware.
async fn serve(args: Args, actuator: Arc<dyn Actuator>, health: &Health) -> eyre::Result<()> {
    let config_toml = std::fs::read_to_string(&args.config)
        .wrap_err_with(|| format!("reading {}", args.config.display()))?;
    let mut config = config::parse(&config_toml)
        .wrap_err_with(|| format!("parsing {}", args.config.display()))?;
    if let Some(socket) = args.socket {
        config.daemon.ipc_socket_path = socket;
    }

    let mode = if args.observe { ", only observing" } else { "" };
    let (version, file) = (smartfans::VERSION, args.config.display());
    health.note(
        Severity::Notice,
        format!("Starting smartfansd {version} with {file}{mode}"),
    );

    let sensor: Arc<dyn SensorSource> = Arc::new(RealHwmonSource::new(&args.hwmon_root));
    let absent = daemon::Absent::for_actuator(actuator.as_ref());
    daemon::wait_for_hardware(&config, &args.hwmon_root, sensor.as_ref(), absent, health)
        .await
        .wrap_err("looking for the configured hardware")?;

    daemon::run(
        config,
        config_toml,
        daemon::Paths {
            config: args.config,
            hwmon: args.hwmon_root,
            state: args.state_dir,
        },
        sensor,
        actuator,
        Arc::new(RwLock::new(DaemonState::default())),
        health.clone(),
        CancellationToken::new(),
    )
    .await
    .wrap_err("the daemon failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_parse_with_overrides() {
        let args = Args::try_parse_from([
            "smartfansd",
            "--config",
            "/tmp/c.toml",
            "--hwmon-root",
            "/tmp/hwmon",
            "--socket",
            "/tmp/sock",
        ])
        .expect("args parse");
        assert_eq!(args.config, PathBuf::from("/tmp/c.toml"));
        assert_eq!(args.hwmon_root, PathBuf::from("/tmp/hwmon"));
        assert_eq!(args.socket, Some(PathBuf::from("/tmp/sock")));
    }

    #[test]
    fn args_use_documented_defaults() {
        let args = Args::try_parse_from(["smartfansd"]).expect("args parse");
        assert_eq!(args.config, PathBuf::from("/etc/smartfans/config.toml"));
        assert_eq!(args.hwmon_root, PathBuf::from("/sys/class/hwmon"));
        assert_eq!(args.run_dir, PathBuf::from("/run/smartfans"));
        assert_eq!(args.log_level, "info");
    }
}
