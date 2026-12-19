//! `smartfans` — a Linux fan-control daemon library.
//!
//! The daemon's goal is *acoustic*, not thermal: the motherboard already keeps
//! the system safe, but it does so by ramping fans constantly, and a
//! fluctuating noise floor is far more annoying than a steady one. `smartfans`
//! drives chassis fans to be "thermally adequate, acoustically boring" — wide
//! hysteresis, slow slew rates, and long dwell times, with hard ceilings as a
//! backstop.
//!
//! # Structure
//!
//! The crate is split into independently testable subsystems, each behind a
//! trait so the layers above can be exercised with mock implementations and no
//! real hardware:
//!
//! - [`types`] — shared primitive newtypes ([`Celsius`], [`DutyCycle`], …).
//! - [`testkit`] — fake `hwmon` sysfs trees and fixtures for hardware-free
//!   testing and manual debugging.
//!
//! Further subsystems (sensor, actuator, control, config, telemetry, ipc,
//! safety, daemon, tui) are added as the implementation progresses.

/// Package version and the git revision it was built from.
pub const VERSION: &str = env!("SMARTFANS_VERSION");

pub mod actuator;
pub mod config;
pub mod control;
pub mod daemon;
pub mod hwmon;
pub mod ipc;
pub mod safety;
pub mod sensor;
pub mod telemetry;
pub mod testkit;
pub mod tui;
pub mod types;

pub use actuator::{
    Actuator, ActuatorError, ActuatorEvent, MockActuator, RealHwmonActuator, RecordingActuator,
};
pub use config::{
    ChannelSpec, Config, ConfigError, DaemonConfig, FanGroupConfig, RuleConfig, SecondaryGroup,
    TachChannel,
};
pub use control::{
    Controller, ControllerState, DwellLock, HysteresisFilter, PiecewisePoint, ResponseCurve,
    SlewLimiter,
};
pub use ipc::{
    CharacterizationSnapshot, CharacterizationStatusReport, DaemonState, IpcClient, IpcError,
    IpcServer, Request, Response, SafetyStatus, SensorSnapshot,
};
pub use safety::{
    Clock, Escalation, FakeClock, Heartbeat, SafetyConfig, SafetyError, SafetyMonitor, SystemClock,
    WatchdogHandle,
};
pub use sensor::{
    MockHwmonSource, RealHwmonSource, ReplayHwmonSource, SensorDescriptor, SensorError,
    SensorSource,
};
pub use telemetry::{CsvWriter, RingBuffer, TelemetryError, TelemetryFrame};
pub use types::{
    Celsius, DutyCycle, FanCommands, GroupId, PwmChannel, Rpm, SensorId, SensorReading,
    SensorReadings, unix_millis_now,
};
