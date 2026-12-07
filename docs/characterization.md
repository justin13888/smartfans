# Characterization Mode

Characterization is an IPC-driven feature that drives the running daemon
to sweep one or more fan groups through a series of duty cycles, holds
each step for a configurable interval under your real workload, and logs
the resulting `(group_pwm, tach, sensor)` rows to CSV. The output is what
you use to pick the right `floor`, `target`, and `ceiling` values in
`/etc/smartfans/config.toml`.

This is a one-time exercise per build. After characterizing, you can —
and should — forget about it. See [`tuning.md`](tuning.md) for how the
characterization output feeds into the per-rule choices.

---

## 1. What it does and why

The control logic in `smartfans` is deliberately *not* a physical model.
It needs no airflow coefficients; it just needs to know, per rule, the
duty cycle below which the relevant sensor would creep above the
ceiling. Picking that floor by guesswork ends in one of two bad places:
either you set the floor too low and the loop spends its time in the
emergency-slew region (audible, fluctuating), or you set it too high
and the fans drone constantly. Characterization replaces the guesswork
with observation.

The procedure for each fan group:

1. Take exclusive control of that group's PWMs *only* — every other
   group continues its normal closed-loop control so the rest of the
   system stays safe.
2. Step through the user-supplied duty fractions
   (default `[0.20, 0.30, 0.40, 0.55, 0.70, 0.85, 1.00]`).
3. At each step, allow the slew limiter to ramp the group up (or down)
   for the first portion of the hold (the `ramp` phase), then hold for
   the configured `hold_secs` (the `hold` phase).
4. Log one CSV row **per tick** for the entire job — so you get both the
   transient response *and* the steady-state values, all from one run.
5. Abort instantly if any sensor crosses its hard-panic threshold; the
   safety subsystem still has the final word.

You run characterization while doing whatever you consider your normal
heavy workload (a kernel build, a game, a render). The output reflects
*your* actual cooling demand, not a synthetic load.

---

## 2. Running a characterization

`smartfansctl characterize` is a thin client that sends one IPC request
and prints status until the job finishes:

```bash
smartfansctl characterize \
    --groups front_intake,top_exhaust \
    --duty-steps 0.20,0.30,0.40,0.55,0.70,0.85,1.00 \
    --hold-secs 180
```

Recommended starting values:

| Flag | Recommendation |
|---|---|
| `--duty-steps` | At least 6 evenly-ish-spaced points across `[floor, ceiling]`. Avoid duties below the group's `floor` (the daemon will reject them with a clear error). |
| `--hold-secs` | 120–240. Anything shorter and the steady-state row is contaminated by ramp. Anything longer is fine, just slow. |
| `--csv` | Optional path; defaults to `/var/lib/smartfans/characterize-<ISO8601>.csv`. Custom paths must be inside `ReadWritePaths` of the unit (see [`systemd.md`](systemd.md) §5). |
| `--abort-on-sensor-c` | Optional safety override; if any sensor crosses this value the job aborts immediately. Defaults to the per-rule panic threshold from the safety config. |

`smartfansctl status` while a job is running shows the current step
index, target duty, and seconds remaining in the step. `smartfansctl
characterize cancel` (or `smartfansctl cancel-characterization`) aborts
cleanly: the groups under test return to normal closed-loop control on
the next tick.

While a job is running the daemon rejects `Reload` and `SetConfig`
requests with a clear error — characterization assumes the rules are
stable for its duration. The TUI Rules tab shows a "characterization in
progress" notice instead of the edit form.

---

## 3. CSV output format

One row per tick. The header is generated dynamically based on which
groups and sensors exist; the leading columns are fixed:

```csv
timestamp_ms,step_index,step_started_ms,target_duty_fraction,phase,
  group_front_intake_duty_fraction,group_front_intake_tach_rpm,
  group_top_exhaust_duty_fraction,group_top_exhaust_tach_rpm,
  sensor_k10temp:Tctl_celsius,sensor_k10temp:Tctl_smoothed_celsius,
  sensor_amdgpu:junction_celsius,sensor_amdgpu:junction_smoothed_celsius,
  …
```

| Column | Meaning |
|---|---|
| `timestamp_ms` | Unix epoch milliseconds. Use this for plotting time series. |
| `step_index` | Zero-based index into `--duty-steps`. |
| `step_started_ms` | Unix ms when the current step began. `timestamp_ms - step_started_ms` is "seconds into step". |
| `target_duty_fraction` | The fraction the controller is *trying* to reach in this step. |
| `phase` | `ramp` while the slew limiter is still moving the duty toward `target_duty_fraction`; `hold` once it has settled. |
| `group_<id>_duty_fraction` | The actual commanded duty, in `[0.0, 1.0]`. |
| `group_<id>_tach_rpm` | Tach reading at this tick (one fan per splitter). Missing tach renders as empty. |
| `sensor_<id>_celsius` | Raw sensor reading. |
| `sensor_<id>_smoothed_celsius` | The hysteresis-filtered value the controller acts on. |

---

## 4. Reading the CSV

Filter to `phase = hold` to get steady-state rows; that's the only data
that maps "group_pwm → sensor temp under your workload". Within each
step, take the median of the last third (or any robust central tendency)
of `sensor_<id>_celsius` — early rows in the hold may still be settling.

A throw-away gnuplot one-liner:

```bash
# Steady-state temp at each step for one sensor under one fan group:
awk -F, 'NR==1 || $5=="hold"' /var/lib/smartfans/characterize-*.csv |
    csvcut -c step_index,group_front_intake_duty_fraction,sensor_k10temp:Tctl_celsius |
    gnuplot -p -e 'set datafile separator ","; \
        plot "/dev/stdin" using 2:3 with linespoints title "Tctl vs front_intake duty"'
```

Or in Python (pandas):

```python
df = pd.read_csv("/var/lib/smartfans/characterize-2026-05-22T14:00:00.csv")
hold = df[df.phase == "hold"].groupby("step_index")
hold[["group_front_intake_duty_fraction",
      "sensor_k10temp:Tctl_celsius"]].median()
```

---

## 5. Interpreting results — picking floors and targets

For each `(group, sensor)` pair that matters:

1. Plot steady-state temperature vs duty fraction. You'll get a
   monotonically decreasing curve.
2. Identify the **lowest duty** at which the curve plateaus comfortably
   below your chosen target temperature (see [`tuning.md`](tuning.md) for
   recommended targets — junction 75 °C on GPU, `Tctl` 80 °C on CPU,
   …).
3. Add a 5–10 percentage-point margin. That's your `target` value's
   equivalent duty.
4. The `floor` for the group is the lowest duty at which the fan still
   starts reliably from a stop (the lowest step you tested where the
   tach column is non-zero). Add another 5 points of margin for boards
   that report tach inaccurately at low PWM.
5. `ceiling` is the highest duty in the curve where you still tolerate
   the noise. Often this is *not* 100% — you might cap at 80% if the
   step from 70% to 100% is loud and the temperature gain is small.

Wire those values into `[fan_group.front_intake]` and
`[[rule]]` (`target_c`, `ceiling_c`, `floor`, `ceiling`) and reload:

```bash
sudo systemctl reload smartfansd      # or: sudo kill -HUP $(pidof smartfansd)
```

---

## 6. Safety behaviour and abort conditions

The characterization job is **inside** the safety subsystem, not above
it. Concretely:

- Every tick the job checks every sensor against
  `min(rule.panic_c, --abort-on-sensor-c)`. On the first crossing it
  writes one final CSV row tagged with `phase=abort` and stops; the
  group returns to normal closed-loop control on the next tick.
- The safety monitor still sees normal heartbeats. If any sensor
  crosses a hard limit *anywhere* — including sensors not under test —
  the monitor escalates to `SafeHigh`/`Released` exactly as it would in
  normal operation. The job aborts implicitly because the safety
  override commands the groups under test back to a high preset and the
  watchdog channel signals failure.
- Each step's target duty is clamped at construction time to the
  group's `[floor, ceiling]`. Requesting a step outside that band fails
  the IPC request immediately with a clear error (no partial sweeps).
- `SIGTERM` and `CancelCharacterization` end the job cleanly; the CSV
  is flushed before the daemon returns to normal operation.
- `SetConfig`/`Reload` while a job is running are **rejected**, not
  applied. Stop the job first.

See [`safety.md`](safety.md) for the full safety subsystem model.

---

## 7. When to re-characterize

- After a hardware change (new fan, new heatsink, new GPU).
- After moving the case or significantly changing room ambient temperature.
- If `smartfansctl status` shows the controller frequently in emergency
  mode under normal load — your targets are too low for the cooling the
  current floors deliver.

You should *not* re-characterize because of seasonal temperature swings
unless they exceed ~10 °C of ambient change. The safety margin on the
target is what absorbs those.
