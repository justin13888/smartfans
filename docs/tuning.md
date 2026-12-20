# Tuning

The fans should be as slow and as steady as the parts allow. You say which fans
cool which parts, because only you can see the inside of the case. The daemon
measures the rest, and tells you when a setting does not suit the machine.

## What exists

| | State |
|---|---|
| A fixed curve per sensor, with averaging, slew limits and dwell | Drives the fans |
| Signals and a verdict for each fan group | Works, changes nothing by itself |
| Calibration: how much each group cools each sensor | Works, when you start it |
| Self-tuner: a PI controller per group | Shadow only. It cannot reach a fan |
| Self-tuner driving the fans | [Planned](https://github.com/justin13888/smartfans/issues/12) |
| Choosing the quietest mix of groups for a sensor | [Planned](https://github.com/justin13888/smartfans/issues/13) |

So the fans are **not** under PID control today.

## What you provide

```toml
[sensors]
cpu  = { id = "k10temp:Tctl", limit_c = 95 }   # its driver reports no limit
vram = "amdgpu:mem"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["vram", { sensor = "cpu", weight = 0.5 }]
```

`cools` is the dependency graph. List a part if the group's air reaches it; give
it a `weight` under 1 if the group only helps. Everything else has a default. A
group follows whichever of its parts needs the most air.

Nothing assumes a kind of case. In an enclosed one a group may cool nearly
everything, and in an open one nearly nothing. Calibration shows which.

## Is it tuned?

`smartfansctl tuning`, or the Tuning view of the TUI. The daemon keeps a day of
signals, also across restarts, and shows the last hour and the last day:

- **Duty changes per hour**, and how many **changed direction**. The second is
  what you hear.
- **Average duty**, and the share of time at the floor and at the ceiling.
- **Which sensor** the group followed.
- For each sensor, its **highest temperature** and the time past its ceiling.

The verdict goes by the day. The first that applies wins:

| Verdict | When | What it suggests |
|---|---|---|
| Not enough data yet | Under 60 minutes | Wait |
| Not enough airflow | A part is past its ceiling over 1 % of the time | Raise the group's `ceiling`. If it is at its maximum, no setting helps: clean it or add fans |
| Restless | Over 12 changes of direction an hour | Double `average_secs` of the sensor it follows, then raise `dwell_secs` |
| Only observing | Observe mode | Nothing: the temperatures are the firmware's doing |
| Could be quieter | Off the floor over 20 % of the time, yet the part it follows stays 8 °C under its ceiling | Raise that part's `target_c` by 5 |
| Well tuned | None of these | Nothing |

Change one setting, then give it a day. The thresholds are judgement, not
measurement: 12 an hour is six loads that come and go.

## Calibration

```sh
smartfansctl calibrate          # every group, 15 minutes each
smartfansctl calibrate front    # one group
smartfansctl tuning             # the result
```

Each group runs slow, fast and slow again while the others hold still. Comparing
the fast part with the average of the two slow ones cancels a load that drifts.
Keep the machine under a steady load: an idle one has little heat to carry away.

The result is how many degrees cooler each sensor gets, and how uncertain that
is. **No measurable effect** is a useful answer: that group spins for nothing.
The daemon then suggests what to add to `cools` or remove from it.

Any sensor that reaches its ceiling ends the calibration and gets the normal
control back.

Watching alone cannot replace this. Fans speed up *because* something is hot, so
in ordinary data, faster fans go with higher temperatures.

## The self-tuner

It holds each part midway between its target and its ceiling with as little fan
as it can, and takes its gains from the calibration. It is compared with the
curves in the Tuning view, where its temperatures are predictions.

- **Fast up, slow down.** Falling is four times slower than rising.
- **It stops when close.** Within 1.5 °C it leaves the fans alone. Chasing the
  last degree would move them for ever.
- **It calms itself.** More than 12 changes of direction in an hour halve its
  gains. Six calm hours raise them again.
- **It ignores fans that do not help.** Speeding those up is only noise.
- **No D term.** A CPU jumps 20 °C in a second, and D would amplify that.

It stays in shadow until its predictions have been checked on real hardware. On
the simulated PC it moved the fans a quarter as often as the curves, with parts
up to 4 °C warmer. That is a simulation, and says little about yours.
