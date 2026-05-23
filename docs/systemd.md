# systemd Integration

This document explains every directive in `dist/smartfansd.service`, the
rationale for the sandboxing block, and how to run the daemon outside
systemd for development. The installed unit lives at
`/etc/systemd/system/smartfansd.service`.

For installation steps, see [`setup.md`](setup.md). For the daemon's
lifecycle and supervisor model, see [`architecture.md`](architecture.md).

---

## 1. Unit file structure

```ini
[Unit]
Description=smartfans fan-control daemon
Documentation=https://github.com/justin13888/smartfans
After=multi-user.target
StartLimitIntervalSec=300
StartLimitBurst=5

[Service]
Type=notify
ExecStart=/usr/local/bin/smartfansd --config /etc/smartfans/config.toml
User=root
Restart=on-failure
RestartSec=5
WatchdogSec=15
RuntimeDirectory=fanctld
RuntimeDirectoryMode=0750
StateDirectory=smartfans
StateDirectoryMode=0750
# Hardening (see §3)
# …

[Install]
WantedBy=multi-user.target
```

| Directive | Why |
|---|---|
| `Type=notify` | The daemon calls `sd_notify(READY=1)` after the first control tick so systemd knows when fans are actually under management. |
| `WatchdogSec=15` | Daemon pings `sd_notify(WATCHDOG=1)` every control tick (~1 Hz). If the loop is wedged for 15 s systemd kills the process — the kernel then releases the PWM owner exclusivity and the failsafe persists across the restart via `/run/fanctld/pwm_originals.json`. |
| `Restart=on-failure` + `RestartSec=5` | Crashes get restarted after a short pause. |
| `StartLimitIntervalSec=300` + `StartLimitBurst=5` | Caps the outer restart loop at 5 starts per 5 min so a wedged config or hardware problem can't beat us to death. |
| `RuntimeDirectory=fanctld` (mode `0750`) | systemd creates `/run/fanctld` for the singleton lock, PWM-originals file, and Unix socket — without it the daemon would need to create the directory itself. |
| `StateDirectory=smartfans` (mode `0750`) | systemd creates `/var/lib/smartfans` so characterization runs can write their CSVs without extra setup. |
| `User=root` | The daemon must write `/sys/class/hwmon/*/pwmN`. File ownership, not a capability bit, gates that write — see §3 on `CapabilityBoundingSet`. |

---

## 2. Readiness, watchdog, and the supervisor model

There are three nested layers of failure recovery:

1. **Inner: the control-loop restart supervisor** (Rust, in `smartfansd`).
   If `run_control_loop` returns an error, the supervisor calls
   `actuator.release_all()` and re-enters the loop with exponential
   backoff. After `config.daemon.max_consecutive_failures` it gives up
   and exits non-zero. See [`architecture.md`](architecture.md) §1.
2. **Middle: the systemd watchdog**. Each control tick sends
   `WATCHDOG=1`. If 15 s pass without one, systemd kills the daemon and
   triggers `Restart=on-failure`.
3. **Outer: `StartLimitBurst`**. After 5 restart attempts in 5 minutes,
   systemd stops trying; the unit enters `failed` state. The PWM-originals
   file persists in `/run/fanctld/` so the next manual start (or boot)
   still releases the channels correctly.

The kernel itself is the *final* backstop: when the daemon exits for any
reason, anything it left in `pwmN_enable=1` (manual) reverts to whatever
its `pwmN_enable` is when re-read. Our convention is to *write* the
original enable value back during shutdown, which works for the clean
path; if the daemon dies before that write, the next systemd start
reads the originals file and re-asserts the right value.

---

## 3. Hardening directive set

These directives belong in `[Service]`. Every one is justified — and
**one popular hardening directive is intentionally absent**. See §4 for
the trap.

```ini
# Hardening
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
# ProtectKernelTunables=NO — see §4. Would break /sys/class/hwmon writes.
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
ProtectProc=invisible
ProcSubset=pid
RestrictNamespaces=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
RestrictAddressFamilies=AF_UNIX
IPAddressDeny=any
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallFilter=~@privileged @resources @mount @reboot @swap @raw-io @cpu-emulation @debug @clock @module
CapabilityBoundingSet=
AmbientCapabilities=
UMask=0077
ReadWritePaths=/sys/class/hwmon /run/fanctld /var/lib/smartfans /var/log/smartfans
ReadOnlyPaths=/etc/smartfans
RemoveIPC=yes
KeyringMode=private
OOMScoreAdjust=-500
```

| Group | Why it's compatible with the daemon |
|---|---|
| `NoNewPrivileges`, `LockPersonality`, `RestrictRealtime`, `RestrictSUIDSGID`, `MemoryDenyWriteExecute` | Plain ahead-of-time-compiled Rust binary. No `execve`, no JIT, no setuid. All free wins. |
| `ProtectSystem=strict` + `ReadWritePaths=/sys/class/hwmon /run/fanctld /var/lib/smartfans /var/log/smartfans` | Makes the entire filesystem read-only except the four specific paths the daemon needs. The `/sys/class/hwmon` entry is critical — that's where PWM writes go. |
| `ReadOnlyPaths=/etc/smartfans` | Documents the read-only intent on the config dir; redundant under `ProtectSystem=strict` but explicit. |
| `ProtectHome`, `PrivateTmp` | Daemon never touches `/home`, `/root`, or `/tmp`. |
| `ProtectKernelModules`, `ProtectKernelLogs`, `ProtectControlGroups`, `ProtectClock`, `ProtectHostname` | Daemon does not load modules, read kmsg, write cgroups, set time, or set hostname. |
| `ProtectProc=invisible`, `ProcSubset=pid` | Daemon only needs its own `/proc` entries; hide the rest. |
| `RestrictNamespaces` | Daemon does not create namespaces. |
| `RestrictAddressFamilies=AF_UNIX` | The IPC socket and `sd_notify`'s `NOTIFY_SOCKET` are both `AF_UNIX`. The daemon has no `AF_INET`/`AF_INET6`/`AF_NETLINK` need at all. |
| `IPAddressDeny=any` | Belt over the suspenders — even if a future dependency tried to open a TCP socket, BPF blocks it. |
| `SystemCallArchitectures=native` | Block 32-bit syscall ABI on 64-bit kernels. |
| `SystemCallFilter=@system-service` then `~@privileged @resources @mount @reboot @swap @raw-io @cpu-emulation @debug @clock @module` | systemd's curated baseline for ordinary daemons (file I/O, AF_UNIX, futex, mmap, …) minus the dangerous tails. |
| `CapabilityBoundingSet=` + `AmbientCapabilities=` | Both empty. The daemon needs file-ownership write access to `/sys/class/hwmon/*/pwmN`, not any specific capability bit. Dropping every capability narrows the blast radius if a privilege-escalation bug ever appeared. |
| `UMask=0077` | Characterization CSVs and the originals file end up root-only. The Unix socket is chmodded explicitly in code to `0660`. |
| `RemoveIPC=yes`, `KeyringMode=private` | Daemon uses no SysV/POSIX IPC and no keyring; cleanup and isolation. |
| `OOMScoreAdjust=-500` | This daemon failing under memory pressure is a thermal risk; bias the OOM killer away from it. Not strictly hardening, but lives in the same block. |

**Verify the result:** `systemd-analyze security smartfansd.service`
should report an exposure level around **1.5–2.5** ("OK"). The remaining
exposure is intrinsic — runs as root with write access to `/sys` — and
cannot be removed without breaking the daemon.

---

## 4. The `ProtectKernelTunables` trap

`ProtectKernelTunables=yes` is the standard hardening directive that
makes `/sys`, `/proc/sys`, `/proc/sysrq-trigger`, `/proc/latency_stats`,
`/proc/acpi`, `/proc/timer_stats`, `/proc/fs`, and `/proc/irq`
**read-only** for the unit. It is correct for almost every daemon —
**but it breaks `smartfans`.** `/sys/class/hwmon/*/pwmN` lives directly
under `/sys` and the kernel treats it as a tunable. Enabling
`ProtectKernelTunables` causes silent `EROFS` errors on PWM writes and
the daemon's control loop falls over the moment it tries to set a duty.

A comment in `dist/smartfansd.service` marks this so a future contributor
doesn't "fix" the omission.

If you discover a kernel version where PWM writes are still permitted
under `ProtectKernelTunables`, please open an issue with the kernel
version — there are intermittent reports that newer hwmon classes
operate differently, but as of writing the safe default is **off**.

---

## 5. Customising paths

If you change `telemetry.csv_path` in `config.toml` away from the
default `/var/lib/smartfans/telemetry.csv`, the new path must be inside
the unit's `ReadWritePaths`. Add it to the unit and `systemctl
daemon-reload`:

```ini
ReadWritePaths=/sys/class/hwmon /run/fanctld /var/lib/smartfans /var/log/smartfans /srv/fanlogs
```

Same applies to user-specified `csv_path` arguments to
`smartfansctl characterize`.

---

## 6. Troubleshooting

| Symptom | Likely cause |
|---|---|
| `systemctl status` shows `code=exited, status=1` immediately on start | Singleton lock at `/run/fanctld/lock` is held — usually another `smartfansd` is running, or the previous run died without removing the lock (`flock(2)` cleans up on process exit, so this is rare). |
| `journalctl -u smartfansd` shows `Permission denied` writing `pwm…` | `ProtectKernelTunables=yes` somehow got into the unit, or the daemon was started as non-root, or you're running an unprivileged build by mistake. |
| Daemon repeatedly restarts then enters `failed` | Hit `StartLimitBurst`. Inspect `journalctl -u smartfansd -p err` for the panicking ticks — usually a misconfigured `SensorId` or a fan that won't accept manual mode. |
| Watchdog kills the daemon mid-tick | A blocking I/O call took >15 s. Almost always a sysfs read on a sensor whose chip stalled. The daemon should restart and the safety subsystem's escalation handles the affected fans. |
| `smartfansctl` returns "no such file or directory" on the socket | Daemon isn't running, or `RuntimeDirectory=fanctld` is missing from the unit and `/run/fanctld` was never created. |
| `smartfansctl` returns "permission denied" on the socket | User isn't in the `fanctl` group, or the socket was created with the wrong mode. Log out and back in after `usermod -aG fanctl`. |

---

## 7. Running without systemd (development)

The daemon works fine outside systemd — `sd_notify` is a no-op when
`NOTIFY_SOCKET` is unset, so `Type=notify` requires no special handling
in code.

```bash
sudo mkdir -p /run/fanctld
sudo /usr/local/bin/smartfansd \
    --config dev/config.toml \
    --hwmon-root /tmp/fake-hwmon \
    --run-dir /run/fanctld \
    --log-level debug
```

For a fully hardware-free development loop, point `--hwmon-root` at a
directory created by the test helper in `src/testkit/sysfs.rs` — every
write is observable and there's no risk of touching real fans.
