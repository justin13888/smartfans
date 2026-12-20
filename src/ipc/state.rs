//! [`DaemonState`] — what the daemon knows and does, as of one tick.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::safety::SPINNING_DUTY;
use crate::telemetry::TelemetryFrame;
use crate::types::{GroupId, SensorId};

/// What the daemon saw and did in one tick of the control loop. All duties are
/// fractions from 0 to 1.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaemonState {
    /// Counts up from 1. At 0 the control loop has not run yet, and the rest
    /// means nothing.
    pub tick: u64,
    /// When, in Unix-epoch milliseconds.
    pub at_ms: u64,
    /// How often the control loop should run.
    pub interval_ms: u64,
    /// Whether the daemon only watches, leaving the fans to the firmware.
    pub observing: bool,
    /// Every sensor that some fans cool, in the configuration's order.
    pub sensors: Vec<SensorState>,
    /// Every fan group, in the configuration's order.
    pub groups: Vec<GroupState>,
    /// The calibration in progress.
    pub calibration: Option<CalibrationState>,
    /// Whether the configuration in use is the file's. If not, a restart loses
    /// it.
    pub config_in_file: bool,
    /// The most recent attempt to change the configuration.
    pub last_reload: Option<ReloadOutcome>,
    /// Where every tick is logged, if anywhere.
    pub csv_path: Option<PathBuf>,
}

impl DaemonState {
    /// The readings alone, for logs and graphs.
    #[must_use]
    pub fn frame(&self) -> TelemetryFrame {
        let read = self.sensors.iter();
        let groups = self.groups.iter();
        TelemetryFrame {
            timestamp_ms: self.at_ms,
            sensors: read
                .filter_map(|sensor| Some((sensor.id.0.clone(), sensor.value?)))
                .collect(),
            commands: groups
                .clone()
                .map(|group| (group.id.0.clone(), group.duty))
                .collect(),
            tachs: groups
                .map(|group| (group.id.0.clone(), group.rpm))
                .collect(),
        }
    }

    /// The groups that cool a sensor, strongest first.
    #[must_use]
    pub fn cooled_by(&self, sensor: &str) -> Vec<&GroupState> {
        let mut found: Vec<_> = self
            .groups
            .iter()
            .filter_map(|group| {
                let edge = group.cools.iter().find(|edge| edge.sensor == sensor)?;
                Some((edge.weight, group))
            })
            .collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        found.into_iter().map(|(_, group)| group).collect()
    }
}

/// One sensor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorState {
    /// Its name in the configuration.
    pub name: String,
    /// Which sensor it is.
    pub id: SensorId,
    /// The latest reading in degrees Celsius. `None` if the last read failed.
    pub value: Option<f32>,
    /// What the fans go by: the average, without small changes.
    pub steady: Option<f32>,
    /// Up to here, the fans stay at their floor.
    pub target: f32,
    /// From here on, they go to their ceiling quickly.
    pub ceiling: f32,
    /// Reaching this forces every fan to full speed until a restart.
    pub limit: f32,
    /// Consecutive failed reads.
    pub misses: u32,
    /// When the latest reading was taken, in Unix-epoch milliseconds. Drives
    /// are read less often than every tick.
    pub read_at_ms: Option<u64>,
}

impl SensorState {
    /// How far the latest reading is below the limit.
    #[must_use]
    pub fn headroom(&self) -> Option<f32> {
        self.value.map(|value| self.limit - value)
    }
}

/// One fan group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupState {
    /// Its name.
    pub id: GroupId,
    /// The duty now.
    pub duty: f32,
    /// The duty it is heading for.
    pub goal: f32,
    /// Who chose the goal.
    pub decided_by: DecidedBy,
    /// The sensor it follows. `None` if nothing needs more than its floor, or
    /// if the controller did not choose the goal.
    pub follows: Option<String>,
    /// What each sensor it cools asks for, highest first.
    pub cools: Vec<CoolingState>,
    /// What the duty is doing.
    pub motion: Motion,
    /// Seconds until the duty may move again.
    pub rest_secs: u32,
    /// Slowest duty allowed.
    pub floor: f32,
    /// Fastest duty allowed.
    pub ceiling: f32,
    /// Fan speed. `None` without a tachometer, or if reading it failed.
    pub rpm: Option<u32>,
    /// Whether it has a tachometer.
    pub has_tach: bool,
    /// Whether it has no fans here, which is only allowed while observing.
    pub simulated: bool,
    /// The duty somebody pinned it to.
    pub pinned: Option<PinnedState>,
}

impl GroupState {
    /// Whether its fans should turn but do not, or nobody can tell although there
    /// is a tachometer.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        let should_turn = self.duty > SPINNING_DUTY.as_fraction();
        match self.rpm {
            Some(rpm) => rpm == 0 && should_turn,
            None => self.has_tach && !self.simulated,
        }
    }

    /// Why its duty is what it is, for people.
    #[must_use]
    pub fn reason(&self) -> String {
        let percent = |duty: f32| (duty * 100.0).round();
        let goal = percent(self.goal);
        let mut reason = match (self.decided_by, &self.pinned) {
            (DecidedBy::Fault, _) => return "full speed until smartfansd is restarted".to_owned(),
            (DecidedBy::Calibration, _) => return "held for the calibration".to_owned(),
            (DecidedBy::Pin, pinned) => {
                let secs = pinned.as_ref().map_or(0, |pinned| pinned.secs_left);
                return format!("pinned for {} more min", secs.div_ceil(60));
            }
            (DecidedBy::Controller, _) if goal == percent(self.duty) => match &self.follows {
                Some(sensor) => format!("steady for {sensor}"),
                None => "at its floor; nothing needs more".to_owned(),
            },
            (DecidedBy::Controller, _) => {
                let way = if self.goal > self.duty {
                    "rise"
                } else {
                    "slow"
                };
                let movement = match self.motion {
                    Motion::Rising => format!("rising to {goal} %"),
                    Motion::Falling => format!("slowing to {goal} %"),
                    Motion::Resting => format!("will {way} to {goal} % in {} s", self.rest_secs),
                };
                match &self.follows {
                    Some(sensor) => format!("{movement} for {sensor}"),
                    None => format!("{movement}, its floor"),
                }
            }
        };
        if self.pinned.is_some() {
            reason.push_str("; pin ignored while too hot");
        }
        reason
    }
}

/// A sensor, from the point of view of a group that cools it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoolingState {
    /// The sensor's name.
    pub sensor: String,
    /// Share of its demand that the group answers.
    pub weight: f32,
    /// The duty it asks for. `None` if it has never been read.
    pub demand: Option<f32>,
    /// Whether it is past its ceiling.
    pub urgent: bool,
}

/// A duty pinned by somebody.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinnedState {
    /// The duty.
    pub duty: f32,
    /// Seconds until it lapses.
    pub secs_left: u64,
    /// Whether it is ignored for now, because a sensor is past its ceiling or
    /// cannot be read.
    pub suspended: bool,
}

/// Who chose a group's duty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// The controller, from the temperatures.
    Controller,
    /// Somebody who pinned it.
    Pin,
    /// The calibration in progress.
    Calibration,
    /// A fault that forced full speed.
    Fault,
}

/// What a duty is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Motion {
    /// Staying where it is.
    Resting,
    /// Getting faster.
    Rising,
    /// Getting slower.
    Falling,
}

/// A calibration in progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationState {
    /// The group being measured.
    pub group: GroupId,
    /// Whether it runs at the higher of the two duties.
    pub high: bool,
    /// Which step this is, from 1.
    pub step: u32,
    /// How many there are.
    pub steps: u32,
    /// Seconds until all of it is done.
    pub secs_left: u64,
}

/// How a configuration reload went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadOutcome {
    /// Whether the new configuration is in force.
    pub accepted: bool,
    /// When, Unix-epoch milliseconds.
    pub timestamp_ms: u64,
}
