# smartfansctl — CLI Client

**Binary:** `smartfansctl`
**Source:** `src/bin/smartfansctl/main.rs`

## Responsibility

A one-shot command-line interface for interacting with the daemon. Sends a single IPC request, prints the response, and exits. Runs **unprivileged** — requires only membership in the `fanctl` group to access the IPC socket at `/run/fanctld/sock`. No direct hardware access; every operation is delegated to the daemon.

`smartfansctl` is to `smartfansd` what `systemctl` is to `systemd`: a thin client that reflects daemon state and sends commands.

---

## Subcommands

| Subcommand | IPC Request | Description |
|---|---|---|
| `status` | `GetState` | Print all sensor readings, fan group duties, tach values, and safety status |
| `status --sensors` | `GetState` | Print only sensor IDs and their current values (useful for finding sensor IDs for config) |
| `config get` | `GetConfig` | Print the current config as TOML to stdout |
| `config set <file>` | `SetConfig { toml }` | Read a TOML file, send it to the daemon for validation and application |
| `reload` | `Reload` | Ask the daemon to reload its config from disk |
| `override <group> <duty%> [--timeout <secs>]` | `Override` | Pin a fan group to a fixed duty for a limited time |
| `override <group> --cancel` | `Override { duty_fraction: None }` | Cancel an active override |

---

## Public Types

```rust
/// Top-level CLI command.
#[derive(Debug, clap::Parser)]
#[command(name = "smartfansctl", about = "Control the smartfans daemon")]
pub struct Cli {
    /// IPC socket path. Defaults to the compiled-in default.
    #[arg(long, default_value = "/run/fanctld/sock")]
    pub socket: std::path::PathBuf,

    /// Output JSON instead of human-readable text.
    #[arg(long)]
    pub json: bool,

    #[command(subcommand)]
    pub command: CliCommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum CliCommand {
    /// Show current daemon status.
    Status {
        /// Show sensor IDs only (for use in config authoring).
        #[arg(long)]
        sensors: bool,
    },

    /// Config file operations.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },

    /// Reload config from disk.
    Reload,

    /// Override a fan group duty cycle.
    Override {
        /// Fan group ID as defined in config.
        group: String,
        /// Duty cycle as a percentage (0–100), or omit with `--cancel`.
        #[arg(conflicts_with = "cancel")]
        duty_percent: Option<f32>,
        /// Seconds to hold the override. Omit for indefinite.
        #[arg(long)]
        timeout: Option<u64>,
        /// Cancel an active override.
        #[arg(long)]
        cancel: bool,
    },
}

#[derive(Debug, clap::Subcommand)]
pub enum ConfigAction {
    /// Print the current daemon config.
    Get,
    /// Apply a config file to the daemon.
    Set {
        /// Path to the TOML config file.
        file: std::path::PathBuf,
    },
}
```

---

## Output Formats

### `status` (human-readable)

```
Sensors
  cpu_tctl        78.3°C  (smoothed: 77.0°C)
  gpu_junction    65.1°C  (smoothed: 65.0°C)
  nvme_composite  42.0°C  (smoothed: 42.0°C)

Fan Groups
  front_intake    50.2%   847 RPM   binding: cpu_tctl
  top_exhaust     39.6%   623 RPM   binding: gpu_junction

Safety: OK
```

### `status --sensors` (human-readable)

```
k10temp:Tctl         78.3°C
amdgpu:junction      65.1°C
nvme:Composite       42.0°C
```

### `status` (--json)

```json
{
  "sensors": { "k10temp:Tctl": { "value": 78.3, "timestamp_ms": 1712345600000 }, ... },
  "commands": { "front_intake": 0.502, ... },
  "tachs": { "front_intake": 847, ... },
  "binding_rules": { "front_intake": "cpu_tctl", ... },
  "safety_status": "ok"
}
```

### `config get`

Prints raw TOML to stdout. No formatting changes.

### `config set` success

```
Config applied successfully.
```

### `config set` error

```
Error: fan group 'rear_exhaust' has no rules pointing to it
```

(Exit code 1.)

### `override` success

```
Override set: front_intake → 60% for 120s
```

### `override --cancel` success

```
Override cleared: front_intake
```

---

## Error Handling

All errors are printed to stderr and exit with code 1:

- Daemon not running (socket not found): `Error: daemon is not running (socket /run/fanctld/sock not found)`
- Permission denied: `Error: permission denied connecting to /run/fanctld/sock — are you in the 'fanctl' group?`
- Config validation failure: `Error: <daemon error message>`
- Unknown fan group: `Error: fan group 'foo' not found`

---

## Implementation Notes

The binary is a thin shim over `smartfans::ipc::IpcClient`:

```rust
#[tokio::main]
async fn main() -> eyre::Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse();
    let mut client = IpcClient::connect(&cli.socket)
        .await
        .wrap_err_with(|| format!("connecting to {}", cli.socket.display()))?;

    match cli.command {
        CliCommand::Status { sensors } => {
            let state = client.get_state().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                print_status(&state, sensors);
            }
        }
        CliCommand::Config { action: ConfigAction::Get } => {
            let toml = client.get_config().await?;
            print!("{toml}");
        }
        CliCommand::Config { action: ConfigAction::Set { file } } => {
            let toml = std::fs::read_to_string(&file)
                .wrap_err_with(|| format!("reading {}", file.display()))?;
            client.set_config(toml).await?;
            eprintln!("Config applied successfully.");
        }
        CliCommand::Reload => {
            client.reload().await?;
            eprintln!("Reload triggered.");
        }
        CliCommand::Override { group, duty_percent, timeout, cancel } => {
            let duty_fraction = if cancel {
                None
            } else {
                Some(duty_percent.unwrap_or(0.0) / 100.0)
            };
            client.set_override(GroupId(group), duty_fraction, timeout).await?;
        }
    }

    Ok(())
}
```

---

## Integration Points

| Component | Interaction |
|---|---|
| `smartfans::ipc::IpcClient<UnixTransport>` | All commands go through this |
| `smartfansd` | The daemon that serves all requests |
| `smartfans-tui` | Parallel client; same socket, same group membership requirement |

---

## Test Strategy

### Unit tests

- `Cli::parse()` with `["status"]` → `CliCommand::Status { sensors: false }`.
- `Cli::parse()` with `["override", "front_intake", "60", "--timeout", "120"]` → correct `CliCommand::Override`.
- `Cli::parse()` with `["override", "front_intake", "--cancel"]` → `cancel: true`.
- `print_status` with a known `DaemonState` → expected string output (snapshot test).

### Integration tests

Spawn `smartfansd` against a tmpfs hwmon mock; invoke `smartfansctl` subcommands as child processes; assert stdout, stderr, and exit code.

- `smartfansctl status` exits 0 with non-empty output.
- `smartfansctl status --json` exits 0 with valid JSON.
- `smartfansctl config get` exits 0 with TOML matching the loaded config.
- `smartfansctl config set valid.toml` exits 0.
- `smartfansctl config set invalid.toml` exits 1 with error on stderr.
- `smartfansctl override front_intake 60 --timeout 10` exits 0.
- `smartfansctl override front_intake --cancel` exits 0.
- `smartfansctl status` with no daemon running exits 1 with a clear error.
