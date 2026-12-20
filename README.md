# smartfans

[![HAI Scale: M2 — Mixed, even split](https://haiscale.amolven.com/badge/M2.svg)](https://haiscale.amolven.com/M2/)
[![CI](https://github.com/justin13888/smartfans/actions/workflows/ci.yml/badge.svg)](https://github.com/justin13888/smartfans/actions/workflows/ci.yml)

Motherboards keep a computer cool by changing fan speed all the time, and the
changing is what you hear. smartfans is a Linux daemon that keeps the fans slow
and steady, and moves them only when a temperature really calls for it.

![The smartfans TUI: graphs of two fan groups speeding up as three temperatures rise](docs/monitor.svg)

- **Any sensor can drive any fan.** Let the drives steer the fans in front of
  them, not the CPU.
- **It fails loud.** If the daemon crashes, hangs or loses a sensor, the fans go
  to [full speed](docs/safety.md).
- **You can watch first.** Observe mode shows what it would do without touching
  a fan.
- **Nothing to install with it.** The binaries are static and use no
  libraries from your system.

> [!WARNING]
> smartfans is tested against simulated hardware and has not yet driven a real
> fan. Stay near the machine the first time, and follow the
> [acceptance checklist](https://github.com/justin13888/smartfans/issues/15).

## Install

You need x86-64 Linux with systemd 254 or newer, such as Fedora or AlmaLinux 10.
Download the RPM from the
[latest release](https://github.com/justin13888/smartfans/releases/latest). It
is not GPG-signed; check where it was built instead:

```sh
gh attestation verify smartfans-*.rpm --repo justin13888/smartfans
```

Then install it:

```sh
sudo dnf install --nogpgcheck ./smartfans-*.rpm   # Fedora, AlmaLinux
sudo rpm-ostree install ./smartfans-*.rpm         # Silverblue, then reboot
```

Nothing runs until you enable it.

## Set up

Most boards need a driver before Linux can control their fans. [Supported
hardware](docs/hardware.md) says which, with setup guides. Then find the names of
your sensors and fans:

```sh
smartfansctl sensors
```

Copy the [example configuration](dist/config.example.toml) and say which fans
cool which parts. The rest has defaults. Then check it against the machine:

```sh
sudo install -Dm644 /usr/share/smartfans/config.example.toml /etc/smartfans/config.toml
sudoedit /etc/smartfans/config.toml
smartfansd check-config --hardware
```

See what it would do. This needs no root and changes nothing:

```sh
run="$XDG_RUNTIME_DIR/smartfans"
smartfansd --observe --run-dir "$run" --socket "$run/sock"
smartfans-tui                                     # in a second terminal
```

When you like what you see, hand over the fans:

```sh
sudo systemctl enable --now smartfansd
sudo usermod -aG smartfans "$USER"                # log in again to use the clients
```

Stopping the service gives the fans back to the firmware.

On a desktop, turn on notifications too, so that you hear about a failed fan or
sensor without looking:

```sh
systemctl --user enable --now smartfans-notify
```

## Use

```sh
smartfans-tui                                     # live view
smartfansctl status                               # the same, once; fails if something is wrong
smartfansctl watch                                # every event as it happens
smartfansctl override front_intake 60             # hold 60% for an hour
smartfansctl override front_intake --cancel
smartfansctl reload                               # after editing the configuration
smartfansctl tuning                               # whether the settings suit the machine
smartfansctl calibrate                            # measure which fans cool what
```

## More

- [How it works](docs/architecture.md), including metrics
- [Tuning](docs/tuning.md): is it tuned, and what is automatic
- [Supported hardware](docs/hardware.md) and setup guides
- [What happens when something fails](docs/safety.md)
- [How clients and the daemon talk](docs/protocol.md)

To work on it, install [mise](https://mise.jdx.dev), then run `mise run setup`
and `mise run ci`.

Licensed under [AGPL-3.0](LICENSE).
