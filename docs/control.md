# Control Logic Subsystem

**Module path:** `smartfans::control`

## Responsibility

Given current sensor readings and the previous controller state, decide the new duty cycle for every fan group. This subsystem is a **pure function** — no I/O, no side effects, no global state. The same inputs always produce the same outputs. All timing information is passed in explicitly so the subsystem is deterministically testable.

---

## Public API

### State types

```rust
/// All state carried forward from one control tick to the next.
///
/// This is pure data. The control loop owns one instance and passes it
/// into `Controller::step()`, receiving the updated state in return.
#[derive(Debug, Clone)]
pub struct ControllerState {
    /// Hysteresis-filtered ("smoothed") temperature per sensor.
    /// The controller acts on these values, not raw readings.
    pub smoothed: std::collections::HashMap<SensorId, Celsius>,

    /// Currently commanded duty cycle per fan group.
    pub current_duty: std::collections::HashMap<GroupId, DutyCycle>,

    /// Timestamp of the last duty change per group.
    /// `None` means no change has been issued yet this session.
    pub last_change: std::collections::HashMap<GroupId, std::time::Instant>,

    /// Whether each group is currently in emergency (ceiling-crossed) mode.
    pub emergency: std::collections::HashMap<GroupId, bool>,
}

impl ControllerState {
    /// Construct the initial state: all duties at group floor, no dwell lock, no emergency.
    pub fn initial(config: &crate::config::Config) -> Self;
}
```

### Response curves

```rust
/// Describes how fan speed scales between a sensor's target and ceiling temperatures.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ResponseCurve {
    /// Linear ramp: 0% at target, 100% at ceiling.
    Linear,

    /// Quadratic (convex) ramp: slow at first, steeper near ceiling.
    /// Useful when you want fans to stay quieter in the mid-range.
    Quadratic,

    /// Piecewise linear: user-specified (temperature, duty) breakpoints.
    /// Points must be sorted by temperature, ascending.
    /// The curve is clamped to [0%, 100%] outside the specified range.
    Piecewise(Vec<PiecewisePoint>),
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct PiecewisePoint {
    pub temp_c: f32,
    /// Duty as a fraction in [0.0, 1.0].
    pub duty_fraction: f32,
}

impl ResponseCurve {
    /// Evaluate the curve at `temp`.
    ///
    /// Returns a raw duty fraction in [0.0, 1.0]:
    /// - `temp <= target_c` → `0.0` (fan stays at floor)
    /// - `temp >= ceiling_c` → `1.0` (fan at ceiling)
    /// - Between: interpolated according to curve type.
    ///
    /// The caller scales this fraction into the group's `[floor, ceiling]`
    /// PWM range and applies the secondary weight if applicable.
    pub fn evaluate(&self, temp: Celsius, target_c: Celsius, ceiling_c: Celsius) -> f32;
}
```

### Filters

```rust
/// Hysteresis filter: the smoothed temperature only updates when the raw
/// reading leaves a deadband around the current smoothed value.
///
/// This prevents constant small fluctuations (±0.5°C noise) from
/// triggering duty changes.
#[derive(Debug, Clone)]
pub struct HysteresisFilter {
    /// Half-width of the deadband in degrees C.
    /// A reading within `±(deadband / 2)` of the current smoothed value
    /// is ignored.
    pub deadband: f32,
}

impl HysteresisFilter {
    /// Apply the filter.
    ///
    /// Returns `raw` if `|raw - current| > deadband / 2`; else `current`.
    pub fn apply(&self, raw: Celsius, current: Celsius) -> Celsius;
}

/// Slew-rate limiter: caps the maximum per-second change in duty cycle.
///
/// Normal operation uses a slow rate (nearly imperceptible).
/// Emergency mode (any sensor above ceiling) uses a fast rate (uncapped
/// in practice: `emergency_rate` is set high enough to reach ceiling in one tick).
#[derive(Debug, Clone)]
pub struct SlewLimiter {
    /// Maximum PWM steps per second in normal operation (e.g. 2.0).
    pub normal_rate: f32,
    /// Maximum PWM steps per second in emergency operation (e.g. 255.0).
    pub emergency_rate: f32,
}

impl SlewLimiter {
    /// Compute the new duty given current duty, target, elapsed time, and mode.
    ///
    /// The result is clamped to [0, 255] before return.
    pub fn apply(
        &self,
        current: DutyCycle,
        target: DutyCycle,
        elapsed_secs: f32,
        emergency: bool,
    ) -> DutyCycle;
}

/// Minimum dwell lock: prevents changing a group's duty more than once
/// per `min_dwell_secs`, except in emergency.
#[derive(Debug, Clone)]
pub struct DwellLock {
    /// Minimum seconds between duty changes under normal conditions.
    pub min_dwell_secs: u32,
}

impl DwellLock {
    /// Returns `true` if a duty change is permitted.
    ///
    /// A change is allowed when:
    /// - `last_change` is `None` (first change), OR
    /// - `now - last_change >= min_dwell_secs`, OR
    /// - `emergency` is `true` (dwell is bypassed in emergency mode).
    pub fn may_change(
        &self,
        last_change: Option<std::time::Instant>,
        now: std::time::Instant,
        emergency: bool,
    ) -> bool;
}
```

### Controller

```rust
/// The fan control engine.
///
/// Stateless: all mutable state lives in `ControllerState`. Construct
/// once at startup; re-use the same instance across config reloads by
/// calling `Controller::new` with the updated config.
pub struct Controller {
    config: std::sync::Arc<crate::config::Config>,
}

impl Controller {
    pub fn new(config: std::sync::Arc<crate::config::Config>) -> Self;

    /// Advance the controller by one tick.
    ///
    /// This is a pure function. It reads `readings` and `state`, computes
    /// `FanCommands`, and returns the updated `ControllerState`. It
    /// performs no I/O and takes no locks.
    ///
    /// `now` is passed in explicitly so tests can control time precisely.
    pub fn step(
        &self,
        readings: &SensorReadings,
        state: ControllerState,
        now: std::time::Instant,
    ) -> (FanCommands, ControllerState);

    /// Identify which rule is the binding constraint for each group.
    ///
    /// A rule is the binding constraint for group G if its demand is the
    /// maximum among all rules that point to G. Used by the TUI debug tab
    /// and the IPC `GetState` response.
    pub fn binding_rules(
        &self,
        readings: &SensorReadings,
        state: &ControllerState,
        now: std::time::Instant,
    ) -> std::collections::HashMap<GroupId, SensorId>;
}
```

---

## Algorithm: `Controller::step`

For each rule in `config.rules` (in order):

**Step 1 — Hysteresis filter**
```
smoothed[sensor] = HysteresisFilter { deadband: rule.hysteresis_c }
                    .apply(readings[sensor].value, state.smoothed[sensor])
```
If the sensor is absent from `readings` (transient miss), carry forward the previous smoothed value unchanged. The safety subsystem tracks consecutive misses; the controller is not responsible for sensor failures.

**Step 2 — Emergency detection**
```
emergency[group] = smoothed[sensor] >= rule.ceiling_c
```
Emergency is per-group, latched until the sensor drops below `ceiling_c - hysteresis/2`.

**Step 3 — Curve evaluation**
```
fraction = rule.curve.evaluate(smoothed[sensor], rule.target_c, rule.ceiling_c)
```

**Step 4 — Demand computation**

Scale the fraction into the group's `[floor, ceiling]` PWM range:
```
demand = floor + fraction * (ceiling - floor)
```
For primary demand: `weight = 1.0`.
For secondary demand: `weight = rule.secondary.weight` (e.g. `0.4`), applied as:
```
demand_secondary = floor + weight * fraction * (ceiling - floor)
```

**Step 5 — Max-based mixing** (per group, after all rules are evaluated)
```
group_target = max(demand from all rules pointing to this group)
```
Max-based mixing is the key safety property: adding a new rule can only ever increase a group's commanded duty, never decrease it.

**Step 6 — Dwell lock check**
```
if !DwellLock { min_dwell_secs: group.dwell_secs }
       .may_change(state.last_change[group], now, emergency[group]):
    group_target = state.current_duty[group]   // hold current duty
```

**Step 7 — Slew limiting**
```
elapsed_secs = (now - state.last_tick).as_secs_f32()
new_duty = SlewLimiter { normal_rate: group.slew_normal, emergency_rate: group.slew_emergency }
            .apply(state.current_duty[group], group_target, elapsed_secs, emergency[group])
```

**Step 8 — Floor/ceiling clamp**
```
new_duty = new_duty.clamp(DutyCycle(group.floor), DutyCycle(group.ceiling))
```

**Step 9 — State update**
```
if new_duty != state.current_duty[group]:
    state.last_change[group] = now
state.current_duty[group] = new_duty
state.smoothed[sensor] = smoothed[sensor]   // persist hysteresis state
```

---

## Why the manual approach is sound

The intuition that worries first-time readers — "we can't measure
airflow at every component, and there are too many cross-couplings to
model" — is correct, and it's exactly why this subsystem *does not*
try to build a physical model.

What the user must specify in `[[rule]]` is the **ordinal** relationship
between sensors and fan groups: "this fan group affects this sensor
more than that fan group does." They do *not* need to know how much
more. The max-based mixing in Step 5 means even a wrong weight on a
secondary group is harmless — it just causes that fan to do some
unnecessary work occasionally. There's no setpoint to hit, no
coefficient to tune, no model to fit.

This works because each sensor's temperature is a monotonically
decreasing function of the relevant fan's airflow within the operating
range. Monotone single-input control problems are forgiving. We're not
trying to hit a setpoint precisely; we're trying to stay below a ceiling
with as little fan motion as possible, and *"stay below" plus "max-mix"
plus "slew limit"* gives a stable controller without ever knowing a
thermal coefficient.

The model is "wrong" in the George Box sense, but it's the right *kind*
of wrong for a quasi-steady-state monotone control problem with hard
ceilings as a backstop. **Don't try to estimate airflow. Estimate
nothing. Just regulate.**

### Where the manual approach is genuinely weak

Two failure modes are real, and `smartfans` addresses each:

1. **Transients.** A sudden GPU load spike causes junction to overshoot
   before the fans react. Mitigation: `target_c` is set several degrees
   below any temperature the silicon would care about; the slack
   absorbs the transient. The emergency-slew path handles the case
   where the transient pushes a sensor past `ceiling_c`.
2. **Finding the *minimum* fan speed that holds steady-state.**
   Mitigation: the [characterization mode](characterization.md) sweeps
   each fan group through duty cycles under the user's actual workload
   and logs the resulting steady-state sensor values to CSV. The user
   reads the curves and picks floors/targets with margin. One-time
   exercise; see [`tuning.md`](tuning.md) for the workflow.

The TUI Debug tab additionally shows a rolling-window correlation of
`dPWM` vs `dT_smoothed` per `(group, sensor)` pair — purely
observational, no physics — so a user can verify after the fact that
each fan group actually does work on the sensors its rules claim it does.

### Why not PID, auto-tuning, or ML?

These are recurring proposals; the answer is the same in each case.

- **PID.** A PID controller tries to drive an error term to zero. There
  is no error term here — the system isn't tracking a setpoint, it's
  staying below a ceiling. A PID would either be tuned so loose that
  it's worse than the current approach, or so tight that it produces
  exactly the noise-floor fluctuation we built this daemon to avoid.
- **Auto-tuning.** The thing we're tuning is the user's preference for
  noise vs. temperature. That's not learnable from sensor data alone.
- **ML.** Cross-validation requires labelled examples of "good" fan
  control. The user doesn't have labels. The system is also small
  enough that the ML model would be massively over-parameterised
  relative to the data.

If you want richer behaviour, the right shape is *more rules and finer
curves* in the existing framework, not a different controller. See
[`tuning.md`](tuning.md) for the workflow.

---

## Key Invariants

These invariants are enforced by the algorithm and verified by property tests:

1. **Monotonicity.** If all sensor readings in `readings_b` are ≥ the corresponding readings in `readings_a` (with identical states and timestamps), then `commands_b[g] >= commands_a[g]` for every group `g`.

2. **Slew bound.** `|commands[g][t+1] - commands[g][t]| ≤ normal_rate × elapsed_secs + 1` (the `+1` accounts for rounding). Strictly `emergency_rate × elapsed_secs + 1` in emergency mode.

3. **Emergency override.** If any sensor in any rule pointing to group `g` reads at or above `rule.ceiling_c`, the dwell lock is bypassed and the slew limiter uses `emergency_rate`. The duty will reach `group.ceiling` within `ceil(255 / emergency_rate)` seconds.

4. **Floor clamp.** `commands[g] >= group.floor` for all groups `g`, always.

5. **Ceiling clamp.** `commands[g] <= group.ceiling <= 255` for all groups `g`, always.

---

## Test Strategy

### Unit tests

- **`HysteresisFilter::apply`** — raw within deadband → smoothed unchanged; outside deadband → smoothed updated.
- **`SlewLimiter::apply`** — normal rate respected; emergency rate respected; already-at-target → no change.
- **`DwellLock::may_change`** — within dwell period → `false`; expired → `true`; emergency → always `true`; `last_change = None` → `true`.
- **`ResponseCurve::evaluate`**:
  - `Linear`: below target → `0.0`, above ceiling → `1.0`, midpoint → `0.5`.
  - `Quadratic`: midpoint → less than `0.5` (convex).
  - `Piecewise`: breakpoints and interpolation between them.
- **`Controller::step`** single rule, single group: verify the correct duty is produced at `temp = target`, `target + delta`, and `ceiling`.
- **`Controller::step`** two rules competing for one group: verify the higher demand wins.
- **Secondary weight**: a secondary-group demand with `weight = 0.5` produces half the fraction of a primary demand at the same temperature.

### Property tests (proptest)

- **Monotonicity.** Generate two sensor reading maps where `b[s] >= a[s]` for all sensors; assert `step(b) >= step(a)` for all groups (after one tick from identical state).
- **Slew bound.** Generate random `(current, target, elapsed_secs, emergency)` tuples; assert `|apply(current, target, elapsed, false)| <= normal_rate * elapsed + 1`.
- **Floor clamp.** For any valid config and any sensor readings, `step().commands[g] >= group.floor`.
- **Emergency output.** For any state where `smoothed[sensor] >= ceiling_c` for all rules pointing to group `g`, after sufficient ticks `commands[g] == group.ceiling`.

### Golden replay tests

1. Record a CSV of real sensor readings from a live session (via `CsvWriter` sensor columns).
2. Feed the CSV through `ReplayHwmonSource` into `Controller::step` in a tight loop.
3. Assert the resulting `FanCommands` sequence is byte-for-byte identical to a checked-in golden file.
4. When the controller algorithm changes, update the golden file via `cargo test -- --test-output golden-update` and review the diff as part of code review.
