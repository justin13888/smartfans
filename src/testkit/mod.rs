//! Test and debugging utilities, compiled into the library unconditionally.
//!
//! - [`FakeSysfs`] builds fake `hwmon` sysfs trees so the real sensor and
//!   actuator implementations can run with no hardware.
//! - [`FakeDaemon`] serves canned IPC responses so client and TUI code can be
//!   exercised without a running daemon.

mod fake_daemon;
mod sysfs;

pub use fake_daemon::FakeDaemon;
pub use sysfs::{FakeChip, FakeSysfs};
