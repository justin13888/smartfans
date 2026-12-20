# Protocol between the daemon and its clients

`smartfansctl` and `smartfans-tui` talk to `smartfansd` over a Unix socket,
`/run/smartfans/sock`. This page is about why it works the way it does. The
messages themselves are in [`src/ipc/protocol.rs`](../src/ipc/protocol.rs), and
[`tests/fixtures/ipc`](../tests/fixtures/ipc) has an example of each.

## A conversation

Every message is JSON, preceded by its length as a 4-byte big-endian integer.

```
client → hello      { protocol: 1, client: "smartfans-tui 0.1.0" }
daemon → welcome    { protocol: 1, version: "0.1.0", started_ms, config_path }

client → subscribe  { history_secs: 3600 }
daemon → snapshot   { state, health, history }
daemon → tick       { state }        after every tick
daemon → health     { health }       when a problem appears or goes away
daemon → tuning     { tuning }       once a minute
daemon → alive                       after 2 s with nothing else to say
```

Instead of subscribing, a client can send requests: `get_state`, `get_config`,
`set_config`, `reload`, `override`, `get_tuning`, `calibrate` and
`cancel_calibration`. Each gets one answer. Once a connection subscribes it only
carries updates, so a program that needs both opens two.

## What each part is for

- **The whole state every tick, not what changed.** It is a few KB, and a
  client can never get out of step. Only history is worth sending once.
- **`tick` counts up.** A gap means the client was too slow and skipped some. A
  new `started_ms` after reconnecting means the daemon restarted.
- **Health travels separately.** If a driver hangs, the control loop and its
  ticks stop, but the safety monitor runs on its own thread and what it finds
  still arrives.
- **`alive` makes silence mean something.** After 5 seconds without a message,
  a client reports that the daemon hangs.
- **A slow client cannot hold up the fans.** The loop replaces the latest state
  and moves on. Each client takes whatever is latest when it is ready.

## Versions

Both sides must speak the same protocol number. If they do not, the daemon's
answer names both versions and what to do, and hangs up. There is no negotiation:
the programs come from one package, so a mismatch only means that the daemon was
not restarted after an upgrade.

Within a version, only additions are allowed: a new field that older programs can
do without, or a new kind of update, which they ignore. Everything else raises
the number. `tests/protocol.rs` compares every message with a recording from when
the version was released, so CI fails if one changes by accident.

## Why not something else

- **Unix socket, not TCP or HTTP.** File permissions decide who gets in, and the
  daemon can run without network access.
- **JSON, not a binary format.** At a few KB a second size does not matter, and
  you can read it while debugging.
- **Not D-Bus.** It would suit the commands, but not a steady stream with
  history, and it is one more service that the fans would depend on.

## Permissions

The socket is open to root and the `smartfans` group. [How it
works](architecture.md#clients-and-permissions) lists what a client can never do.
