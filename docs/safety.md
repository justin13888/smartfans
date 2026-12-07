# Safety Subsystem

**Module path:** `smartfans::safety`

## Responsibility

Independently monitor the daemon's health and escalate when things go wrong. Operates as a separate Tokio task, fed by a heartbeat channel from the control loop. When a problem is detected it takes over from the control loop — first to a safe-high preset, then to full motherboard automatic control. Escalation is **monotone within a session**: once escalated, the daemon does not silently recover. An operator restart is required to resume normal control.

---

## Public API

### Error types

```rust
#[derive(Debug, thiserror::Error)]
pub enum SafetyError {
    #[error("sensor {id:?} failed {count} consecutive reads")]
    ConsecutiveSensorFailures { id: SensorId, count: u32 },

    #[error("fan group {group:?} tach reads zero while duty is {duty}")]
    FanStalled { group: GroupId, duty: DutyCycle },

    #[error("control loop missed its deadline by {overrun_ms}ms")]
    DeadlineMissed { overrun_ms: u64 },

    #[error("sensor {id:?} crossed hard panic threshold {threshold}°C (reading: {value}°C)")]
    HardLimitCrossed {
        id: SensorId,
        threshold: Celsius,
        value: Celsius,
    },
}
```

### Escalation levels

```rust
/// Safety escalation levels, ordered from least to most severe.
///
/// Escalation is monotone: once a level is reached, only higher levels
/// can follow. The daemon does not auto-recover from `SafeHigh` or
/// `ReleaseAll` — a restart is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Escalation {
    /// Log a warning, take no hardware action.
    Warn,
    /// Set every PWM channel to `safe_high_duty` immediately.
    SafeHigh,
    /// Call `Actuator::release_all()` — return all channels to motherboard
    /// automatic control and exit the daemon.
    ReleaseAll,
}
```

### Heartbeat

```rust
/// Data the control loop sends to the safety monitor each tick.
#[derive(Debug, Clone)]
pub struct Heartbeat {
    /// Monotonically increasing tick counter. Gaps indicate missed ticks.
    pub tick_number: u64,
    /// Wall-clock time this heartbeat was generated.
    pub at: std::time::Instant,
    /// Number of consecutive read failures per sensor (0 = OK this tick).
    pub sensor_miss_counts: std::collections::HashMap<SensorId, u32>,
    /// Most-recent tach reading per group (None = no tach on this group).
    pub tach_readings: std::collections::HashMap<GroupId, Option<Rpm>>,
    /// Current commanded duty per group (used to detect stalled fans).
    pub current_duties: std::collections::HashMap<GroupId, DutyCycle>,
    /// Current raw sensor readings (used for hard-limit checking).
    pub sensor_values: std::collections::HashMap<SensorId, Celsius>,
}

/// Handle the control loop uses to send heartbeats.
///
/// Cloning this handle gives an additional sender; any sender can ping
/// the monitor. If the channel is full, the oldest heartbeat is dropped
/// (the monitor detects the gap via `tick_number`).
#[derive(Clone)]
pub struct WatchdogHandle {
    sender: tokio::sync::mpsc::Sender<Heartbeat>,
}

impl WatchdogHandle {
    /// Send a heartbeat. Returns immediately; never blocks the control loop.
    pub async fn ping(&self, heartbeat: Heartbeat);
}
```

### Clock trait (for testability)

```rust
/// Abstraction over wall-clock time.
///
/// Inject `FakeClock` in tests; use `SystemClock` in production.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> std::time::Instant;
}

/// Production clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

/// Test clock with manually-advanceable time.
pub struct FakeClock {
    current: std::sync::Mutex<std::time::Instant>,
}

impl FakeClock {
    pub fn new(start: std::time::Instant) -> Self;
    /// Advance the clock by `duration`. Does not affect any real sleep.
    pub fn advance(&self, duration: std::time::Duration);
}

impl Clock for FakeClock { ... }
```

### Safety configuration

```rust
#[derive(Debug, Clone)]
pub struct SafetyConfig {
    /// How many consecutive `SensorError` misses before escalating to `SafeHigh`.
    pub max_consecutive_sensor_failures: u32,
    /// How long without a heartbeat before escalating to `SafeHigh` (milliseconds).
    pub watchdog_timeout_ms: u64,
    /// Duty to apply to all channels when escalating to `SafeHigh`.
    pub safe_high_duty: DutyCycle,
    /// Hard temperature ceiling per sensor. Crossing any of these triggers
    /// immediate `ReleaseAll` regardless of other state.
    pub hard_limits: std::collections::HashMap<SensorId, Celsius>,
    /// How long a fan can report zero RPM while duty > floor before a
    /// `Warn` is emitted.
    pub stall_tolerance_secs: u32,
    /// Floor duty below which a zero tach is not considered a stall
    /// (fan may be intentionally stopped).
    pub stall_floor: DutyCycle,
}
```

### Safety monitor

```rust
/// Monitors the control loop and escalates on detected failures.
///
/// Runs as a Tokio task. Constructed with `SafetyMonitor::new`, which
/// returns both the monitor and the `WatchdogHandle` for the control loop.
pub struct SafetyMonitor<A, C>
where
    A: Actuator,
    C: Clock,
{
    config: SafetyConfig,
    actuator: std::sync::Arc<A>,
    clock: C,
    receiver: tokio::sync::mpsc::Receiver<Heartbeat>,
}

impl<A: Actuator, C: Clock> SafetyMonitor<A, C> {
    /// Construct the monitor.
    ///
    /// Returns `(monitor, watchdog_handle)`. Pass `watchdog_handle` to
    /// the control loop; spawn `monitor.run()` as a Tokio task.
    pub fn new(
        config: SafetyConfig,
        actuator: std::sync::Arc<A>,
        clock: C,
        channel_capacity: usize,
    ) -> (Self, WatchdogHandle);

    /// Run the monitor loop. Does not return while the watchdog channel is open.
    ///
    /// When the channel closes (daemon shutting down cleanly), the monitor
    /// exits without taking any action.
    pub async fn run(mut self);

    /// Evaluate one heartbeat against the current monitor state.
    ///
    /// Returns `Some((escalation, error))` if action is required, `None` otherwise.
    /// This is a pure function — no I/O, no side effects. Extracted for direct
    /// unit testing without running the async task.
    pub fn evaluate(
        &self,
        heartbeat: &Heartbeat,
        last_heartbeat_at: std::time::Instant,
        stall_starts: &std::collections::HashMap<GroupId, Option<std::time::Instant>>,
        current_escalation: Escalation,
    ) -> Option<(Escalation, SafetyError)>;
}
```

---

## Escalation Priority Order

`evaluate()` checks conditions in this exact order and returns the **first** match:

1. **Hard limit crossed** → `ReleaseAll`
   ```
   for (sensor_id, limit) in &config.hard_limits:
       if heartbeat.sensor_values[sensor_id] >= limit:
           return Some((ReleaseAll, HardLimitCrossed { ... }))
   ```

2. **Consecutive sensor failures** → `SafeHigh`
   ```
   for (sensor_id, count) in &heartbeat.sensor_miss_counts:
       if count >= config.max_consecutive_sensor_failures:
           return Some((SafeHigh, ConsecutiveSensorFailures { ... }))
   ```

3. **Fan stalled** → `Warn`
   ```
   for (group_id, tach) in &heartbeat.tach_readings:
       if tach == Some(Rpm(0))
          && heartbeat.current_duties[group_id] > config.stall_floor
          && stall_started_at[group_id] is Some(t)
          && clock.now() - t >= stall_tolerance_secs:
           return Some((Warn, FanStalled { ... }))
   ```

4. **Watchdog timeout** → `SafeHigh`
   ```
   if clock.now() - last_heartbeat_at > watchdog_timeout_ms:
       return Some((SafeHigh, DeadlineMissed { ... }))
   ```

If the new escalation level is ≤ the current level, it is logged but no hardware action is taken (monotone property).

---

## Action on Escalation

| Level | Action |
|---|---|
| `Warn` | `tracing::warn!` with structured fields; no hardware change |
| `SafeHigh` | `tracing::error!`; call `actuator.set_duty(ch, safe_high_duty)` for all owned channels; the control loop is not stopped but its subsequent `set_duty` calls will be overridden by the monitor on the next tick |
| `ReleaseAll` | `tracing::error!`; call `actuator.release_all()`; signal main task to exit with non-zero status |

---

## Integration Points

| Caller / Consumer | Interaction |
|---|---|
| Control loop (each tick) | `watchdog_handle.ping(heartbeat)` |
| `main.rs` (startup) | `SafetyMonitor::new()` → spawn `monitor.run()` as Tokio task |
| systemd | `WatchdogSec=` pings forwarded from control loop via `sd_notify(WATCHDOG=1)` inside `ping()` |
| Actuator | Called by monitor on `SafeHigh` and `ReleaseAll` escalations |
| Restart supervisor | Monitor task exit triggers the supervisor's restart logic |

---

## Test Strategy

### Unit tests — `evaluate()` in isolation

`evaluate()` is a pure function and the primary test target. No Tokio runtime needed.

- **Hard limit crossed:** `heartbeat.sensor_values[s] = limit + 1.0` → `(ReleaseAll, HardLimitCrossed)`.
- **Hard limit not yet crossed:** `sensor_values[s] = limit - 0.1` → `None`.
- **Consecutive failures:** `sensor_miss_counts[s] = max_consecutive_sensor_failures` → `(SafeHigh, ConsecutiveSensorFailures)`.
- **Fan stalled:** `tach = Some(Rpm(0))`, `duty > stall_floor`, stall start was `stall_tolerance_secs + 1` ago → `(Warn, FanStalled)`.
- **Fan stalled but duty at floor:** → `None` (fan may be intentionally stopped).
- **Watchdog timeout:** `last_heartbeat_at` is `watchdog_timeout_ms + 1` ago → `(SafeHigh, DeadlineMissed)`.
- **Monotone property:** current escalation is `SafeHigh`; new condition is `Warn` → still returns `None` (does not downgrade).

### Unit tests — `FakeClock`

- `FakeClock::advance(Duration::from_millis(watchdog_timeout_ms + 1))` without any heartbeats causes `evaluate()` to return `(SafeHigh, DeadlineMissed)`.

### Integration tests — async task

Spawn `SafetyMonitor::new(config, mock_actuator, fake_clock, 1)`:
- Send heartbeats with `ConsecutiveSensorFailures` → assert `MockActuator::duty_log()` shows `safe_high_duty` on all channels.
- Send heartbeat with `HardLimitCrossed` → assert `MockActuator::was_released() == true`.
- Close the watchdog channel (simulate clean shutdown) → assert `run()` returns without calling `release_all()`.

---

## Release-on-exit invariant

No matter how the daemon ends, every PWM channel it asserted control over
returns to its original `pwmN_enable` value — usually `5` (motherboard
automatic). This is the only invariant the rest of this document is
ultimately in service of. The chain of guarantees:

| Exit path | Where `release_all()` fires | Cleanup file? |
|---|---|---|
| Clean shutdown (`Ok` from supervisor) | Tail of `daemon::run` after the supervisor loop exits | Yes — `pwm_originals.json` removed |
| `SIGTERM` / `SIGINT` | Cancellation token wakes the supervisor; same tail as clean shutdown | Yes |
| `SIGHUP` (reload) | Not a shutdown — `apply_reload` re-resolves channels and may `release` the dropped ones | n/a |
| Panic on the control thread | `install_release_panic_hook` (`src/main.rs:60`) calls `release_all()` synchronously before unwinding | Yes |
| Panic on a Tokio worker | Tokio aborts the runtime; the supervisor's `tokio::select!` returns an error; release happens in the supervisor's error arm and the panic hook | Yes |
| Restart-supervisor backoff | `actuator.release_all()` between every failed iteration (`daemon/mod.rs:211`) | Yes (and re-asserted on next `take_control`) |
| Watchdog timeout | systemd sends `SIGTERM` first, then `SIGKILL` after `TimeoutStopSec`; the SIGTERM path runs cleanly | Yes (on SIGTERM); no on hard kill |
| `SIGKILL` (kernel out-of-memory, hard kill) | Nothing runs in the dying process | **No** — but the file persists |
| systemd `failed` state after `StartLimitBurst` | The previous shutdown attempt ran the SIGTERM path | Yes |

### The `SIGKILL` / process-crash corner

After a `SIGKILL` (or a kernel panic, or a power loss) the daemon's panic
hook does not run. PWM channels stay in `pwmN_enable = 1` (manual) at
whatever duty was last written. Two things still hold:

1. **`/run/fanctld/pwm_originals.json` survives** as long as the system is
   alive (it's on tmpfs, but tmpfs is preserved across daemon exits within
   a boot). On the next daemon start, `RealHwmonActuator::new` reads this
   file into its `owned` map *before* taking control of anything, so the
   next `release_all()` call (or even the next clean shutdown) restores
   the originals.
2. **A reboot resets everything anyway** — the BIOS reinitialises the
   super-I/O chip and motherboard automatic control resumes at boot.

### Async-safety of the panic hook

`actuator.release_all()` is **synchronous**. It uses `std::fs::write` for
each `pwmN_enable` write, not Tokio I/O. The hook runs in the panicking
thread's context, which is exactly what we want — even if the Tokio
runtime is being torn down, sync sysfs writes still succeed.

The actuator's mutex uses `unwrap_or_else(PoisonError::into_inner)`
(`src/actuator/hwmon.rs:71`), so a panic mid-mutation does not deadlock
the hook trying to acquire the same lock. Inside `release_all` every
write is wrapped in `if let Err(err) = ...` with logging — a single
failing channel does not abort the iteration over the rest.

The hook is also reentrancy-safe: if `release_all` itself panicked (it
won't, by inspection), the default panic handler would still print the
panic before aborting.

### What is *not* guaranteed

- **Time bound**: the SIGTERM path includes the supervisor draining
  in-flight IPC requests, flushing the telemetry CSV, etc. Up to several
  seconds may elapse between the signal and the actual PWM release.
  systemd's `TimeoutStopSec` (default 90 s) is the hard cap; on hitting
  it systemd issues `SIGKILL` and the recover-on-next-start path takes
  over.
- **Atomicity across multiple channels**: `release_all` writes channels
  one at a time. If the process dies between two channels (a
  near-impossible window for a sync handler), the first half is restored
  and the second half is recovered on next start.

### Manual verification

To smoke-test the invariant on a real machine:

```bash
sudo systemctl start smartfansd
sleep 5
sudo cat /sys/class/hwmon/hwmonX/pwmN_enable   # should read 1 (manual)
sudo kill -TERM "$(pidof smartfansd)"
sudo cat /sys/class/hwmon/hwmonX/pwmN_enable   # should read 5 (motherboard auto)
```

And to verify the hard-kill recovery path:

```bash
sudo systemctl start smartfansd
sleep 5
sudo kill -KILL "$(pidof smartfansd)"          # bypasses every handler
sudo cat /sys/class/hwmon/hwmonX/pwmN_enable   # still 1 (manual, stuck)
sudo cat /run/fanctld/pwm_originals.json       # contains the originals
sudo systemctl start smartfansd                # picks up originals, releases
sleep 2 && sudo systemctl stop smartfansd
sudo cat /sys/class/hwmon/hwmonX/pwmN_enable   # 5 again
```
