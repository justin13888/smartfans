# Architecture

## 1. Process Model

Three processes cooperate; only one ever touches hardware.

### `smartfansd` — the daemon

Runs as root. The **sole writer** to `/sys/class/hwmon/*/pwmN`. All other processes are pure clients.

**Singleton enforcement.** At startup the daemon opens `/run/fanctld/lock` and acquires an exclusive `flock(2)`. A second invocation finds the lock held and exits immediately with a clear error message. The lock is released automatically by the kernel when the process exits for any reason.

**Internal restart supervisor.** The main control loop runs inside a top-level retry loop. If the loop returns an error, the supervisor relaunches it with exponential backoff:

```rust
let mut consecutive_failures: u32 = 0;
loop {
    match run_control_loop(&config, &actuator, &sensor_source).await {
        Ok(ShutdownReason::SignalReceived) => break, // clean exit
        Ok(ShutdownReason::Reloaded) => {
            consecutive_failures = 0;
            continue;
        }
        Err(e) => {
            consecutive_failures += 1;
            if consecutive_failures >= config.daemon.max_consecutive_failures {
                tracing::error!(
                    target: "fanctld",
                    error = %e,
                    consecutive_failures,
                    "too many consecutive control-loop failures — giving up",
                );
                std::process::exit(1);
            }
            let backoff = Duration::from_secs(
                2u64.pow(consecutive_failures).min(60)
            );
            tracing::warn!(
                attempt = consecutive_failures,
                backoff_secs = backoff.as_secs(),
                "control loop failed; restarting after backoff",
            );
            // Best-effort PWM release before sleep so fans don't hold last value
            actuator.release_all();
            tokio::time::sleep(backoff).await;
        }
    }
}
```

The failure counter resets after `config.daemon.min_stable_secs` of uninterrupted successful ticks.

**systemd integration.** The outer restart boundary is `Restart=on-failure` in the unit file with `StartLimitBurst` / `StartLimitIntervalSec` as a final backstop. After `max_consecutive_failures` are hit and the process exits non-zero, systemd's `StartLimitBurst` prevents infinite restart loops and records the failure in the journal.

### `smartfansctl` — the CLI client

Unprivileged. Requires membership in the `fanctl` group to access `/run/fanctld/sock`. No `setuid`, no direct sysfs access. Sends a single IPC request, prints the response, and exits.

### `smartfans-tui` — the terminal UI

Unprivileged. Same `fanctl` group requirement as `smartfansctl`. Differs only in interaction model: long-lived interactive session vs. one-shot command.

```
   ┌──────────────┐         ┌──────────────────┐         ┌────────────┐
   │   smartfans  │ ◀─────▶ │   smartfansd     │ ◀─────▶ │   hwmon    │
   │      -tui    │   IPC   │   (root/systemd) │  sysfs  │  (kernel)  │
   └──────────────┘         └──────────────────┘         └────────────┘
   ┌──────────────┐                 │
   │ smartfansctl │ ◀─────▶ (same IPC socket)
   └──────────────┘         config.toml
```

---

## 2. Crate Layout

```
smartfans/
  src/
    main.rs                  # smartfansd entry point: singleton lock, restart supervisor, panic hook
    lib.rs                   # re-exports all public subsystem APIs
    types.rs                 # shared primitive types: Celsius, DutyCycle, Rpm, SensorId, GroupId, …
    sensor/
      mod.rs                 # SensorSource trait, SensorError, SensorDescriptor
      hwmon.rs               # RealHwmonSource
      mock.rs                # MockHwmonSource
      replay.rs              # ReplayHwmonSource
    actuator/
      mod.rs                 # Actuator trait, ActuatorError, PwmChannel
      hwmon.rs               # RealHwmonActuator
      mock.rs                # MockActuator
      recording.rs           # RecordingActuator<A>
    control/
      mod.rs                 # Controller, ControllerState, step()
      curve.rs               # ResponseCurve enum + evaluate()
      filter.rs              # HysteresisFilter, SlewLimiter, DwellLock
    safety/
      mod.rs                 # SafetyMonitor, WatchdogHandle, Clock trait, FakeClock
    config/
      mod.rs                 # Config, load(), validate(), watch()
      schema.rs              # raw TOML deserialization structs (private)
      validate.rs            # validation logic (private)
    ipc/
      mod.rs                 # Request, Response, DaemonState, IpcError
      transport.rs           # Transport trait, UnixTransport, InMemoryTransport
      server.rs              # IpcServer, handle_request()
      client.rs              # IpcClient<T>
    telemetry/
      mod.rs                 # TelemetryFrame, RingBuffer, CsvWriter, TelemetryError
    tui/
      mod.rs                 # App, Tab, run()
      client.rs              # thin wrapper around IpcClient for TUI use
      tabs/
        monitor.rs           # MonitorTab
        rules.rs             # RulesTab
        debug.rs             # DebugTab
  src/bin/
    smartfansctl/
      main.rs                # CLI entry point, CliCommand enum, IpcClient usage
```

---

## 3. Shared Types (`smartfans::types`)

These primitives are used by every subsystem. Defined once in `types.rs`, re-exported from `lib.rs`.

```rust
/// A temperature in degrees Celsius.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct Celsius(pub f32);

/// A PWM duty cycle in [0, 255].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord,
         serde::Serialize, serde::Deserialize)]
pub struct DutyCycle(pub u8);

impl DutyCycle {
    pub const MIN: Self = Self(0);
    pub const MAX: Self = Self(255);

    /// Clamp to [lo, hi].
    pub fn clamp(self, lo: Self, hi: Self) -> Self;

    /// Convert from a fraction in [0.0, 1.0], saturating at boundaries.
    pub fn from_fraction(f: f32) -> Self;

    pub fn as_fraction(self) -> f32 { self.0 as f32 / 255.0 }
}

/// Fan speed in revolutions per minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord,
         serde::Serialize, serde::Deserialize)]
pub struct Rpm(pub u32);

/// Stable sensor identifier derived from `(chip_name, label_or_index)`.
/// Not tied to the hwmon allocation-order number, which changes across boots.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SensorId(pub String);

/// Identifier for a configured fan group.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct GroupId(pub String);

/// Identifies a single PWM channel in sysfs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PwmChannel {
    /// Path to the hwmon directory, e.g. `/sys/class/hwmon/hwmon3`.
    pub hwmon_path: std::path::PathBuf,
    /// PWM index (the N in `pwmN`).
    pub index: u8,
}

impl PwmChannel {
    pub fn pwm_path(&self) -> std::path::PathBuf;        // hwmon_path/pwmN
    pub fn enable_path(&self) -> std::path::PathBuf;     // hwmon_path/pwmN_enable
    pub fn tach_path(&self) -> std::path::PathBuf;       // hwmon_path/fanN_input
}

/// One sensor reading.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SensorReading {
    pub id: SensorId,
    pub value: Celsius,
    pub timestamp_ms: u64, // unix epoch ms
}

/// All sensor readings from a single poll cycle.
pub type SensorReadings = std::collections::HashMap<SensorId, SensorReading>;

/// Commanded duty cycles for all fan groups, output of one control step.
pub type FanCommands = std::collections::HashMap<GroupId, DutyCycle>;
```

---

## 4. Control Loop Data Flow

```
Tokio interval (poll_interval_ms)
  │
  ├─► SensorSource::read()
  │       └─► miss-count tracking (consecutive failures per sensor)
  │
  ├─► SafetyMonitor ← WatchdogHandle::ping(heartbeat)
  │       └─► escalate if needed (bypasses control step)
  │
  ├─► Controller::step(readings, state, now)
  │       └─► (FanCommands, new ControllerState)
  │
  ├─► Actuator::set_duty(channel, duty) × N
  │
  ├─► Actuator::tach(channel) × N  → tach readings
  │
  ├─► RingBuffer::push(TelemetryFrame)
  │       └─► CsvWriter::write() if enabled
  │
  └─► Arc<RwLock<DaemonState>>::write()  ← IpcServer reads this on GetState
```

---

## 5. Startup Sequence

1. Parse CLI args; locate config file (default `/etc/smartfans/config.toml`).
2. Acquire singleton lock at `/run/fanctld/lock`; exit if already held.
3. Install `color_eyre` panic hook that calls `actuator.release_all()` before unwinding.
4. Initialize `tracing_subscriber` with systemd journal layer (`tracing-journald`).
5. Load and validate config; abort with structured error if invalid.
6. Initialize `RealHwmonSource`; call `discover()`; validate all sensor IDs in config exist.
7. Initialize `RealHwmonActuator`; for each channel in config:
   a. Read original `pwmN_enable`.
   b. Persist originals to `/run/fanctld/pwm_originals.json`.
   c. Call `take_control()`.
8. Spawn `IpcServer` Tokio task.
9. Spawn `SafetyMonitor` Tokio task.
10. Send `sd_notify(READY=1)` to systemd after the first successful control tick.

---

## 6. Shutdown Sequences

**Graceful (SIGTERM / SIGINT):**
1. Signal handler sets a `CancellationToken`; the main loop checks it each tick.
2. Stop accepting new IPC connections; drain in-flight requests.
3. `Actuator::release()` on every owned channel (restores original `pwmN_enable`).
4. Remove `/run/fanctld/pwm_originals.json`.
5. Flush `CsvWriter` if enabled.
6. Exit 0.

**Crash / panic (best-effort):**
1. `color_eyre` panic hook fires synchronously.
2. Hook calls `actuator.release_all()` — iterates owned channels, writes original enable values.
3. Logs panic via `tracing::error!` before the process unwinds.

**Supervisor restart between failures:**
1. After error return from `run_control_loop`, call `actuator.release_all()` so fans don't hold the last PWM value during the backoff sleep.
2. Sleep for backoff duration.
3. Re-initialize sensor source and actuator; re-enter control loop.

---

## 7. Cross-Cutting Conventions

| Convention | Detail |
|---|---|
| Error types | `thiserror` for all domain errors; `eyre::WrapErr` for app-level context |
| No bare `unwrap` | `unwrap()` / `expect()` only inside `#[cfg(test)]` blocks |
| Doc comments | All `pub` items must have `///` doc comments |
| Config distribution | `tokio::sync::watch::Receiver<Arc<Config>>` — zero-copy broadcast on reload |
| Watchdog channel | `tokio::sync::mpsc` bounded channel from control loop to `SafetyMonitor` |
| Tracing spans | Each subsystem uses a named span: `sensor`, `actuator`, `control`, `safety`, `ipc` |
| Timestamps | `std::time::Instant` internally; `std::time::SystemTime` only for CSV/IPC serialization |
| Serde | `serde::Serialize` + `serde::Deserialize` on all IPC-visible types; `#[serde(rename_all = "snake_case")]` throughout |

---

## 8. Test-driven architecture

Every subsystem in `src/` is built to be exercisable without real
hardware. This is not an optional nicety — it is the constraint that
shapes the module boundaries.

The pattern is the same in every subsystem:

- A **trait** defines the I/O surface (`SensorSource`, `Actuator`,
  `Transport`, `Clock`).
- A **real** implementation that talks to the kernel, the filesystem,
  or the system clock.
- A **mock** implementation driven by canned data, used in unit tests.
- Often a **replay** or **recording** variant for golden tests and
  post-mortem analysis (CSV-driven sensor playback, write-capturing
  actuator wrapper, in-memory IPC transport).

Higher layers take their dependencies as `Arc<dyn Trait>`, never by
concrete type, so a test can swap a real implementation for a mock with
a single line. The daemon's main loop is type-identical whether it's
running against `/sys/class/hwmon/*/pwmN` or a tmpfs directory created
by `src/testkit/sysfs.rs`.

The payoff is the golden replay test (`tests/control_golden.rs`): the
control logic is a pure function, so its output for a fixed input is
deterministic, so a CSV of real sensor data from a live session
produces a CSV of fan commands that is byte-for-byte stable across
runs. When the controller is changed, the diff in the golden file *is*
the review. End-to-end hardware verification is reduced to one
final smoke test on a real machine.

## 9. Module dependency map

```
              ┌────────────────┐
              │   types.rs     │  (Celsius, DutyCycle, SensorId, …)
              └───┬─────────┬──┘
                  │         │
        ┌─────────▼──┐  ┌───▼──────────┐
        │   sensor   │  │   actuator   │
        └─────┬──────┘  └──┬───────────┘
              │            │
        ┌─────▼────────────▼─────┐    ┌──────────────┐
        │         control        │◀───│    config    │
        └────────────┬───────────┘    └──────┬───────┘
                     │                       │
              ┌──────▼───────┐               │
              │    safety    │               │
              └──────┬───────┘               │
                     │                       │
              ┌──────▼───────────────────────▼──┐
              │            daemon               │  (control loop, supervisor)
              └────────┬───────────────────┬────┘
                       │                   │
              ┌────────▼─────┐     ┌───────▼──────┐
              │  telemetry   │     │     ipc      │
              └──────────────┘     └───┬──────────┘
                                       │
                              ┌────────▼─────────┐
                              │   tui  /  ctl    │
                              └──────────────────┘
```

Arrows are "uses". The graph is a DAG by construction — no module
imports anything above it. `testkit` is the only module that crosses
layers, and it is `#[cfg(any(test, feature = "testkit"))]`-gated so it
never lands in the release binary.
