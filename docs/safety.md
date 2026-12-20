# Safety

CPUs and GPUs slow down or shut off before heat harms them. Drives and voltage
regulators often do not, so they are what a failed fan controller can damage.

**Every failure ends with the fans at full speed.** Not the last duty, which may
be too low, and not the firmware's curve, which usually ignores drives.

## What happens when

| Failure | Response |
|---|---|
| A sensor reaches its hard limit | Full speed |
| A sensor cannot be read five times in a row | Full speed |
| A sensor does not change for its `stuck_after_secs`, if set | Treated as unreadable |
| The control loop is silent for five seconds | Full speed |
| Writes keep failing, or something else keeps changing the fans | Full speed |
| The daemon crashes or is killed | systemd runs `smartfansd failsafe`: full speed, then restart |
| The daemon hangs | The watchdog kills it, then as above |
| It cannot start, for example on a bad configuration | Full speed; systemd keeps retrying |
| A reload is invalid | Rejected; the old configuration stays |
| A fan's tachometer cannot be read five times in a row | Warning only |
| A fan stalls or does not speed up | Warning only; the other fans still follow the heat |
| The disk fills up | Logging stops; control continues |
| **A clean stop** | The firmware gets its original settings back |

## Full speed is latched

Once the daemon forces full speed, it stays there until a restart. A fault that
comes and goes is still a fault, and a loud machine gets looked at. The latch is
inside the actuator, so no other part of the daemon can write a lower duty after
it.

To recover, read `journalctl -u smartfansd`, fix the cause, and run
`systemctl restart smartfansd`.

## Nothing fails quietly

Every problem is reported in four places, each with its reason and what to do:
`smartfansctl status`, the journal, `systemctl status smartfansd` and the
metrics. It stays there until it is over. Starts, stops, problems and their ends
are also kept in `/var/lib/smartfans/events.jsonl`.

Nobody sees those four without looking. On a desktop, turn on notifications with
`systemctl --user enable --now smartfans-notify`. They are off until you do.

## What it cannot protect against

- **A kernel hang or power fault.** Nothing in user space runs.
- **A fan that is unplugged or broken.** It is reported if it has a tachometer.
- **Heat nothing measures.** Only sensors that a fan group cools are watched.
- **A floor below what the fan needs to turn.** Configured floors under 20 of
  255 are refused, but many fans need more.
- **Running without the unit.** The crash and hang protection comes from
  systemd.

## Choosing limits

A sensor's limit is the critical temperature its driver reports. Where there is
none, as for AMD CPUs, the daemon refuses to start until you set `limit_c`;
`smartfansd check-config --hardware` tells you which need it.

The default floor suits most fans. To try a lower one, set it and watch the fan
speed in the TUI while the machine is idle. If any fan stops, go back up. Only
fans with a `tach_channel` are watched for this afterwards.
