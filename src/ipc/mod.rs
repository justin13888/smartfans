//! IPC subsystem: local communication between the daemon and its clients.
//!
//! The daemon listens on a Unix socket. A client says [`Request::Hello`], then
//! either sends requests one at a time, or subscribes and is sent every
//! [`Update`]. Messages are length-prefixed JSON. `docs/protocol.md` explains
//! why.

mod client;
mod feed;
mod protocol;
mod server;
mod state;
mod transport;

pub use client::{IpcClient, Subscription};
pub use feed::Feed;
pub use protocol::{PROTOCOL, Request, Response, Update, Welcome};
pub use server::{IpcServer, serve_connection};
pub use state::{
    CharacterizationSnapshot, CoolingState, DaemonState, DecidedBy, GroupState, Motion,
    PinnedState, ReloadOutcome, SensorState,
};
pub use transport::{InMemoryTransport, MAX_FRAME_SIZE, Transport, UnixTransport};

use std::path::PathBuf;
use std::time::Duration;

use crate::types::GroupId;

/// How often a subscriber hears from the daemon at least.
pub const KEEP_ALIVE: Duration = Duration::from_secs(2);
/// How long the daemon may be silent before a subscriber gives up on it.
pub const SILENCE: Duration = Duration::from_secs(5);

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

    /// The peer is connected but says nothing.
    #[error("the daemon does not answer")]
    Silent,

    /// The daemon refused a request.
    #[error("{message}")]
    DaemonError {
        /// Why.
        message: String,
    },

    /// The daemon socket does not exist.
    #[error("socket {} not found — is smartfansd running?", .path.display())]
    SocketNotFound {
        /// The socket path that was not found.
        path: PathBuf,
    },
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
