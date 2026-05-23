# Tuning for Quiet, Stable Operation

The motherboard's stock fan control is loud not because the fans are
loud, but because it reacts to short temperature spikes and changes RPM
in audible increments. A fluctuating noise floor is far more annoying
than a steady one, even when the steady one is slightly higher. This
guide explains the four levers `smartfans` exposes and how to pick
values that produce *boring, even, quiet* fans under real workloads.

For the empirical step of finding your floors and targets, see
[`characterization.md`](characterization.md).

---

## 1. Targets, not setpoints

Pick a **target temperature** for each sensor that is well below the
throttle point. The fan group sits at its `floor` whenever the sensor
is below `target`, ramps along the chosen curve between `target` and
`ceiling`, and hits the group's `ceiling` PWM when the sensor reaches
`ceiling_c`. Most of the time under typical workloads every sensor is
below its target and every fan sits quietly at floor.

Recommended starting targets:

| Sensor | Target | Ceiling | Throttle (for reference) |
|---|---|---|---|
| AMD GPU junction (`amdgpu:junction`) | **75 °C** | 90 °C | 110 °C |
| AMD CPU `Tctl` (`k10temp:Tctl`) | **80 °C** | 90 °C | 95 °C |
| NVMe composite (`nvme:Composite`) | **65 °C** | 75 °C | ~80 °C (per drive) |
| Motherboard VRM (varies) | **70 °C** | 85 °C | ~110 °C |

These are *control* targets, not user-visible numbers. A CPU sitting at
78 °C under load lives the same number of years and runs the same boost
clocks as one sitting at 65 °C. Quietness and longevity are not in
tension at the temperatures you'll actually be running at; they're in
tension only with peak-boost behaviour, and the gain from peak boost is
single-digit percent.

If you find your steady-state sensor values bumping up against `target`
all the time, your `floor` is too low — *raise the floor*, don't lower
the target. Lowering targets makes the fans react sooner and louder
without buying you any meaningful headroom.

---

## 2. Wide hysteresis and long dwell

The two main causes of noise-floor fluctuation are:

- Small temperature wobbles (±0.5 °C noise) causing constant tiny duty
  changes.
- Brief load spikes (a single compile job, a video keyframe) causing a
  fan to ramp up and back down within seconds.

The two filters that kill these are:

| Filter | Knob | Recommended |
|---|---|---|
| Hysteresis (input deadband) | `hysteresis_c` per rule | **1.5–2.5 °C**. Smaller and you still chase small temperature wobbles; larger and your slow-temperature responses lag. |
| Minimum dwell (output lock) | `dwell_secs` per fan group | **30 s**. A duty change locks the group for 30 s; below that, the controller carries the previous command. Lock is bypassed in emergency mode. |

Together these guarantee that, in normal operation, a fan changes RPM
**at most once per 30 s** and only when the smoothed temperature has
moved by more than `hysteresis_c`. The cost is responsiveness — the
system reacts slowly to load changes — but with a sensible `target` and
the slew limit below, you almost never *need* fast reactions.

---

## 3. Slow slew for ramps, fast slew for emergencies

The slew-rate limiter caps the per-second change in duty. There are two
rates per fan group:

| Rate | Knob | Recommended |
|---|---|---|
| Normal | `slew_normal_per_sec` (PWM units) | **1.0–2.0**. A ramp from 30% (PWM 76) to 60% (PWM 153) takes 40–80 s — essentially imperceptible. |
| Emergency | `slew_emergency_per_sec` | **255.0** (uncapped). Any sensor above its `ceiling_c` switches the group to emergency mode, the dwell lock is bypassed, and the duty races to the group's `ceiling`. |

The emergency rate is rarely engaged. When it is, you *want* it to be
loud — that's the signal that something unusual happened and the fans
are doing their job. A slowly creeping ramp into emergency is more
alarming than an immediate snap; the snap also resolves the thermal
event sooner.

---

## 4. Higher steady temperatures for quieter operation

This is a value judgment, not a recommendation, but the math is one-sided:

- Every °C below the silicon's throttle point, you're spending fan
  noise to buy nothing measurable. Modern CPU/GPU lifetime models care
  about *peak* and *cycling*, not *steady* temperature.
- The Ryzen boost algorithm cares only that `Tctl < ~92 °C` (for
  AM5/Zen 4); below that it boosts to the same clock regardless. The
  AMD GPU junction algorithm is the same story.

So: if you discover you can drop a fan group's `floor` by 10 PWM points
and your steady-state temperature rises 3 °C but is still 10 °C below
throttle, **drop the floor**. You lose nothing and the system gets
quieter.

The corollary: `ceiling_c` on each rule should be a number where you
genuinely don't mind the fans hitting max. Don't set the ceiling at the
throttle point — set it 5–10 °C below, so a sustained spike to ceiling
gives the silicon some margin.

---

## 5. The characterize-once-and-forget workflow

Putting it all together:

1. Boot, install, and start the daemon with a permissive starting
   config (low floors, moderate targets, generous ceilings).
2. Run [`smartfansctl characterize`](characterization.md) for each fan
   group, under your normal workload, for 20–30 minutes total. Save the
   CSV.
3. Plot steady-state temperature vs duty (gnuplot or pandas — see
   [`characterization.md`](characterization.md) §4). For each
   `(group, sensor)` pair, find the lowest duty where the steady-state
   temperature is comfortably below your chosen target.
4. Wire the resulting floors, targets, and ceilings into
   `/etc/smartfans/config.toml`. Set `hysteresis_c = 2.0` and
   `dwell_secs = 30` on every rule unless you have a reason not to.
5. `systemctl reload smartfansd`. Watch the TUI Monitor and Debug tabs
   for a day. Adjust at most one knob at a time.
6. **Stop.** The system is now boring. Resist the urge to tune further
   unless you swap hardware. Boredom is the goal.

If you ever feel the urge to add machine learning, PID auto-tuning, or a
"smart" mode that learns your habits — re-read [`control.md`](control.md)
§"Why the manual approach is sound". The system works because it's
monotone and stupid, not in spite of it.
