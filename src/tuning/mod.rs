//! Whether the settings suit the machine, measured rather than guessed.
//!
//! `docs/tuning.md` explains every signal and verdict.

mod advice;
mod calibration;
mod log;
mod meter;
mod shadow;

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::telemetry::{History, TelemetryFrame};
use crate::types::GroupId;

pub use advice::{Advice, Finding};
pub use calibration::{Effect, GroupCalibration};
pub(crate) use calibration::{Readings, effect};
pub use meter::Tuner;

/// Minutes in the longer window, which is also how many are kept.
const DAY: usize = 24 * 60;
/// Minutes in the shorter window.
const HOUR: usize = 60;

/// One minute of control, added up. Saved, so that a restart loses nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Minute {
    /// When it began, in Unix-epoch milliseconds.
    at_ms: u64,
    /// Identifies the settings in force. Others say nothing about these.
    settings: u64,
    /// By group.
    groups: BTreeMap<String, GroupMinute>,
    /// By sensor ID.
    sensors: BTreeMap<String, SensorMinute>,
    /// What the self-tuner would have done instead, if it had a say.
    #[serde(default)]
    shadow: ShadowMinute,
}

/// What the self-tuner would have done in a minute.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ShadowMinute {
    /// By group.
    groups: BTreeMap<String, GroupMinute>,
    /// The temperatures that this would have caused, by sensor ID.
    sensors: BTreeMap<String, SensorMinute>,
}

/// What a group's fans did in a minute.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct GroupMinute {
    /// Average duty, whoever decided it.
    duty: f32,
    /// Average speed while it could be read.
    rpm: Option<f32>,
    /// Seconds during which the controller decided. Only these count below.
    secs: f32,
    /// Times the duty changed.
    changes: u32,
    /// Times it started to move.
    movements: u32,
    /// Times it started to move the other way.
    reversals: u32,
    /// Seconds at the floor.
    floor_secs: f32,
    /// Seconds at the ceiling.
    ceiling_secs: f32,
    /// Seconds spent following each sensor, by name.
    follows: BTreeMap<String, f32>,
}

/// What a sensor read in a minute.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct SensorMinute {
    /// Seconds during which it could be read.
    secs: f32,
    /// Average temperature.
    average: f32,
    /// Highest temperature.
    highest: f32,
    /// Seconds past the target.
    target_secs: f32,
    /// Seconds past the ceiling.
    ceiling_secs: f32,
}

/// How well the settings do, for clients.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TuningReport {
    /// Every fan group, in the configuration's order.
    pub groups: Vec<GroupTuning>,
    /// Every cooled sensor, in the configuration's order.
    pub sensors: Vec<SensorTuning>,
}

/// How well a fan group's settings do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupTuning {
    /// The group.
    pub id: GroupId,
    /// What the signals mean.
    pub advice: Advice,
    /// The last hour.
    pub hour: GroupSignals,
    /// The last 24 hours.
    pub day: GroupSignals,
    /// What the last calibration measured.
    pub calibration: Option<GroupCalibration>,
    /// What the calibration says about the configuration.
    pub notes: Vec<String>,
    /// How a self-tuner would have done. It never controls a fan.
    pub self_tuner: SelfTuner,
}

/// How the self-tuner would have done.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SelfTuner {
    /// It cannot tell, for this reason.
    Waiting {
        /// The reason, and what to do about it.
        reason: String,
    },
    /// It was compared with the curves over the same time, up to 24 hours.
    Compared(Box<Comparison>),
}

/// The curves and the self-tuner over the same time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    /// What the curves did.
    pub curves: GroupSignals,
    /// What the self-tuner would have done.
    pub tuner: GroupSignals,
    /// The highest temperature of every part that the group cools.
    pub highest: Vec<HighestPair>,
    /// Factor on the self-tuner's gains. Below 1, it calmed itself down.
    pub gain_scale: f32,
    /// Average duties of the last hour's minutes, the curves' and the
    /// self-tuner's.
    pub hour: Vec<(f32, f32)>,
}

/// The highest temperature of a part.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HighestPair {
    /// The sensor's name.
    pub sensor: String,
    /// What it was.
    pub curves: f32,
    /// What it would have been with the self-tuner.
    pub tuner: f32,
}

/// What a group's fans did over a while, as far as the controller decided it.
/// Shares of time are from 0 to 1.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GroupSignals {
    /// Minutes that were measured with the current settings.
    pub minutes: f32,
    /// Times per hour that the duty changed at all.
    pub changes: f32,
    /// Times per hour that the fans started to speed up or slow down. This is
    /// what people hear.
    pub movements: f32,
    /// Times per hour that they turned from speeding up to slowing down or back.
    pub reversals: f32,
    /// Average duty, from 0 to 1.
    pub duty: f32,
    /// Share of time at the floor.
    pub at_floor: f32,
    /// Share of time at the ceiling.
    pub at_ceiling: f32,
    /// Share of time spent following each sensor, largest first.
    pub follows: Vec<(String, f32)>,
}

/// How hot a part got, compared with what it may.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorTuning {
    /// The sensor's name.
    pub name: String,
    /// The last hour.
    pub hour: SensorSignals,
    /// The last 24 hours.
    pub day: SensorSignals,
}

/// What a sensor read over a while.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SensorSignals {
    /// Minutes that were measured with the current settings.
    pub minutes: f32,
    /// Average temperature.
    pub average: f32,
    /// Highest temperature.
    pub highest: f32,
    /// Share of time past the target, where fans have to work.
    pub past_target: f32,
    /// Share of time past the ceiling, where fans can do no more.
    pub past_ceiling: f32,
}

/// Add up what a group did.
fn group_signals<'a>(minutes: impl Iterator<Item = &'a GroupMinute>) -> GroupSignals {
    let mut sum = GroupMinute::default();
    for minute in minutes {
        sum.secs += minute.secs;
        sum.duty += minute.duty * minute.secs;
        sum.changes += minute.changes;
        sum.movements += minute.movements;
        sum.reversals += minute.reversals;
        sum.floor_secs += minute.floor_secs;
        sum.ceiling_secs += minute.ceiling_secs;
        for (sensor, secs) in &minute.follows {
            *sum.follows.entry(sensor.clone()).or_default() += secs;
        }
    }
    if sum.secs <= 0.0 {
        return GroupSignals::default();
    }
    let per_hour = |count: u32| count as f32 * 3_600.0 / sum.secs;
    let mut follows: Vec<_> = sum.follows.into_iter().collect();
    follows.iter_mut().for_each(|(_, secs)| *secs /= sum.secs);
    follows.sort_by(|a, b| b.1.total_cmp(&a.1));
    GroupSignals {
        minutes: sum.secs / 60.0,
        changes: per_hour(sum.changes),
        movements: per_hour(sum.movements),
        reversals: per_hour(sum.reversals),
        duty: sum.duty / sum.secs,
        at_floor: sum.floor_secs / sum.secs,
        at_ceiling: sum.ceiling_secs / sum.secs,
        follows,
    }
}

/// Add up what a sensor read.
fn sensor_signals<'a>(minutes: impl Iterator<Item = &'a SensorMinute>) -> SensorSignals {
    let mut sum = SensorMinute {
        highest: f32::NEG_INFINITY,
        ..SensorMinute::default()
    };
    for minute in minutes.filter(|minute| minute.secs > 0.0) {
        sum.secs += minute.secs;
        sum.average += minute.average * minute.secs;
        sum.highest = sum.highest.max(minute.highest);
        sum.target_secs += minute.target_secs;
        sum.ceiling_secs += minute.ceiling_secs;
    }
    if sum.secs <= 0.0 {
        return SensorSignals::default();
    }
    SensorSignals {
        minutes: sum.secs / 60.0,
        average: sum.average / sum.secs,
        highest: sum.highest,
        past_target: sum.target_secs / sum.secs,
        past_ceiling: sum.ceiling_secs / sum.secs,
    }
}

/// The averages of every minute, for graphs.
fn day_of(minutes: &VecDeque<Minute>) -> History {
    let mut day = History::default();
    for minute in minutes {
        let groups = || minute.groups.iter();
        let read = minute
            .sensors
            .iter()
            .filter(|(_, sensor)| sensor.secs > 0.0);
        day.push(&TelemetryFrame {
            timestamp_ms: minute.at_ms,
            sensors: read
                .map(|(id, sensor)| (id.clone(), sensor.average))
                .collect(),
            commands: groups()
                .map(|(id, group)| (id.clone(), group.duty))
                .collect(),
            tachs: groups()
                .map(|(id, group)| (id.clone(), group.rpm.map(|rpm| rpm.round() as u32)))
                .collect(),
        });
    }
    day
}
