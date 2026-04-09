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
