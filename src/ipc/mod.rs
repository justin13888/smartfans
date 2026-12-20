//! IPC subsystem: local communication between the daemon and its clients.
//!
//! The daemon exposes a Unix-domain socket; clients (`smartfansctl`,
//! `smartfans-tui`) connect, send a [`Request`], and receive a [`Response`].
//! Messages are length-prefixed JSON frames. All hardware control stays in the
//! daemon — clients only observe and command.

mod client;
mod server;
mod transport;

pub use client::{CharacterizationStatusReport, IpcClient};
pub use server::{IpcServer, handle_request};
pub use transport::{InMemoryTransport, MAX_FRAME_SIZE, Transport, UnixTransport};

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::health::HealthReport;
use crate::telemetry::TelemetryFrame;
use crate::types::{GroupId, SensorId};

/// Errors produced by the IPC subsystem.
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    /// An underlying I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A frame's declared length exceeds [`MAX_FRAME_SIZE`].
    #[error("frame too large: {size} bytes (max {max})")]
    FrameTooLarge {
        /// The offending declared size.
        size: usize,
        /// The maximum permitted size.
        max: usize,
    },

    /// A JSON (de)serialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// The peer closed the connection.
    #[error("connection closed by peer")]
    ConnectionClosed,

    /// The daemon answered a request with an error.
    #[error("daemon returned error: {message}")]
    DaemonError {
        /// The daemon's error message.
        message: String,
    },

    /// The daemon socket does not exist.
    #[error("socket {} not found — is smartfansd running?", .path.display())]
    SocketNotFound {
        /// The socket path that was not found.
        path: PathBuf,
    },
}

/// A request a client sends to the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Return the full daemon state snapshot.
    GetState,
    /// Return the active configuration as TOML text.
    GetConfig,
    /// Replace the active configuration with the provided TOML, without changing
    /// the file. Rejected if it touches `[daemon]`, `[safety]` or
    /// `[telemetry]`, or loosens a hard limit: those take access to the file.
    SetConfig {
        /// The new configuration as TOML text.
        toml: String,
    },
    /// Reload the configuration from disk.
    Reload,
    /// Pin a fan group to a fixed duty for a limited time, or cancel an
    /// override with `duty_fraction = None`.
    Override {
        /// The fan group to override.
        group: GroupId,
        /// Duty as a fraction `[0, 1]`, or `None` to cancel.
        duty_fraction: Option<f32>,
        /// Override lifetime in seconds. `None` means an hour; a day is the most.
        timeout_secs: Option<u64>,
    },
    /// Start a characterization sweep on the listed fan groups. Other groups
    /// continue normal closed-loop control. Rejected if a job is already
    /// running or any step is outside a target group's `[floor, ceiling]`.
    StartCharacterization {
        /// Fan groups to sweep.
        groups: Vec<GroupId>,
        /// Duty fractions to step through, in `[0, 1]`. Each must lie within
        /// every target group's `[floor, ceiling]` band once expanded.
        duty_steps: Vec<f32>,
        /// Seconds to hold each step before advancing.
        hold_secs: u32,
        /// Optional per-job sensor panic temperature, °C. `None` defaults to
        /// the minimum of each rule's `hard_limit_c` (or `ceiling_c + 10`
        /// when no hard limit is configured).
        abort_on_sensor_c: Option<f32>,
    },
    /// Cancel any in-progress characterization job. Groups under test return
    /// to normal closed-loop control on the next tick.
    CancelCharacterization,
    /// Return the current characterization job's status. The status reports
    /// `running = false` when no job is in progress.
    GetCharacterizationStatus,
}

/// A response the daemon sends to a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// Successful answer to [`Request::GetState`].
    ///
    /// The snapshot is boxed because it is much larger than the other
    /// variants.
    State(Box<DaemonState>),
    /// Successful answer to [`Request::GetConfig`].
    Config {
        /// The configuration as TOML text.
        toml: String,
    },
    /// Acknowledgement for a command request.
    Ok,
    /// The request could not be fulfilled.
    Error {
        /// A human-readable error message.
        message: String,
    },
    /// A characterization job started successfully.
    CharacterizationStarted {
        /// Filesystem path the CSV rows are being written to.
        csv_path: PathBuf,
        /// Estimated total job duration, seconds.
        total_secs: u64,
    },
    /// Status of the current characterization job, or `running = false` when
    /// none is in progress.
    CharacterizationStatus {
        /// Whether a job is in progress.
        running: bool,
        /// Zero-based index of the current step.
        current_step: Option<usize>,
        /// Target duty fraction at the current step.
        current_duty_fraction: Option<f32>,
        /// Seconds remaining in the current step.
        seconds_remaining_in_step: Option<u32>,
        /// CSV output path of the current job (when one is in progress).
        csv_path: Option<PathBuf>,
    },
}

/// A complete daemon state snapshot, returned by [`Request::GetState`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonState {
    /// Whether the daemon only watches, leaving the fans to the firmware.
    #[serde(default)]
    pub observing: bool,
    /// When this was true, Unix-epoch milliseconds.
    #[serde(default)]
    pub timestamp_ms: u64,
    /// Consecutive failed reads per sensor.
    #[serde(default)]
    pub sensor_misses: HashMap<SensorId, u32>,
    /// The most recent attempt to reload the configuration.
    #[serde(default)]
    pub last_reload: Option<ReloadOutcome>,
    /// Raw sensor readings from the most recent poll.
    pub sensors: HashMap<SensorId, SensorSnapshot>,
    /// Hysteresis-smoothed sensor values the controller is acting on.
    pub smoothed_sensors: HashMap<SensorId, f32>,
    /// Current commanded duty per group, as a fraction `[0, 1]`.
    pub commands: HashMap<GroupId, f32>,
    /// Most-recent tachometer reading per group (RPM).
    pub tachs: HashMap<GroupId, Option<u32>>,
    /// The binding (maximum-demand) rule's sensor alias per group.
    pub binding_rules: HashMap<GroupId, String>,
    /// What is wrong, and what happened lately.
    #[serde(default)]
    pub health: HealthReport,
    /// Current safety-subsystem status.
    pub safety_status: SafetyStatus,
    /// Active overrides: group → remaining seconds.
    pub overrides: HashMap<GroupId, u64>,
    /// Recent telemetry frames, oldest first.
    pub history: Vec<TelemetryFrame>,
    /// Current characterization job (when one is running).
    pub characterization: Option<CharacterizationSnapshot>,
}

/// Status of a running characterization job, embedded in [`DaemonState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CharacterizationSnapshot {
    /// Fan groups currently under test.
    pub groups: Vec<GroupId>,
    /// Zero-based index of the current step.
    pub current_step: usize,
    /// Number of steps in the job.
    pub total_steps: usize,
    /// Target duty fraction of the current step.
    pub current_duty_fraction: f32,
    /// Seconds remaining in the current step.
    pub seconds_remaining_in_step: u32,
    /// CSV output path.
    pub csv_path: PathBuf,
}

/// How a configuration reload went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadOutcome {
    /// Whether the new configuration is in force.
    pub accepted: bool,
    /// When, Unix-epoch milliseconds.
    pub timestamp_ms: u64,
}

/// One sensor's most recent reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorSnapshot {
    /// Temperature, degrees Celsius.
    pub value: f32,
    /// Capture time, Unix-epoch milliseconds.
    pub timestamp_ms: u64,
}

/// The socket to try when none is given: the system daemon's, or failing that
/// one run by this user.
#[must_use]
pub fn default_socket() -> PathBuf {
    let system = PathBuf::from("/run/smartfans/sock");
    let user = std::env::var_os("XDG_RUNTIME_DIR")
        .map(|dir| PathBuf::from(dir).join("smartfans/sock"))
        .filter(|socket| socket.exists());
    match user {
        Some(user) if !system.exists() => user,
        _ => system,
    }
}

/// The safety subsystem's current status.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyStatus {
    /// Normal operation.
    #[default]
    Ok,
    /// A warning was raised but no hardware action was taken.
    Warning {
        /// The warning message.
        message: String,
    },
    /// Every fan is held at full speed until the daemon is restarted.
    FullSpeed {
        /// The fault that caused it.
        reason: String,
    },
}

impl std::fmt::Display for SafetyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok => write!(f, "OK"),
            Self::Warning { message } => write!(f, "WARNING — {message}"),
            Self::FullSpeed { reason } => write!(f, "FULL SPEED — {reason}"),
        }
    }
}

/// Where a new configuration comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadSource {
    /// Re-read the configuration file from disk.
    FromDisk,
    /// Apply the supplied TOML text in place of the file.
    Inline(String),
}

/// Parameters for [`Request::StartCharacterization`], decoded into the form
/// the daemon's main loop consumes.
#[derive(Debug, Clone)]
pub struct CharacterizationStartParams {
    /// Fan groups to sweep.
    pub groups: Vec<GroupId>,
    /// Duty fractions to step through.
    pub duty_steps: Vec<f32>,
    /// Seconds to hold each step.
    pub hold_secs: u32,
    /// Per-job sensor panic temperature (`None` → derive from safety config).
    pub abort_on_sensor_c: Option<f32>,
}

/// Result of a successful [`Command::StartCharacterization`].
#[derive(Debug, Clone)]
pub struct CharacterizationStartResult {
    /// CSV path the job is writing to.
    pub csv_path: PathBuf,
    /// Estimated total duration.
    pub total_secs: u64,
}

/// Carries the outcome of a [`Command`] back to whoever asked for it.
pub type Reply<T> = tokio::sync::oneshot::Sender<Result<T, String>>;

/// Something for the control loop to do between ticks.
#[derive(Debug)]
pub enum Command {
    /// Replace the configuration. Answered once the new one is in force, or
    /// has been rejected without any effect.
    Reload {
        /// Where the new configuration comes from.
        source: ReloadSource,
        /// Told the outcome.
        reply: Reply<()>,
    },
    /// Pin a fan group to a duty, or cancel that.
    Override {
        /// The fan group.
        group: GroupId,
        /// Duty as a fraction `[0, 1]`, or `None` to cancel.
        duty_fraction: Option<f32>,
        /// Lifetime in seconds. `None` means an hour; a day is the most.
        timeout_secs: Option<u64>,
        /// Told the outcome.
        reply: Reply<()>,
    },
    /// Start a characterization sweep.
    StartCharacterization {
        /// What to sweep.
        params: CharacterizationStartParams,
        /// Told the outcome.
        reply: Reply<CharacterizationStartResult>,
    },
    /// Stop the sweep in progress, if any.
    CancelCharacterization,
}
