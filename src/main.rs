//! `smartfansd` — the smartfans fan-control daemon.
//!
//! The full daemon — startup sequence, control-loop supervisor, signal
//! handling, and systemd integration — is implemented in a later milestone.
//! This placeholder keeps the `smartfansd` binary target buildable while the
//! library subsystems are developed.

fn main() {
    eprintln!("smartfansd: the daemon is not yet wired up in this build");
    std::process::exit(1);
}
