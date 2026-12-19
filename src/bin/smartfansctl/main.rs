//! `smartfansctl` — one-shot command-line client for the smartfans daemon.
//!
//! A thin shim over [`smartfans::ipc::IpcClient`]: it sends a single request,
//! prints the response, and exits.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use smartfans::ipc::{DaemonState, IpcClient, IpcError};
use smartfans::types::GroupId;

/// Control the smartfans daemon.
#[derive(Debug, Parser)]
#[command(name = "smartfansctl", about = "Control the smartfans daemon", version = smartfans::VERSION)]
struct Cli {
    /// IPC socket path.
    #[arg(long, default_value = "/run/smartfans/sock")]
    socket: PathBuf,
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
    Status {
        /// Show only sensor IDs and values (useful for config authoring).
        #[arg(long)]
        sensors: bool,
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
        /// Seconds to hold the override; omit for indefinite.
        #[arg(long)]
        timeout: Option<u64>,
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
        /// Custom CSV output path (default: timestamped file under `/var/lib/smartfans`).
        #[arg(long)]
        csv: Option<PathBuf>,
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
    let mut client = IpcClient::connect(&cli.socket)
        .await
        .map_err(|err| describe_ipc_error(&err, &cli.socket))?;
    let map_err = |err: IpcError| describe_ipc_error(&err, &cli.socket);

    match cli.command {
        CliCommand::Status { sensors } => {
            let state = client.get_state().await.map_err(map_err)?;
            if cli.json {
                let json = serde_json::to_string_pretty(&state).map_err(|err| err.to_string())?;
                println!("{json}");
            } else {
                print!("{}", render_status(&state, sensors));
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
            eprintln!("Reload triggered.");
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
                    .set_override(GroupId::from(group.clone()), Some(fraction), timeout)
                    .await
                    .map_err(map_err)?;
                match timeout {
                    Some(secs) => {
                        eprintln!("Override set: {group} -> {percent}% for {secs}s");
                    }
                    None => {
                        eprintln!("Override set: {group} -> {percent}% (indefinite)");
                    }
                }
            }
        }
        CliCommand::Characterize { action } => match action {
            CharacterizeAction::Start {
                groups,
                duty_steps,
                hold_secs,
                csv,
                abort_on_sensor_c,
            } => {
                let group_ids = groups.into_iter().map(GroupId::from).collect();
                let (csv_path, total_secs) = client
                    .start_characterization(
                        group_ids,
                        duty_steps,
                        hold_secs,
                        csv,
                        abort_on_sensor_c,
                    )
                    .await
                    .map_err(map_err)?;
                eprintln!(
                    "Characterization started: writing to {} (~{}s total)",
                    csv_path.display(),
                    total_secs,
                );
            }
            CharacterizeAction::Status => {
                let report = client
                    .get_characterization_status()
                    .await
                    .map_err(map_err)?;
                if cli.json {
                    let json = serde_json::to_string_pretty(&serde_json::json!({
                        "running": report.running,
                        "current_step": report.current_step,
                        "current_duty_fraction": report.current_duty_fraction,
                        "seconds_remaining_in_step": report.seconds_remaining_in_step,
                        "csv_path": report.csv_path,
                    }))
                    .map_err(|err| err.to_string())?;
                    println!("{json}");
                } else if report.running {
                    println!(
                        "step {} duty {:.0}% — {}s remaining — {}",
                        report.current_step.unwrap_or(0),
                        report.current_duty_fraction.unwrap_or(0.0) * 100.0,
                        report.seconds_remaining_in_step.unwrap_or(0),
                        report.csv_path.as_ref().map_or_else(
                            || "(unknown CSV)".to_owned(),
                            |p| p.display().to_string()
                        ),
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
fn render_status(state: &DaemonState, sensors_only: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();

    let mut sensors: Vec<_> = state.sensors.iter().collect();
    sensors.sort_by(|a, b| a.0.cmp(b.0));

    if sensors_only {
        for (id, snapshot) in sensors {
            let _ = writeln!(out, "{:<28} {:.1}°C", id.0, snapshot.value);
        }
        return out;
    }

    let _ = writeln!(out, "Sensors");
    for (id, snapshot) in sensors {
        let smoothed = state
            .smoothed_sensors
            .get(id)
            .copied()
            .unwrap_or(snapshot.value);
        let _ = writeln!(
            out,
            "  {:<22} {:>6.1}°C  (smoothed {smoothed:.1}°C)",
            id.0, snapshot.value,
        );
    }

    let _ = writeln!(out, "\nFan Groups");
    let mut groups: Vec<_> = state.commands.iter().collect();
    groups.sort_by(|a, b| a.0.cmp(b.0));
    for (id, fraction) in groups {
        let tach = state.tachs.get(id).copied().flatten();
        let tach_text = tach.map_or_else(|| "—".to_owned(), |rpm| format!("{rpm} RPM"));
        let binding = state.binding_rules.get(id).map_or("—", String::as_str);
        let _ = writeln!(
            out,
            "  {:<22} {:>5.1}%  {tach_text:>10}  binding {binding}",
            id.0,
            fraction * 100.0,
        );
    }

    let _ = writeln!(out, "\nSafety: {}", state.safety_status);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartfans::ipc::{SafetyStatus, SensorSnapshot};
    use smartfans::types::SensorId;

    #[test]
    fn status_command_parses() {
        let cli = Cli::try_parse_from(["smartfansctl", "status"]).expect("parse status");
        assert!(matches!(cli.command, CliCommand::Status { sensors: false },));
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
                assert_eq!(timeout, Some(120));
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
    fn render_status_lists_sensors_and_groups() {
        let mut state = DaemonState::default();
        state.sensors.insert(
            SensorId::from("k10temp:Tctl"),
            SensorSnapshot {
                value: 72.5,
                timestamp_ms: 0,
            },
        );
        state.commands.insert(GroupId::from("front"), 0.5);
        state.safety_status = SafetyStatus::Ok;

        let text = render_status(&state, false);
        assert!(text.contains("k10temp:Tctl"));
        assert!(text.contains("72.5°C"));
        assert!(text.contains("front"));
        assert!(text.contains("Safety: OK"));
    }

    #[test]
    fn render_status_sensors_only_omits_groups() {
        let mut state = DaemonState::default();
        state.sensors.insert(
            SensorId::from("k10temp:Tctl"),
            SensorSnapshot {
                value: 60.0,
                timestamp_ms: 0,
            },
        );
        state.commands.insert(GroupId::from("front"), 0.5);

        let text = render_status(&state, true);
        assert!(text.contains("k10temp:Tctl"));
        assert!(!text.contains("Fan Groups"));
    }
}
