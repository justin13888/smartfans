//! IPC subsystem: local communication between the daemon and its clients.
//!
//! The daemon exposes a Unix-domain socket; clients (`smartfansctl`,
//! `smartfans-tui`) connect, send a [`Request`], and receive a [`Response`].
//! Messages are length-prefixed JSON frames. All hardware control stays in the
//! daemon — clients only observe and command.

mod client;
mod server;
mod transport;

pub use client::IpcClient;
pub use server::{IpcServer, handle_request};
pub use transport::{InMemoryTransport, MAX_FRAME_SIZE, Transport, UnixTransport};

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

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
    /// Replace the active configuration with the provided TOML (validated
    /// before being applied; the on-disk file is not changed).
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
        /// Override lifetime in seconds, or `None` for indefinite.
        timeout_secs: Option<u64>,
    },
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
}

/// A complete daemon state snapshot, returned by [`Request::GetState`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonState {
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
    /// Current safety-subsystem status.
    pub safety_status: SafetyStatus,
    /// Active overrides: group → remaining seconds (`None` = indefinite).
    pub overrides: HashMap<GroupId, Option<u64>>,
    /// Recent telemetry frames, oldest first.
    pub history: Vec<TelemetryFrame>,
}

/// One sensor's most recent reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorSnapshot {
    /// Temperature, degrees Celsius.
    pub value: f32,
    /// Capture time, Unix-epoch milliseconds.
    pub timestamp_ms: u64,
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
    /// All channels were forced to a safe-high duty.
    SafeHigh {
        /// The reason for the escalation.
        reason: String,
    },
    /// All channels were released back to motherboard control.
    Released {
        /// The reason for the escalation.
        reason: String,
    },
}

impl std::fmt::Display for SafetyStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok => write!(f, "OK"),
            Self::Warning { message } => write!(f, "WARNING — {message}"),
            Self::SafeHigh { reason } => write!(f, "SAFE-HIGH — {reason}"),
            Self::Released { reason } => write!(f, "RELEASED — {reason}"),
        }
    }
}

/// Source of a configuration reload, carried by a [`ReloadRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReloadSource {
    /// Re-read the configuration file from disk.
    FromDisk,
    /// Apply the supplied TOML text in place of the file.
    Inline(String),
}

/// A reload request sent from the IPC handler to the daemon's main loop.
#[derive(Debug, Clone)]
pub struct ReloadRequest {
    /// Where the new configuration comes from.
    pub source: ReloadSource,
}

/// An override command sent from the IPC handler to the daemon's main loop.
#[derive(Debug, Clone)]
pub struct OverrideCommand {
    /// The fan group to override.
    pub group: GroupId,
    /// Duty as a fraction `[0, 1]`, or `None` to cancel the override.
    pub duty_fraction: Option<f32>,
    /// Override lifetime in seconds, or `None` for indefinite.
    pub timeout_secs: Option<u64>,
}
