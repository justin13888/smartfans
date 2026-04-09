# Actuator Subsystem

**Module path:** `smartfans::actuator`

## Responsibility

Take exclusive ownership of PWM fan-control channels, set duty cycles, read tach values, and return ownership to the motherboard on shutdown — clean or unclean. This subsystem is the only part of the daemon that writes to `/sys/class/hwmon/*/pwmN`. It must leave every channel it touched in a safe state no matter how the process exits.

---

## Public API

### Error type

```rust
#[derive(Debug, thiserror::Error)]
pub enum ActuatorError {
    #[error("I/O error on channel {channel:?}: {source}")]
    Io {
        channel: PwmChannel,
        source: std::io::Error,
    },

    #[error("channel {channel:?} is not under our control")]
    NotOwned { channel: PwmChannel },

    #[error("channel {channel:?}: cannot take control — unexpected enable value {current}")]
    TakeControlFailed { channel: PwmChannel, current: u8 },

    #[error("failed to release channel {channel:?}: {source}")]
    ReleaseFailed {
        channel: PwmChannel,
        source: std::io::Error,
    },
}
```

### Trait

```rust
/// Controls a set of PWM fan channels.
///
/// Implementations must be `Send + Sync`. The main loop and the safety
/// monitor both hold an `Arc<dyn Actuator>` and may call `release_all()`
/// concurrently with `set_duty()`.
pub trait Actuator: Send + Sync {
    /// Assert exclusive control over a PWM channel.
    ///
    /// Records the original `pwmN_enable` value, persists it to disk,
    /// then writes `1` (manual control) to `pwmN_enable`. Must be called
    /// before `set_duty` or `tach`.
    fn take_control(&self, channel: &PwmChannel) -> Result<(), ActuatorError>;

    /// Set the PWM duty cycle for an owned channel.
    ///
    /// `duty` is in `[0, 255]` where 255 = 100% duty. Returns `NotOwned`
    /// if the channel was not previously acquired with `take_control`.
    fn set_duty(&self, channel: &PwmChannel, duty: DutyCycle) -> Result<(), ActuatorError>;

    /// Release control of a channel, restoring its original `pwmN_enable`.
    ///
    /// After this call the channel is removed from the owned set.
    /// Subsequent `set_duty` calls on it return `NotOwned`.
    fn release(&self, channel: &PwmChannel) -> Result<(), ActuatorError>;

    /// Release all currently-owned channels.
    ///
    /// Called from the shutdown path, the panic hook, and the supervisor
    /// restart loop. Best-effort: logs each error but does not stop on
    /// first failure. Never panics.
    fn release_all(&self);

    /// Read the tach (fan RPM) for a channel.
    ///
    /// Returns `None` if the channel has no associated `fanN_input` file
    /// or if the read fails transiently. Not an error — missing tach is
    /// normal for fan splitters where only one fan has a sense pin.
    fn tach(&self, channel: &PwmChannel) -> Result<Option<Rpm>, ActuatorError>;

    /// Return the set of channels currently under our control.
    fn owned_channels(&self) -> Vec<PwmChannel>;
}
```

---

## Implementations

### `RealHwmonActuator`

```rust
/// Actuator that writes to `/sys/class/hwmon/hwmonX/pwmN`.
pub struct RealHwmonActuator {
    /// Path where original `pwmN_enable` values are persisted across crashes.
    /// Typically `/run/fanctld/pwm_originals.json`.
    originals_path: std::path::PathBuf,
    /// Channel → original enable value, held in memory and on disk.
    owned: std::sync::Mutex<std::collections::HashMap<PwmChannel, u8>>,
}

impl RealHwmonActuator {
    /// Construct the actuator. Does not touch any hardware.
    ///
    /// `originals_path` is created (with parent directories) if it does
    /// not exist. If the file already exists (crash recovery), its
    /// contents are loaded into `owned` so that `release_all()` can
    /// restore them.
    pub fn new(originals_path: std::path::PathBuf) -> Result<Self, ActuatorError>;
}
```

**`take_control` algorithm:**

1. Read `pwmN_enable` from `channel.enable_path()`.
2. Parse as `u8`. If already `1` (already in manual mode — perhaps from a crashed previous run), accept it; record original as `1` so release also writes `1` (safest).
3. Persist `(channel, original_enable)` to `originals_path` JSON **before** writing the new enable value. Order matters: if the process crashes between the persist and the sysfs write, the supervisor can still restore the correct value.
4. Write `"1\n"` to `channel.enable_path()`.
5. Insert `(channel.clone(), original_enable)` into `owned`.

**`set_duty` algorithm:**

1. Check `owned` contains the channel; return `NotOwned` if not.
2. Write `format!("{}\n", duty.0)` to `channel.pwm_path()`.

**`release` algorithm:**

1. Remove `(channel, original_enable)` from `owned`.
2. Write `format!("{}\n", original_enable)` to `channel.enable_path()`.
3. Remove the entry from `originals_path` JSON (rewrite the file without this entry).

**`release_all` algorithm:**

1. Lock `owned`.
2. For each `(channel, original_enable)`: write `original_enable` to `enable_path()`, log any error, continue.
3. Clear `owned`.
4. Delete `originals_path` if it exists.

**`tach` algorithm:**

The tach file is co-located with the PWM file. Path convention (valid for `nct6xxx` chips): `channel.tach_path()` returns `hwmon_path/fanN_input` where N equals `channel.index`. For chips where the fan index doesn't match the PWM index, the caller should use `FanGroupConfig::tach_channel` to specify an explicit path.

---

### PWM Channel Path Convention

```
PwmChannel { hwmon_path: "/sys/class/hwmon/hwmon3", index: 1 }
  → pwm_path():    /sys/class/hwmon/hwmon3/pwm1
  → enable_path(): /sys/class/hwmon/hwmon3/pwm1_enable
  → tach_path():   /sys/class/hwmon/hwmon3/fan1_input
```

`nct6xxx` enable values:
- `0` — full speed (override)
- `1` — software manual (what we write)
- `5` — motherboard SmartFan automatic (**what we restore on release**)

On boards where enable `5` is not SmartFan automatic (rare), the original value read at `take_control` time is preserved exactly, so restoration is always safe.

---

### `MockActuator`

```rust
/// In-memory actuator for unit tests. No filesystem access.
pub struct MockActuator {
    owned: std::sync::Mutex<std::collections::HashSet<PwmChannel>>,
    duties: std::sync::Mutex<std::collections::HashMap<PwmChannel, DutyCycle>>,
    tach_values: std::collections::HashMap<PwmChannel, Option<Rpm>>,
    released_all: std::sync::Mutex<bool>,
}

impl MockActuator {
    /// Construct with pre-set tach return values.
    pub fn new(tach_values: std::collections::HashMap<PwmChannel, Option<Rpm>>) -> Self;

    /// Snapshot of all duty cycles written so far.
    pub fn duty_log(&self) -> std::collections::HashMap<PwmChannel, DutyCycle>;

    /// True if `release_all()` has been called at least once.
    pub fn was_released(&self) -> bool;
}

impl Actuator for MockActuator { ... }
```

---

### `RecordingActuator<A>`

Wraps any `Actuator` and captures every method call for test assertions.

```rust
/// Wraps another actuator and logs all calls.
pub struct RecordingActuator<A: Actuator> {
    inner: A,
    log: std::sync::Mutex<Vec<ActuatorEvent>>,
}

#[derive(Debug, Clone)]
pub enum ActuatorEvent {
    TakeControl { channel: PwmChannel, at: std::time::Instant },
    SetDuty { channel: PwmChannel, duty: DutyCycle, at: std::time::Instant },
    Release { channel: PwmChannel, at: std::time::Instant },
    ReleaseAll { at: std::time::Instant },
}

impl<A: Actuator> RecordingActuator<A> {
    pub fn new(inner: A) -> Self;

    /// Consume and return the full event log.
    pub fn into_log(self) -> Vec<ActuatorEvent>;

    /// Return a snapshot of the log without consuming.
    pub fn snapshot_log(&self) -> Vec<ActuatorEvent>;
}

impl<A: Actuator> Actuator for RecordingActuator<A> { ... }
```

---

## Integration Points

| Caller | What it calls |
|---|---|
| `main.rs` (startup) | `take_control()` for each channel in config |
| `main.rs` (shutdown) | `release_all()` on clean exit |
| Panic hook | `release_all()` (best-effort, synchronous) |
| Restart supervisor | `release_all()` before backoff sleep |
| Control loop | `set_duty()` after each `Controller::step()` |
| Control loop | `tach()` after each `set_duty()` for telemetry |
| Safety monitor | `set_duty(safe_high)` on `Escalation::SafeHigh`; `release_all()` on `Escalation::ReleaseAll` |

---

## Test Strategy

### Unit tests (with tmpfs)

Create a temporary directory mimicking an hwmon device:
```
tmp/
  pwm1          # contains "128\n"
  pwm1_enable   # contains "5\n"
  fan1_input    # contains "1200\n"
```

- **`take_control`** reads `5` from `pwm1_enable`, persists it to `originals.json`, writes `1` to `pwm1_enable`.
- **`set_duty(DutyCycle(200))`** writes `"200\n"` to `pwm1`.
- **`release`** reads `5` from `originals.json`, writes `"5\n"` to `pwm1_enable`, removes the entry from `originals.json`.
- **`release_all`** on crash-recovery: pre-populate `originals.json` with an entry; assert the enable value is restored even though `take_control` was never called this session.
- **`set_duty` without `take_control`** returns `Err(ActuatorError::NotOwned)`.
- **`tach`** reads `fan1_input`, returns `Some(Rpm(1200))`.

### Unit tests (MockActuator)

- `set_duty` without `take_control` → `NotOwned`.
- `release_all` sets `was_released() == true`.

### Unit tests (RecordingActuator)

- Events are recorded in call order with correct timestamps.
- `into_log` returns all events after wrapping a `MockActuator`.

### Integration test

- Run a mini control loop (5 ticks) against a tmpfs hwmon mock with `RecordingActuator<RealHwmonActuator>`.
- Assert the event log contains exactly 1 `TakeControl`, 5 `SetDuty`, and 1 `ReleaseAll`.
- Assert the final `pwm1_enable` value in the tmpfs equals the original `5`.
