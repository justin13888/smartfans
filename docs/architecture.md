# Architecture

smartfans is one privileged daemon and two clients. Only the daemon touches
hardware.

```
smartfansctl ─┐                        ┌─ sensors (read)
              ├─ socket ─ smartfansd ──┤
smartfans-tui ┘                        └─ PWM channels (write)
```

## The daemon

**The control loop** runs once a second. It reads the configured sensors, works
out a duty for each fan group, and writes it. The calculation is a pure
function, so it is tested without hardware.

**The safety monitor** runs on its own thread. It judges the control loop from
the outside and can force full speed without its help. See [safety](safety.md).

**The actuator** is the only code that writes a PWM file. Observe mode swaps it
for one that has no way to write.

## From temperature to duty

1. Each sensor is averaged over 30 seconds, and changes smaller than its
   hysteresis are ignored.
2. Below its target, 25 °C under its limit, a sensor asks for the floor. From
   there to its ceiling, 8 °C under the limit, it asks for proportionally more.
3. A group takes the highest duty that any sensor it cools asks for.
4. The duty moves there no faster than the slew limit, then rests for the dwell
   time. Past a sensor's ceiling, averaging and dwell are skipped and the faster
   emergency slew applies.

The steps after the curve are what make the fans quiet. People notice a fan
changing speed far more than a fan running.

## Naming hardware

`hwmon3` can be a different chip after a reboot, so smartfans never uses those
numbers. A chip goes by its driver name, such as `nct6798`. When two share a
name, each gets a suffix from the device itself: a drive's serial number or the
device's address. `smartfansctl sensors` prints the names to use.

Chips can also appear late at boot. The daemon waits for the ones in its
configuration before it takes control.

## Clients and permissions

Clients follow the daemon over a Unix socket; [Protocol](protocol.md) explains
how. Members of the `smartfans` group can read state, reload, retune and override
a group for up to a day. They cannot change the safety settings,
choose where the daemon writes files, or hold a fan low once a sensor passes its
ceiling.

## The systemd unit

The sandbox leaves the daemon with no capabilities, no network and a read-only
system. `/sys` is the exception: `ProtectKernelTunables=` would make it
read-only, and the fans with it.

## Monitoring

Set `prometheus_textfile` to export metrics through node_exporter. Four alerts
cover most trouble:

| Alert when | It means |
|---|---|
| `time() - smartfans_last_tick_timestamp_seconds > 30` | The daemon is not working |
| `smartfans_safety_level == 2` | Fans are at full speed until a restart |
| `smartfans_safety_level == 1` | A fan has stalled or ignores its duty |
| `smartfans_config_last_reload_successful == 0` | The last change was rejected |

## Nuvoton boards

Many desktop and server boards have a Nuvoton chip, which needs the `nct6775`
driver. If it loads but finds nothing, the firmware may
have reserved the chip. Some boards work through the firmware's own interface
without help; try `acpi_enforce_resources=lax` on the kernel command line only
when yours does not.

If a fan ignores its duty, its header is probably in the wrong mode. Set
`pwm_mode` to `"dc"` for 3-pin fans or `"pwm"` for 4-pin ones.
