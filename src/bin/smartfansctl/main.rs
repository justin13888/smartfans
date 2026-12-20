//! `smartfansctl` — one-shot command-line client for the smartfans daemon.
//!
//! A thin shim over [`smartfans::ipc::IpcClient`]: it sends a single request,
//! prints the response, and exits.

mod inventory;
mod notify;
mod status;
mod tuning;
mod watch;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use smartfans::client::{age_by_clock, judge};
use smartfans::ipc::{IpcClient, IpcError};
use smartfans::types::GroupId;

/// Control the smartfans daemon.
#[derive(Debug, Parser)]
#[command(name = "smartfansctl", about = "Control the smartfans daemon", version = smartfans::VERSION)]
struct Cli {
    /// Daemon socket [default: the system daemon's, else this user's].
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Print machine-readable JSON instead of human-readable text.
    #[arg(long, global = true)]
    json: bool,
    /// The command to run.
    #[command(subcommand)]
    command: CliCommand,
}

/// A `smartfansctl` subcommand.
#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Show what the daemon sees and does.
    ///
    /// Exits with 0 if everything works, 3 if there is a problem, 4 if the fans
    /// may not follow the heat, and 1 if the daemon cannot be reached.
    Status,
    /// Show how well the settings suit this machine, and what to change.
    Tuning,
    /// Print everything that happens, until interrupted.
    ///
    /// With --json, prints every message the daemon sends.
    Watch,
    /// Show a desktop notification when something goes wrong, until interrupted.
    ///
    /// Run it as a service with
    /// `systemctl --user enable --now smartfans-notify`.
    Notify,
    /// List this machine's temperature sensors and fan channels.
    ///
    /// Reads sysfs directly, so it works before the daemon is configured.
    Sensors {
        /// hwmon tree to read.
        #[arg(long, default_value = smartfans::hwmon::SYSFS_ROOT)]
        hwmon_root: PathBuf,
    },
    /// Configuration-file operations.
    Config {
        /// The config operation.
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Reload the daemon's configuration from disk.
    Reload,
    /// Override a fan group's duty cycle.
    Override {
        /// Fan group identifier.
        group: String,
        /// Duty cycle as a percentage (0-100); omit with `--cancel`.
        #[arg(conflicts_with = "cancel")]
        duty_percent: Option<f32>,
        /// Seconds to hold the override, at most a day.
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
        /// Cancel an active override instead of setting one.
        #[arg(long)]
        cancel: bool,
    },
    /// Measure how much each fan group cools each sensor.
    ///
    /// Each group runs slow, fast and slow again, for five minutes each. Keep the
    /// machine under a steady load meanwhile: an idle one has little heat to
    /// carry away. See the result with `smartfansctl tuning`.
    Calibrate {
        /// Fan groups to measure [default: all].
        groups: Vec<String>,
        /// Seconds to hold each speed, 60 to 1800 [default: 300].
        #[arg(long)]
        hold_secs: Option<u32>,
        /// Stop the calibration in progress.
        #[arg(long, conflicts_with_all = ["groups", "hold_secs"])]
        cancel: bool,
    },
}

/// A `smartfansctl config` action.
#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// Print the daemon's current configuration as TOML.
    Get,
    /// Apply a configuration file to the daemon.
    Set {
        /// Path to the TOML configuration file.
        file: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(message) => {
            eprintln!("Error: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Execute the parsed command, returning a clean error message on failure.
async fn run() -> Result<ExitCode, String> {
    let cli = Cli::parse();
    if let CliCommand::Sensors { hwmon_root } = &cli.command {
        print!(
            "{}",
            inventory::render(hwmon_root).map_err(|err| err.to_string())?
        );
        return Ok(ExitCode::SUCCESS);
    }
    let socket = cli.socket.unwrap_or_else(smartfans::ipc::default_socket);
    match cli.command {
        CliCommand::Watch => return watch::run(socket, cli.json).await,
        CliCommand::Notify => return notify::run(socket).await,
        _ => {}
    }
    let mut client = IpcClient::connect(&socket, "smartfansctl")
        .await
        .map_err(|err| describe_ipc_error(&err, &socket))?;
    let map_err = |err: IpcError| describe_ipc_error(&err, &socket);

    match cli.command {
        // Handled above.
        CliCommand::Sensors { .. } | CliCommand::Watch | CliCommand::Notify => {}
        CliCommand::Status => {
            let (state, health) = client.get_state().await.map_err(map_err)?;
            let verdict = judge(&state, &health, age_by_clock(&state));
            if cli.json {
                let both = serde_json::json!({ "state": state, "health": health });
                let json = serde_json::to_string_pretty(&both).map_err(|err| err.to_string())?;
                println!("{json}");
            } else {
                print!("{}", status::render(&state, &health, &verdict));
            }
            return Ok(status::exit_code(&verdict));
        }
        CliCommand::Tuning => {
            let report = client.get_tuning().await.map_err(map_err)?;
            if cli.json {
                let json = serde_json::to_string_pretty(&report).map_err(|err| err.to_string())?;
                println!("{json}");
            } else {
                print!("{}", tuning::render(&report));
            }
        }
        CliCommand::Config {
            action: ConfigAction::Get,
        } => {
            let toml = client.get_config().await.map_err(map_err)?;
            print!("{toml}");
        }
        CliCommand::Config {
            action: ConfigAction::Set { file },
        } => {
            let toml = std::fs::read_to_string(&file)
                .map_err(|err| format!("reading {}: {err}", file.display()))?;
            client.set_config(toml).await.map_err(map_err)?;
            eprintln!("Configuration applied successfully.");
        }
        CliCommand::Reload => {
            client.reload().await.map_err(map_err)?;
            eprintln!("Configuration reloaded.");
        }
        CliCommand::Override {
            group,
            duty_percent,
            timeout,
            cancel,
        } => {
            if cancel {
                client
                    .set_override(GroupId::from(group.clone()), None, None)
                    .await
                    .map_err(map_err)?;
                eprintln!("Override cleared: {group}");
            } else {
                let percent = duty_percent.ok_or_else(|| {
                    "a duty percentage is required unless --cancel is given".to_owned()
                })?;
                let fraction = (percent / 100.0).clamp(0.0, 1.0);
                client
                    .set_override(GroupId::from(group.clone()), Some(fraction), Some(timeout))
                    .await
                    .map_err(map_err)?;
                eprintln!("Override set: {group} -> {percent}% for {timeout}s");
            }
        }
        CliCommand::Calibrate { cancel: true, .. } => {
            client.cancel_calibration().await.map_err(map_err)?;
            eprintln!("The fans follow the temperatures again.");
        }
        CliCommand::Calibrate {
            groups, hold_secs, ..
        } => {
            let groups = groups.into_iter().map(GroupId::from).collect();
            let total = client.calibrate(groups, hold_secs).await.map_err(map_err)?;
            eprintln!(
                "Calibrating for {} min. Keep the load steady, then see: smartfansctl tuning",
                total.div_ceil(60),
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Translate an [`IpcError`] into the user-facing message documented for the
/// CLI.
fn describe_ipc_error(err: &IpcError, socket: &Path) -> String {
    match err {
        IpcError::SocketNotFound { path } => {
            format!(
                "daemon is not running (socket {} not found)",
                path.display()
            )
        }
        IpcError::Io(io) if io.kind() == ErrorKind::PermissionDenied => format!(
            "permission denied connecting to {} — are you in the 'smartfans' group?",
            socket.display(),
        ),
        IpcError::DaemonError { message } => message.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_command_parses() {
        let cli = Cli::try_parse_from(["smartfansctl", "status"]).expect("parse status");
        assert!(matches!(cli.command, CliCommand::Status));
    }

    #[test]
    fn override_command_parses_with_timeout() {
        let cli = Cli::try_parse_from([
            "smartfansctl",
            "override",
            "front_intake",
            "60",
            "--timeout",
            "120",
        ])
        .expect("parse override");
        match cli.command {
            CliCommand::Override {
                group,
                duty_percent,
                timeout,
                cancel,
            } => {
                assert_eq!(group, "front_intake");
                assert_eq!(duty_percent, Some(60.0));
                assert_eq!(timeout, 120);
                assert!(!cancel);
            }
            other => panic!("expected Override, got {other:?}"),
        }
    }

    #[test]
    fn override_cancel_parses() {
        let cli = Cli::try_parse_from(["smartfansctl", "override", "front_intake", "--cancel"])
            .expect("parse override --cancel");
        assert!(matches!(
            cli.command,
            CliCommand::Override { cancel: true, .. },
        ));
    }
}
