# Setup

How to install and run `smartfans` on a real Linux machine. The daemon writes
to `/sys/class/hwmon/*/pwmN`, so this is a one-time root setup.

For the unit-file directives and sandboxing rationale, see
[`systemd.md`](systemd.md). For the day-to-day tuning workflow once installed,
see [`tuning.md`](tuning.md).

---

## 1. Kernel and driver prerequisites

`smartfans` does not talk to hardware directly — it relies on the kernel's
`hwmon` subsystem. The following drivers cover almost every modern desktop:

| Driver | Provides | Notes |
|---|---|---|
| `nct6775` (or `nct6775-next`) | Super-I/O on most ASUS/MSI/Gigabyte boards (`nct6798d`, `nct6799d`, …) | Exposes 6–8 PWM channels and matching `fanN_input` tachs. |
| `k10temp` | AMD CPU package and per-CCD temperatures | `Tctl` is the recommended control input on Ryzen 7000/9000. |
| `amdgpu` | AMD GPU edge/junction/memory temperatures and the GPU fan | **Control on junction**, not edge. The driver's own fan curve is fine — leave GPU `pwm1` to the driver. |
| `nvme` | NVMe SSD composite temperature | Useful for the chassis fan closest to the M.2 slot; NVMes throttle hard above ~75 °C. |

Confirm the right drivers are loaded:

```bash
sudo modprobe nct6775
sensors-detect --auto    # accept the suggested module list
sensors                  # should print nct6798-isa-0290 (or similar)
```

**AM5 / X670 caveat.** On most AM5 boards the firmware reserves the
super-I/O's LPC I/O range and `nct6775` refuses to bind. Add
`acpi_enforce_resources=lax` to the kernel command line:

```bash
sudo sed -i 's/^GRUB_CMDLINE_LINUX="/&acpi_enforce_resources=lax /' /etc/default/grub
sudo grub-mkconfig -o /boot/grub/grub.cfg   # or grub2-mkconfig on Fedora
sudo reboot
```

After reboot, `sensors` should now list `nct6xxx-isa-0290`. If it still
doesn't appear, your board's super-I/O may be a different family — check
`dmesg | grep nct67` and the [lm-sensors hardware
database](https://www.linux.org.uk/~lm-sensors/devices.html).

---

## 2. Identifying your fans

Before writing config you need to know which `pwmN` drives which physical
fan. The reliable method is to toggle each channel and watch the case.

Confirm the daemon is **not** running, then with `pwmN_enable=1` (manual)
sweep one channel from 100% to 30% and back, listening or watching:

```bash
echo 1   | sudo tee /sys/class/hwmon/hwmon3/pwm1_enable
echo 255 | sudo tee /sys/class/hwmon/hwmon3/pwm1
sleep 3
echo 80  | sudo tee /sys/class/hwmon/hwmon3/pwm1
sleep 3
echo 5   | sudo tee /sys/class/hwmon/hwmon3/pwm1_enable    # restore to motherboard auto
```

Repeat per channel, record the mapping. Once you know which PWM controls
which header (front intake, top exhaust, …), capture it in
`/etc/smartfans/config.toml`.

For fan **splitters**: one PWM signal drives all fans on the splitter, but
only one fan's tach reaches the sense pin. Wire the most important fan
(the one whose failure you most want to detect) to the sense pin; the
others you have to trust. See [`actuator.md`](actuator.md) for details.

---

## 3. Installation

```bash
cargo build --release

sudo install -Dm755 target/release/smartfansd    /usr/local/bin/smartfansd
sudo install -Dm755 target/release/smartfansctl  /usr/local/bin/smartfansctl
sudo install -Dm755 target/release/smartfans-tui /usr/local/bin/smartfans-tui
sudo install -Dm644 dist/smartfansd.service      /etc/systemd/system/smartfansd.service
sudo install -Dm644 dist/config.example.toml     /etc/smartfans/config.toml
```

`RuntimeDirectory=fanctld` in the unit file creates `/run/fanctld` with
`0750 root:root` at start; `StateDirectory=smartfans` creates
`/var/lib/smartfans` for characterization CSVs. You do not need to mkdir
these yourself.

---

## 4. The `fanctl` Unix group

`smartfansctl` and `smartfans-tui` talk to the daemon over a Unix socket
at `/run/fanctld/sock` (mode `0660`, owned by `root:fanctl`). Create the
group and add your user:

```bash
sudo groupadd -f fanctl
sudo usermod -aG fanctl "$USER"
# Log out and back in (or `newgrp fanctl`) for the new group to take effect.
```

Without `fanctl` membership the clients get `permission denied` on
connect.

---

## 5. First-run validation

Enable and start the daemon, then smoke-test:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now smartfansd
systemctl status smartfansd                         # Active: active (running)
journalctl -u smartfansd -n 30                      # look for "READY=1" and the first control tick

smartfansctl status                                 # sensors, groups, safety
smartfansctl status --sensors                       # raw IDs for config authoring
smartfansctl override front_intake 60               # pin front_intake to 60% briefly
sleep 5
smartfansctl override front_intake clear            # release the pin
```

For a feel for the full state machine before committing to a config, run
`smartfans-tui` and watch the Monitor and Debug tabs for a minute.

If something goes wrong, the **failsafe is unconditional**: any error
path — clean exit, panic, SIGTERM, watchdog timeout — restores every
PWM channel the daemon touched to its original `pwmN_enable` value
(usually `5`, motherboard SmartFan automatic). The kernel's BIOS-driven
fan control kicks back in immediately.

---

## 6. Uninstall

```bash
sudo systemctl disable --now smartfansd
sudo rm /etc/systemd/system/smartfansd.service
sudo rm /usr/local/bin/smartfansd /usr/local/bin/smartfansctl /usr/local/bin/smartfans-tui
sudo rm -rf /etc/smartfans /var/lib/smartfans
sudo groupdel fanctl       # optional
```

`/run/fanctld` is a tmpfs and disappears on reboot.
