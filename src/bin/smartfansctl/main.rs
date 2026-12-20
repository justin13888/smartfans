//! `smartfansctl` — one-shot command-line client for the smartfans daemon.
//!
//! A thin shim over [`smartfans::ipc::IpcClient`]: it sends a single request,
//! prints the response, and exits.

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

mod inventory;

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use smartfans::health::HealthReport;
use smartfans::ipc::{DaemonState, IpcClient, IpcError};
use smartfans::types::GroupId;

/// Control the smartfans daemon.
#[derive(Debug, Parser)]
#[command(name = "smartfansctl", about = "Control the smartfans daemon", version = smartfans::VERSION)]
struct Cli {
    /// Daemon socket [default: the system daemon's, else this user's].
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Print machine-readable JSON instead of human-readable text.
    #[arg(long)]
    json: bool,
    /// The command to run.
    #[command(subcommand)]
    command: CliCommand,
}

/// A `smartfansctl` subcommand.
#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Show the current daemon status.
    Status,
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
    /// Characterize fan groups: sweep duties, log a CSV.
    Characterize {
        /// Characterization action.
        #[command(subcommand)]
        action: CharacterizeAction,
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

/// A `smartfansctl characterize` action.
#[derive(Debug, Subcommand)]
enum CharacterizeAction {
    /// Start a sweep on the listed fan groups.
    Start {
        /// Fan groups to sweep, comma-separated (e.g. `front_intake,top_exhaust`).
        #[arg(long, value_delimiter = ',', required = true)]
        groups: Vec<String>,
        /// Duty fractions to step through, comma-separated (e.g. `0.2,0.4,0.6`).
        #[arg(
            long,
            value_delimiter = ',',
            required = true,
            num_args = 1..,
        )]
        duty_steps: Vec<f32>,
        /// Seconds to hold each step.
        #[arg(long, default_value_t = 180)]
        hold_secs: u32,
        /// Per-job sensor panic temperature, °C.
        #[arg(long)]
        abort_on_sensor_c: Option<f32>,
    },
    /// Print the current characterization status.
    Status,
    /// Cancel any in-progress characterization job.
    Cancel,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("Error: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Execute the parsed command, returning a clean error message on failure.
async fn run() -> Result<(), String> {
    let cli = Cli::parse();
    if let CliCommand::Sensors { hwmon_root } = &cli.command {
        print!(
            "{}",
            inventory::render(hwmon_root).map_err(|err| err.to_string())?
        );
        return Ok(());
    }
    let socket = cli.socket.unwrap_or_else(smartfans::ipc::default_socket);
    let mut client = IpcClient::connect(&socket, "smartfansctl")
        .await
        .map_err(|err| describe_ipc_error(&err, &socket))?;
    let map_err = |err: IpcError| describe_ipc_error(&err, &socket);

    match cli.command {
        CliCommand::Sensors { .. } => {}
        CliCommand::Status => {
            let (state, health) = client.get_state().await.map_err(map_err)?;
            if cli.json {
                let both = serde_json::json!({ "state": state, "health": health });
                let json = serde_json::to_string_pretty(&both).map_err(|err| err.to_string())?;
                println!("{json}");
            } else {
                print!("{}", render_status(&state, &health));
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
        CliCommand::Characterize { action } => match action {
            CharacterizeAction::Start {
                groups,
                duty_steps,
                hold_secs,
                abort_on_sensor_c,
            } => {
                let group_ids = groups.into_iter().map(GroupId::from).collect();
                let (csv_path, total_secs) = client
                    .start_characterization(group_ids, duty_steps, hold_secs, abort_on_sensor_c)
                    .await
                    .map_err(map_err)?;
                eprintln!(
                    "Characterization started: writing to {} (~{}s total)",
                    csv_path.display(),
                    total_secs,
                );
            }
            CharacterizeAction::Status => {
                let (state, _) = client.get_state().await.map_err(map_err)?;
                let job = state.characterization;
                if cli.json {
                    let json = serde_json::to_string_pretty(&job).map_err(|err| err.to_string())?;
                    println!("{json}");
                } else if let Some(job) = job {
                    println!(
                        "step {} of {}: duty {:.0} %, {} s left; writing to {}",
                        job.current_step + 1,
                        job.total_steps,
                        job.current_duty_fraction * 100.0,
                        job.seconds_remaining_in_step,
                        job.csv_path.display(),
                    );
                } else {
                    println!("no characterization in progress");
                }
            }
            CharacterizeAction::Cancel => {
                client.cancel_characterization().await.map_err(map_err)?;
                eprintln!("Characterization cancel requested.");
            }
        },
    }
    Ok(())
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

/// Render the human-readable `status` output.
fn render_status(state: &DaemonState, health: &HealthReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if state.tick == 0 {
        let _ = writeln!(out, "The daemon is starting.");
    }
    let names = state.sensors.iter().map(|sensor| sensor.name.len());
    let names = names.chain(state.groups.iter().map(|group| group.id.0.len()));
    let width = names.max().unwrap_or(0);

    let _ = writeln!(out, "Temperatures");
    for sensor in &state.sensors {
        let value = sensor
            .value
            .map_or_else(|| "failed".to_owned(), |value| format!("{value:.1} °C"));
        let cooled_by = state.cooled_by(&sensor.name);
        let cooled_by: Vec<_> = cooled_by.iter().map(|group| group.id.0.as_str()).collect();
        let _ = writeln!(
            out,
            "  {:<width$}  {value:>8}  limit {:.0} °C, cooled by {}",
            sensor.name,
            sensor.limit,
            cooled_by.join(", "),
        );
    }
    let _ = writeln!(out, "\nFans");
    for group in &state.groups {
        let speed = match group.rpm {
            Some(rpm) => format!("{rpm} RPM"),
            None if group.has_tach => "no RPM".to_owned(),
            None => String::new(),
        };
        let _ = writeln!(
            out,
            "  {:<width$}  {:>6.0} %  {speed:>8}  {}",
            group.id.0,
            group.duty * 100.0,
            group.reason(),
        );
    }
    let _ = writeln!(out, "\n{}", health.summary());
    for problem in &health.problems {
        let _ = writeln!(out, "  {}\n    {}", problem.message, problem.remedy);
    }
    if state.observing {
        let _ = writeln!(out, "Only observing: the firmware controls the fans");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartfans::health::Severity;
    use smartfans::testkit::sample_state;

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

    #[test]
    fn status_shows_every_sensor_and_why_each_fan_runs() {
        let health = smartfans::Health::default();
        health.raise("k", Severity::Warning, "A disk failed", "Replace it");
        assert_eq!(
            render_status(&sample_state(), &health.report()),
            "\
Temperatures
  cpu     81.5 °C  limit 95 °C, cooled by front, rear
  disk     failed  limit 83 °C, cooled by front

Fans
  front      50 %   900 RPM  rising to 63 % for cpu
  rear       25 %            pinned for 10 more min

A disk failed
  A disk failed
    Replace it
"
        );
    }
}
