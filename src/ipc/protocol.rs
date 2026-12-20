//! The messages, and the version they belong to.
//!
//! Within a version, messages may gain fields and [`Update`] may gain kinds.
//! Anything else needs a new [`PROTOCOL`]. `tests/fixtures/ipc` holds every
//! message as it was, so a change that is not compatible fails a test.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::health::HealthReport;
use crate::telemetry::History;
use crate::tuning::TuningReport;
use crate::types::GroupId;

use super::DaemonState;

/// Version of the protocol. Client and daemon must agree on it.
pub const PROTOCOL: u32 = 1;

/// What a client sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Must come first. Answered by [`Response::Welcome`].
    Hello {
        /// The [`PROTOCOL`] the client speaks.
        protocol: u32,
        /// The client and its version, for messages to people.
        client: String,
    },
    /// Ask for the state once.
    GetState,
    /// Ask for a [`Update::Snapshot`] and then every change. Nothing else can be
    /// sent on this connection afterwards.
    Subscribe {
        /// How much history to start with, in seconds. An hour is kept.
        history_secs: u32,
    },
    /// Ask how well the settings do.
    GetTuning,
    /// Ask for the active configuration as TOML text.
    GetConfig,
    /// Replace the active configuration with the provided TOML, without changing
    /// the file. Rejected if it touches `[daemon]`, `[safety]` or
    /// `[telemetry]`, or loosens a limit: those take access to the file.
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
        /// each sensor's own limit.
        abort_on_sensor_c: Option<f32>,
    },
    /// Cancel any in-progress characterization job. Groups under test return
    /// to normal closed-loop control on the next tick.
    CancelCharacterization,
}

/// The answer to one [`Request`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// Both sides speak the same protocol.
    Welcome(Welcome),
    /// Answer to [`Request::GetState`].
    State {
        /// The last tick.
        state: Box<DaemonState>,
        /// What is wrong right now, even if the control loop is stuck.
        health: HealthReport,
    },
    /// Answer to [`Request::GetTuning`].
    Tuning {
        /// How well the settings do.
        tuning: TuningReport,
    },
    /// Answer to [`Request::GetConfig`].
    Config {
        /// The configuration as TOML text.
        toml: String,
    },
    /// The command was carried out.
    Ok,
    /// The request could not be fulfilled.
    Error {
        /// Why, for people.
        message: String,
    },
    /// A characterization job started.
    CharacterizationStarted {
        /// Where its CSV rows go.
        csv_path: PathBuf,
        /// Estimated total job duration, seconds.
        total_secs: u64,
    },
}

/// Who a client is talking to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// The [`PROTOCOL`] the daemon speaks.
    pub protocol: u32,
    /// The daemon's version.
    pub version: String,
    /// When it started, in Unix-epoch milliseconds. A new value after
    /// reconnecting means that it restarted in between.
    pub started_ms: u64,
}

/// What the daemon sends on a connection that has subscribed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Update {
    /// Everything. Always the first update.
    Snapshot {
        /// The last tick.
        state: Box<DaemonState>,
        /// What is wrong and what happened lately.
        health: HealthReport,
        /// What came before, up to and including this tick.
        history: History,
        /// The last 24 hours, with an average for each minute.
        day: Box<History>,
        /// How well the settings do.
        tuning: Box<TuningReport>,
    },
    /// A tick ran. A client that reads too slowly misses some, which shows as a
    /// gap in [`DaemonState::tick`].
    Tick {
        /// The new state.
        state: Box<DaemonState>,
    },
    /// Something about the daemon's health changed. Sent even if the control
    /// loop is stuck.
    Health {
        /// The new report.
        health: HealthReport,
    },
    /// Another minute has been measured.
    Tuning {
        /// How well the settings do.
        tuning: TuningReport,
    },
    /// Nothing to report, sent every [`KEEP_ALIVE`](super::KEEP_ALIVE) so that
    /// silence means trouble.
    Alive,
    /// Something a newer daemon sends. Ignore it.
    #[serde(other)]
    Unknown,
}
