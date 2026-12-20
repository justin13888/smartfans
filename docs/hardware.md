# Supported hardware

smartfans uses what Linux drivers offer under `/sys/class/hwmon`. It has no
drivers of its own. `smartfansctl sensors` lists what your machine has.

| Mark | Meaning |
|---|---|
| **Real** | Run on real hardware |
| **Simulated** | Tested against imitated files only |
| **Expected** | Follows the kernel's interface, but nobody has tried |
| **No** | Does not work |

## Fan controllers

**None has driven a real fan yet.** The
[acceptance checklist](https://github.com/justin13888/smartfans/issues/15) is
what earns the first mark.

| Chip | Driver | State | Notes |
|---|---|---|---|
| Nuvoton NCT6775 to NCT6799 | `nct6775` | Simulated | Most ASUS, ASRock and older boards. [Guide](guide/nct6775.md) |
| Nuvoton NCT6687 on MSI | `nct6683` | Expected from Linux 7.5 | Fan speeds only before that. [Guide](guide/nct6687.md) |
| The same | `nct6687`, not in the kernel | Simulated | Needs building for every kernel. Same guide |
| ITE IT87xx | `it87` | Expected | Many Gigabyte boards; newer chips need a driver from outside the kernel |
| AMD graphics cards | `amdgpu` | No | Leave these fans to the card. Its temperatures can steer case fans |
| USB fan hubs and power supplies | various | Expected, if writable | Those marked `read-only` in the list cannot be controlled |

A controller needs a writable `pwmN` and `pwmN_enable` that accepts 1. To force
full speed the daemon writes the highest duty and checks it. If that fails, it
writes `pwmN_enable` 0, which not every driver accepts.

## Temperature sensors

Any `tempN_input` can steer fans. "Limit" is whether the driver reports a
critical temperature; if not, set `limit_c`.

| Part | Driver | State | Limit |
|---|---|---|---|
| AMD CPU | `k10temp` | Real | No |
| Intel CPU | `coretemp` | Expected | Usually |
| AMD graphics card | `amdgpu` | Real | Yes; not for integrated graphics |
| NVMe drive | `nvme` | Real | Usually |
| DDR5 memory | `spd5118` | Real | Yes |
| SATA drive | `drivetemp` | Simulated | Usually. Read once a minute so that disks can sleep |
| Board sensors | `nct6775` and others | Expected | Rarely. Unconnected inputs show nonsense |
| Nvidia graphics card, closed driver | none | No | It has no hwmon files |

"Real" here means read for hours in observe mode on one machine.

AlmaLinux 10 builds its kernel
[without drive temperatures](https://github.com/justin13888/smartfans/issues/4).

## Setup guides

One page per driver, each with the same headings: identify, load, verify,
configure, quirks, undo.

- [Nuvoton boards, `nct6775`](guide/nct6775.md)
- [MSI boards, `nct6687`](guide/nct6687.md)

To add one, copy those headings, name the board and kernel you used, and say
which steps you ran yourself.
