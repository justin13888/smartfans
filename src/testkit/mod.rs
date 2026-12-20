//! Test and debugging utilities, compiled into the library unconditionally.
//!
//! - [`FakeSysfs`] builds fake `hwmon` sysfs trees so the real sensor and
//!   actuator implementations can run with no hardware.
//! - [`Nct6687`] mimics a driver whose quirks plain files cannot show.
//! - [`SimulatedPc`] runs the real control loop on parts that warm up and fans that
//!   cool them, with trouble on request.
//! - [`FakeDaemon`] serves canned IPC responses so client and TUI code can be
//!   exercised without a running daemon.

mod fake_daemon;
mod nct6687;
mod sample;
mod simulation;
mod sysfs;

pub use fake_daemon::FakeDaemon;
pub use nct6687::Nct6687;
pub use sample::sample_state;
pub use simulation::{Scenario, SimulatedPc};
pub use sysfs::{FakeChip, FakeSysfs};
