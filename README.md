# smartfans

A Linux fan-control daemon optimised for a *steady, quiet* acoustic profile
rather than minimal temperature.

The motherboard already keeps the system safe — but it does so by ramping fans
up and down constantly, and a fluctuating noise floor is far more annoying than
a steady one. `smartfans` takes exclusive control of the PWM channels you
nominate and drives them to be "thermally adequate, acoustically boring": wide
hysteresis, slow slew rates, and long dwell times, with hard temperature
ceilings as a backstop.

## Components

| Binary          | Role                                                              |
| --------------- | ----------------------------------------------------------------- |
| `smartfansd`    | The daemon. Runs as root; the sole writer of `/sys/class/hwmon/*/pwmN`. |
| `smartfansctl`  | One-shot CLI client — status, config, reload, override.           |
| `smartfans-tui` | Interactive terminal UI for monitoring and live tuning.           |

The two clients are unprivileged and talk to the daemon over a Unix-domain
socket; all hardware control stays in the daemon.

## Building

```bash
cargo build --release
```

This produces `target/release/{smartfansd,smartfansctl,smartfans-tui}`.

## Installing

```bash
sudo install -Dm755 target/release/smartfansd    /usr/local/bin/smartfansd
sudo install -Dm755 target/release/smartfansctl  /usr/local/bin/smartfansctl
sudo install -Dm755 target/release/smartfans-tui /usr/local/bin/smartfans-tui
sudo install -Dm644 dist/smartfansd.service      /etc/systemd/system/smartfansd.service
sudo install -Dm644 dist/config.example.toml     /etc/smartfans/config.toml

# Let unprivileged users reach the IPC socket.
sudo groupadd -f smartfans && sudo usermod -aG smartfans "$USER"

sudo systemctl daemon-reload
sudo systemctl enable --now smartfansd
```

On many AM5/X670 boards the Nuvoton super-I/O chip needs
`acpi_enforce_resources=lax` on the kernel command line before the `nct6775`
driver will bind.

## Configuration

Edit `/etc/smartfans/config.toml` — see [`dist/config.example.toml`](dist/config.example.toml)
for a fully-commented reference. Discover your hardware's sensor IDs and fan
channels with `smartfansctl status --sensors`. Apply changes with
`smartfansctl reload` (or `kill -HUP`); the daemon also watches the file.

## Usage

```bash
smartfansctl status                 # sensors, fan groups, safety state
smartfansctl status --sensors       # raw sensor IDs (for config authoring)
smartfansctl override front 60      # pin a group to 60% duty
smartfans-tui                       # interactive monitor
```

Run any subsystem standalone with the example programs, e.g.
`cargo run --example sensor_dump` or `cargo run --example control_sim`.

## Development

| Command          | Description                       |
| ---------------- | --------------------------------- |
| `mise run test` | Run the test suite                |
| `mise run lint` | Clippy (`-D warnings`, all targets) |
| `mise run fmt`  | Format the code                   |
| `mise run coverage` | LLVM line coverage (minimum 80%)  |

The crate is split into independently-testable subsystems, each behind a trait
with mock implementations, so almost everything runs with no real hardware.
`smartfansd --hwmon-root <dir>` runs the whole daemon against a fake `hwmon`
tree.

## Documentation

The full design and reference docs live in [`docs/`](docs/).

| Group | Documents |
| --- | --- |
| Getting started | [setup.md](docs/setup.md) · [systemd.md](docs/systemd.md) · [tuning.md](docs/tuning.md) |
| Reference | [architecture.md](docs/architecture.md) · [config.md](docs/config.md) · [ipc.md](docs/ipc.md) · [ctl.md](docs/ctl.md) · [tui.md](docs/tui.md) |
| Subsystems | [sensor.md](docs/sensor.md) · [actuator.md](docs/actuator.md) · [control.md](docs/control.md) · [safety.md](docs/safety.md) · [telemetry.md](docs/telemetry.md) |
| Operations | [characterization.md](docs/characterization.md) |

## License

AGPL-3.0 — see [LICENSE](LICENSE) for details.
