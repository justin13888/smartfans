# smartfans

[![HAI Scale: M2 — Mixed, even split](https://haiscale.amolven.com/badge/M2.svg)](https://haiscale.amolven.com/M2/)
[![CI](https://github.com/justin13888/smartfans/actions/workflows/ci.yml/badge.svg)](https://github.com/justin13888/smartfans/actions/workflows/ci.yml)

Motherboards keep a computer cool by changing fan speed all the time, and the
changing is what you hear. smartfans is a Linux daemon that keeps the fans slow
and steady, and moves them only when a temperature really calls for it.

![The smartfans monitor, showing four temperatures rising and three fan groups responding](docs/monitor.svg)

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

Find the names of your sensors and fans:

```sh
smartfansctl sensors
```

Copy the [example configuration](dist/config.example.toml), put those names in
it, and check it against the machine:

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
```

## Drive temperatures

smartfans reads what the kernel puts in hwmon. Fedora includes drives there;
load `drivetemp` for SATA ones. AlmaLinux 10 builds its kernel without drive
temperatures, so there the drives
[cannot steer the fans yet](https://github.com/justin13888/smartfans/issues/4).

## More

- [How it works](docs/architecture.md), including metrics and Nuvoton boards
- [What happens when something fails](docs/safety.md)
- [How clients and the daemon talk](docs/protocol.md)

To work on it, install [mise](https://mise.jdx.dev), then run `mise run setup`
and `mise run ci`.

Licensed under [AGPL-3.0](LICENSE).
