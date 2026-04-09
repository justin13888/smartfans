# Configuration Subsystem

**Module path:** `smartfans::config`

## Responsibility

Load, validate, and live-reload the user's configuration from a TOML file. Parse raw TOML into a fully-typed, internally-consistent `Config` struct. Reject invalid configurations before they reach any hardware. Distribute live-reloaded configs to the control loop and other subsystems via a watch channel.

---

## TOML Schema

Full reference schema with all fields and their defaults:

```toml
# /etc/smartfans/config.toml

[daemon]
# Control loop interval in milliseconds. Default: 1000.
poll_interval_ms = 1000

# Restart supervisor: how many consecutive control-loop failures before giving up.
# Default: 5.
max_consecutive_failures = 5

# Restart supervisor: how many seconds of stable operation before resetting
# the consecutive-failure counter. Default: 60.
min_stable_secs = 60

# Optional: path to append telemetry CSV for long-term analysis.
# Commented out = telemetry CSV disabled.
# telemetry_csv_path = "/var/log/smartfans/telemetry.csv"

# IPC socket path. Default: "/run/fanctld/sock".
ipc_socket_path = "/run/fanctld/sock"


[sensor_aliases]
# Maps a short human-readable alias to a stable SensorId string.
# The SensorId format is "{chip_name}:{label}" (or "{chip_name}@hwmonN:{label}"
# when two chips share a name).
# Run `smartfansctl status --sensors` to see all discovered sensor IDs.
cpu_tctl       = "k10temp:Tctl"
gpu_junction   = "amdgpu:junction"
nvme_composite = "nvme:Composite"


[[fan_group]]
# Unique identifier used in rules.
id = "front_intake"

# PWM channels that receive the same commanded duty cycle.
# Use one entry per channel; splitters appear as one channel.
channels = [
    { hwmon = "nct6798-isa-0290", pwm = 1 },
]

# Optional: the fan whose tach pin is wired to the sense input.
# If omitted, tach monitoring is disabled for this group.
tach_channel = { hwmon = "nct6798-isa-0290", fan = 1 }

# Minimum duty cycle (PWM value 0–255). Set above stall threshold.
floor = 60

# Maximum duty cycle. Normally 255.
ceiling = 255

# Slew rate in PWM steps per second for normal operation.
slew_normal = 2.0

# Slew rate in PWM steps per second when any controlling sensor exceeds ceiling_c.
slew_emergency = 50.0

# Minimum seconds between duty changes in normal operation.
dwell_secs = 30


[[fan_group]]
id = "top_exhaust"
channels = [{ hwmon = "nct6798-isa-0290", pwm = 2 }]
tach_channel = { hwmon = "nct6798-isa-0290", fan = 2 }
floor = 50
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30


[[rule]]
# Sensor alias from [sensor_aliases].
sensor = "cpu_tctl"

# Below this temperature: fan group stays at floor.
target_c = 75.0

# At or above this temperature: fan group goes to ceiling. Triggers emergency slew.
ceiling_c = 90.0

# Response curve between target and ceiling.
# Options: "linear", "quadratic", or "piecewise" (requires [[rule.curve.points]]).
curve = { type = "linear" }

# Hysteresis deadband in °C. Smoothed temperature only updates when raw
# reading exits this band around the current smoothed value.
hysteresis_c = 2.0

# Optional: temperature that triggers SafetyMonitor::ReleaseAll immediately.
# Must be above ceiling_c.
hard_limit_c = 95.0

# Fan group that receives the full (weight = 1.0) demand from this rule.
primary = "front_intake"

# Optional: fan group that receives a weighted fraction of this rule's demand.
secondary = { group = "top_exhaust", weight = 0.4 }


[[rule]]
sensor = "gpu_junction"
target_c = 70.0
ceiling_c = 95.0
curve = { type = "quadratic" }
hysteresis_c = 3.0
hard_limit_c = 105.0
primary = "top_exhaust"
secondary = { group = "front_intake", weight = 0.3 }


[[rule]]
sensor = "nvme_composite"
target_c = 55.0
ceiling_c = 70.0
curve = { type = "linear" }
hysteresis_c = 2.0
# No hard_limit_c for NVMe — drives throttle before damage occurs.
primary = "front_intake"
# No secondary — NVMe only drives front fans.


# Piecewise curve example (not used above):
# [[rule]]
# sensor = "cpu_tctl"
# target_c = 70.0
# ceiling_c = 95.0
# curve = { type = "piecewise", points = [
#     { temp_c = 70.0, duty_fraction = 0.0 },
#     { temp_c = 80.0, duty_fraction = 0.3 },
#     { temp_c = 90.0, duty_fraction = 0.8 },
#     { temp_c = 95.0, duty_fraction = 1.0 },
# ]}
# hysteresis_c = 2.0
# primary = "front_intake"
```

---

## Rust Types

### Validated runtime config

```rust
/// Fully parsed and validated configuration.
///
/// Constructed by `load()` or `validate()`. Never constructed directly.
/// All cross-references (sensor aliases, group IDs) are resolved; all
/// invariants (floor < ceiling, target < ceiling, etc.) are checked.
#[derive(Debug, Clone)]
pub struct Config {
    pub daemon: DaemonConfig,
    /// Alias → resolved SensorId. Aliases are used in rules and IPC output.
    pub sensor_aliases: std::collections::HashMap<String, SensorId>,
    /// GroupId → config. Iteration order is declaration order.
    pub fan_groups: indexmap::IndexMap<GroupId, FanGroupConfig>,
    /// Rules in declaration order.
    pub rules: Vec<RuleConfig>,
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub poll_interval_ms: u64,
    pub max_consecutive_failures: u32,
    pub min_stable_secs: u64,
    pub telemetry_csv_path: Option<std::path::PathBuf>,
    pub ipc_socket_path: std::path::PathBuf,
}

#[derive(Debug, Clone)]
pub struct FanGroupConfig {
    pub id: GroupId,
    pub channels: Vec<PwmChannel>,
    pub tach_channel: Option<TachChannel>,
    pub floor: DutyCycle,
    pub ceiling: DutyCycle,
    pub slew_normal: f32,
    pub slew_emergency: f32,
    pub dwell_secs: u32,
}

#[derive(Debug, Clone)]
pub struct TachChannel {
    /// hwmon chip name as it appears in the `name` file, e.g. `"nct6798-isa-0290"`.
    pub hwmon_chip: String,
    /// Fan index (the N in `fanN_input`).
    pub fan_index: u8,
}

#[derive(Debug, Clone)]
pub struct RuleConfig {
    /// The alias as written in the TOML (for error messages).
    pub sensor_alias: String,
    /// Resolved sensor ID.
    pub sensor_id: SensorId,
    pub target_c: Celsius,
    pub ceiling_c: Celsius,
    pub curve: crate::control::ResponseCurve,
    pub hysteresis_c: f32,
    /// Optional hard-limit for `SafetyMonitor`. If set, must be > `ceiling_c`.
    pub hard_limit_c: Option<Celsius>,
    pub primary: GroupId,
    pub secondary: Option<SecondaryGroup>,
}

#[derive(Debug, Clone)]
pub struct SecondaryGroup {
    pub group: GroupId,
    /// Weight in (0.0, 1.0].
    pub weight: f32,
}
```

### Error type

```rust
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("I/O error reading config: {0}")]
    Io(#[from] std::io::Error),

    #[error("TOML parse error: {0}")]
    Parse(#[from] toml::de::Error),

    #[error("sensor alias '{alias}' maps to unknown sensor ID '{id}' (run `smartfansctl status --sensors` to see available IDs)")]
    UnknownSensorAlias { alias: String, id: String },

    #[error("rule references sensor alias '{alias}' not defined in [sensor_aliases]")]
    UndefinedSensorInRule { alias: String },

    #[error("rule for sensor '{sensor}' references unknown fan group '{group}'")]
    UndefinedGroup { sensor: String, group: String },

    #[error("fan group '{group}': floor ({floor}) must be less than ceiling ({ceiling})")]
    FloorAboveCeiling { group: String, floor: u8, ceiling: u8 },

    #[error("rule for sensor '{sensor}': target_c ({target}) must be less than ceiling_c ({ceiling})")]
    TargetAboveCeiling { sensor: String, target: f32, ceiling: f32 },

    #[error("rule for sensor '{sensor}': hard_limit_c ({limit}) must be greater than ceiling_c ({ceiling})")]
    HardLimitBelowCeiling { sensor: String, limit: f32, ceiling: f32 },

    #[error("fan group '{group}' has no rules pointing to it — all groups must be referenced by at least one rule (to declare an intentionally-uncontrolled group, add a no-op rule)")]
    UnreferencedGroup { group: String },

    #[error("secondary group weight {weight} must be in (0.0, 1.0]")]
    InvalidWeight { weight: f32 },

    #[error("slew rate must be positive; got {rate} for group '{group}'")]
    InvalidSlewRate { group: String, rate: f32 },

    #[error("dwell_secs must be > 0 for group '{group}'")]
    InvalidDwellSecs { group: String },

    #[error("piecewise curve for sensor '{sensor}' breakpoints must be sorted by temp_c ascending and have at least 2 points")]
    InvalidPiecewiseCurve { sensor: String },

    #[error("poll_interval_ms must be > 0")]
    InvalidPollInterval,

    #[error("max_consecutive_failures must be > 0")]
    InvalidMaxFailures,
}
```

### Public functions

```rust
/// Load and validate a config from a TOML file.
///
/// This is the primary entry point. Reads the file, parses it, and
/// runs full validation. Returns the validated `Config` or a descriptive
/// `ConfigError`.
pub fn load(path: &std::path::Path) -> Result<Config, ConfigError>;

/// Validate a raw parsed config.
///
/// Separated from `load()` so that validation can be tested against
/// in-memory fixture data without filesystem access.
pub fn validate(raw: schema::RawConfig) -> Result<Config, ConfigError>;

/// Watch a config file for changes and reload on modification.
///
/// Uses `inotify` (Linux) to watch the file. On modification, re-runs
/// `load()`. If the new config is valid, it is sent on the channel.
/// If invalid, the error is logged and the channel retains the last
/// valid config.
///
/// Returns a `watch::Receiver<Arc<Config>>` that always holds the
/// current valid config. The receiver never blocks.
pub fn watch(
    path: std::path::PathBuf,
    initial: std::sync::Arc<Config>,
) -> Result<tokio::sync::watch::Receiver<std::sync::Arc<Config>>, ConfigError>;
```

---

## Validation Rules

All of the following are checked by `validate()` before returning `Ok(Config)`:

1. `poll_interval_ms > 0`
2. `max_consecutive_failures > 0`
3. For each `fan_group`: `floor < ceiling`
4. For each `fan_group`: `slew_normal > 0.0` and `slew_emergency > 0.0`
5. For each `fan_group`: `dwell_secs > 0`
6. For each `rule`: the sensor alias must exist in `[sensor_aliases]`
7. For each `rule`: `target_c < ceiling_c`
8. For each `rule`: `hard_limit_c > ceiling_c` (if present)
9. For each `rule`: `primary` must name a known `fan_group`
10. For each `rule`: `secondary.group` (if present) must name a known `fan_group`
11. For each `rule`: `secondary.weight` must be in `(0.0, 1.0]`
12. For each piecewise curve: at least 2 breakpoints, sorted ascending by `temp_c`, all `duty_fraction` in `[0.0, 1.0]`
13. Every `fan_group` must be referenced as `primary` or `secondary` by at least one rule

Rule 13 is intentionally strict: a fan group with no rules is almost always a misconfiguration. If you genuinely want a group to run at its floor forever, create a rule for a sensor that is always below its `target_c`.

---

## Reload Mechanism

When a `SIGHUP` is received or an `IpcRequest::Reload` arrives:

1. `load(config_path)` is called. If it fails, log the error and continue with the current config.
2. On success, send the new `Arc<Config>` to the `watch::Sender`.
3. The control loop, safety monitor, and IPC handler all hold `watch::Receiver`s and pick up the new config on their next iteration.
4. The actuator must be re-synchronized: any new channels in the config get `take_control()`; any removed channels get `release()`.

The swap is atomic from the perspective of each subsystem's next tick — there is no partial-apply window.

---

## Integration Points

| Consumer | How it uses config |
|---|---|
| `main.rs` (startup) | `load()` — abort if invalid |
| Control loop | `watch::Receiver` — hot-reload on each tick via `receiver.borrow()` |
| Safety monitor | Reads `hard_limits` and `safe_high_duty` from config at construction; rebuilt on reload |
| Actuator (startup) | Reads `fan_groups` to determine which channels to `take_control()` |
| IPC `GetConfig` | Returns the current config as TOML text (serialize `Config` back to TOML via `toml::to_string()`) |
| IPC `SetConfig` | Calls `validate(parsed_raw)` before applying; returns error if invalid |
| `ReplayHwmonSource` | Reads `sensor_aliases` to resolve IDs in CSV output |

---

## Test Strategy

### Fixture-based tests

`tests/fixtures/config/valid/` — configs that must parse and validate successfully.
`tests/fixtures/config/invalid/` — configs that must fail, each with a companion `.expected_error` text file containing the expected `ConfigError::to_string()` output.

Coverage targets:
- Every `ConfigError` variant must be triggered by at least one invalid fixture.
- At least one fixture per curve type (`linear`, `quadratic`, `piecewise`).
- Fixtures with 1, 2, and 4 fan groups.
- A fixture with a secondary group at minimum weight (`0.01`) and maximum weight (`1.0`).

### Unit tests

- `validate()` with a minimal valid in-memory `RawConfig` → `Ok`.
- `validate()` with `floor >= ceiling` → `Err(FloorAboveCeiling)`.
- `validate()` with an unreferenced fan group → `Err(UnreferencedGroup)`.
- `validate()` with a piecewise curve with only one breakpoint → `Err(InvalidPiecewiseCurve)`.
- `validate()` with a piecewise curve with unsorted breakpoints → `Err(InvalidPiecewiseCurve)`.
- `watch()` — write a valid config to a temp file; call `watch()`; overwrite the file with a new valid config; assert the receiver's latest value reflects the new config.
- `watch()` — overwrite with an invalid config; assert the receiver still holds the previous valid config.

### Round-trip test

- `load(path)` → serialize back with `toml::to_string()` → `load()` again → assert both `Config` values are structurally equal.
