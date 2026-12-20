//! [`Tuner`] — measures how control goes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;

use crate::health::Health;
use crate::ipc::{DaemonState, DecidedBy, GroupState, Motion, SensorState};
use crate::telemetry::History;

use super::log::Log;
use super::shadow::{Shadow, can_help};
use super::{
    Comparison, DAY, GroupCalibration, GroupTuning, HOUR, HighestPair, Minute, SelfTuner,
    SensorMinute, SensorTuning, TuningReport, advice, day_of, group_signals, sensor_signals,
};

/// Length of a [`Minute`].
const MINUTE_MS: u64 = 60_000;

/// Watches the control loop and works out whether its settings suit the machine.
/// It only looks: nothing here can change a fan.
#[derive(Debug, Default)]
pub struct Tuner {
    /// Finished minutes, oldest first.
    minutes: VecDeque<Minute>,
    /// The minute in progress.
    current: Minute,
    /// The state before.
    previous: Option<DaemonState>,
    /// The way each group moved last.
    direction: HashMap<String, Motion>,
    /// The last calibration of each group.
    calibrations: BTreeMap<String, GroupCalibration>,
    /// What would have happened without the curves.
    shadow: Shadow,
    /// Whether the report changed for another reason than a finished minute.
    changed: bool,
    /// Where all this is saved, if anywhere.
    log: Option<Log>,
}

impl Tuner {
    /// Continue from the minutes saved at `path`. If they cannot be read or
    /// saved, that is reported and measuring goes on without.
    #[must_use]
    pub fn open(path: PathBuf, health: &Health) -> Self {
        let (log, minutes, calibrations) = Log::open(path, health.clone());
        Self {
            minutes,
            calibrations,
            log: Some(log),
            ..Self::default()
        }
    }

    /// Take in a tick. Returns a new report about once a minute.
    pub fn observe(&mut self, state: &DaemonState) -> Option<TuningReport> {
        let settings = settings_of(state);
        let began = state.at_ms - state.at_ms % MINUTE_MS;
        let mut finished = false;
        if self.current.at_ms != began || self.current.settings != settings {
            let next = Minute {
                at_ms: began,
                settings,
                ..Minute::default()
            };
            let done = std::mem::replace(&mut self.current, next);
            if !done.sensors.is_empty() {
                if let Some(log) = &mut self.log {
                    log.save(&done);
                }
                self.minutes.push_back(done);
                finished = true;
            }
            while self.minutes.len() > DAY {
                self.minutes.pop_front();
            }
        }
        let first = self.previous.is_none() || std::mem::take(&mut self.changed);
        self.add(state);
        self.previous = Some(state.clone());
        (finished || first).then(|| self.report(state))
    }

    /// Take in what a calibration measured.
    pub fn calibrated(&mut self, measured: GroupCalibration) {
        self.calibrations.insert(measured.id.0.clone(), measured);
        self.changed = true;
        if let Some(log) = &mut self.log {
            log.save_calibrations(&self.calibrations);
        }
    }

    /// The last 24 hours, with an entry per minute.
    #[must_use]
    pub fn day(&self) -> History {
        day_of(&self.minutes)
    }

    /// Add a tick to the minute in progress.
    fn add(&mut self, state: &DaemonState) {
        let Some(previous) = &self.previous else {
            return;
        };
        // After a pause, such as a suspended machine, nobody knows what
        // happened in between.
        let longest = state.interval_ms * 3;
        let elapsed = state.at_ms.saturating_sub(previous.at_ms).min(longest);
        let secs = elapsed as f32 / 1_000.0;
        for sensor in &state.sensors {
            let Some(value) = sensor.value else { continue };
            let sum = self.current.sensors.entry(sensor.id.0.clone()).or_default();
            add_reading(sum, value, sensor, secs);
        }
        let offset = state.at_ms.saturating_sub(self.current.at_ms) as f32 / 1_000.0;
        let before = (offset - secs).max(0.0);
        for group in &state.groups {
            let sum = self.current.groups.entry(group.id.0.clone()).or_default();
            sum.duty = weighted(sum.duty, before, group.duty, secs);
            if let Some(rpm) = group.rpm {
                let rpm = rpm as f32;
                sum.rpm = Some(sum.rpm.map_or(rpm, |sum| weighted(sum, before, rpm, secs)));
            }
            if group.decided_by != DecidedBy::Controller {
                self.direction.remove(&group.id.0);
                continue;
            }
            sum.secs += secs;
            if group.duty <= group.floor {
                sum.floor_secs += secs;
            }
            if group.duty >= group.ceiling {
                sum.ceiling_secs += secs;
            }
            if let Some(sensor) = &group.follows {
                *sum.follows.entry(sensor.clone()).or_default() += secs;
            }
            let earlier = previous.groups.iter().find(|other| other.id == group.id);
            let Some(earlier) = earlier else { continue };
            if earlier.duty != group.duty {
                sum.changes += 1;
            }
            if let Some(way) = started_moving(earlier, group) {
                sum.movements += 1;
                let last = self.direction.insert(group.id.0.clone(), way);
                if last.is_some_and(|last| last != way) {
                    sum.reversals += 1;
                }
            }
        }
        self.compare(state, secs);
    }

    /// Let the self-tuner work out this tick, and count what it would have done
    /// next to what the curves did.
    fn compare(&mut self, state: &DaemonState, secs: f32) {
        // Without control, temperatures do not answer to these duties.
        if state.observing {
            return;
        }
        let alternative = self.shadow.step(state, &self.calibrations, secs);
        let minute = &mut self.current.shadow;
        for sensor in &state.sensors {
            if let Some(value) = alternative.temperatures.get(&sensor.name)
                && !alternative.moves.is_empty()
            {
                let sum = minute.sensors.entry(sensor.id.0.clone()).or_default();
                add_reading(sum, *value, sensor, secs);
            }
        }
        for group in &state.groups {
            let Some(moved) = alternative.moves.get(&group.id.0) else {
                continue;
            };
            if group.decided_by != DecidedBy::Controller {
                continue;
            }
            let sum = minute.groups.entry(group.id.0.clone()).or_default();
            sum.duty = weighted(sum.duty, sum.secs, moved.duty, secs);
            sum.secs += secs;
            sum.movements += u32::from(moved.started);
            sum.reversals += u32::from(moved.turned);
            sum.changes += u32::from(moved.changed);
            if moved.duty <= group.floor {
                sum.floor_secs += secs;
            }
            if moved.duty >= group.ceiling {
                sum.ceiling_secs += secs;
            }
        }
    }

    /// How the self-tuner would have done for a group, over `minutes`.
    fn self_tuner<'a>(
        &self,
        state: &DaemonState,
        group: &GroupState,
        minutes: impl Iterator<Item = &'a Minute> + Clone,
    ) -> SelfTuner {
        let waiting = |reason: String| SelfTuner::Waiting { reason };
        if state.observing {
            return waiting("It needs the daemon to control the fans".to_owned());
        }
        let Some(calibration) = self.calibrations.get(&group.id.0) else {
            let command = format!("smartfansctl calibrate {}", group.id);
            return waiting(format!("It needs a calibration: {command}"));
        };
        if !can_help(group, calibration) {
            return waiting(format!(
                "{} has no measurable effect on anything it cools",
                group.id
            ));
        }
        let id = &group.id.0;
        // Both must have had the whole minute to themselves.
        let compared = minutes.filter_map(|minute| {
            let pair = (minute.groups.get(id)?, minute.shadow.groups.get(id)?);
            (pair.1.secs >= pair.0.secs * 0.9).then_some((minute, pair))
        });
        let tuner = group_signals(compared.clone().map(|(_, (_, tuner))| tuner));
        if tuner.minutes < 1.0 {
            return waiting("It has only just started".to_owned());
        }
        let cooled = state
            .sensors
            .iter()
            .filter(|sensor| group.cools.iter().any(|edge| edge.sensor == sensor.name));
        let highest = cooled.filter_map(|sensor| {
            let id = &sensor.id.0;
            let real = sensor_signals(compared.clone().filter_map(|(m, _)| m.sensors.get(id)));
            let other = compared
                .clone()
                .filter_map(|(m, _)| m.shadow.sensors.get(id));
            let other = sensor_signals(other);
            (other.minutes > 0.0).then(|| HighestPair {
                sensor: sensor.name.clone(),
                curves: real.highest,
                tuner: other.highest,
            })
        });
        let recent = state.at_ms.saturating_sub(HOUR as u64 * MINUTE_MS);
        let hour = compared.clone().filter(|(m, _)| m.at_ms >= recent);
        SelfTuner::Compared(Box::new(Comparison {
            curves: group_signals(compared.clone().map(|(_, (curves, _))| curves)),
            tuner,
            highest: highest.collect(),
            gain_scale: self.shadow.scale(id).unwrap_or(1.0),
            hour: hour
                .map(|(_, (curves, tuner))| (curves.duty, tuner.duty))
                .collect(),
        }))
    }

    /// Sum up the last hour and day.
    fn report(&self, state: &DaemonState) -> TuningReport {
        let settings = settings_of(state);
        let window = |length: usize| {
            let oldest = state.at_ms.saturating_sub(length as u64 * MINUTE_MS);
            let minutes = self.minutes.iter();
            minutes.filter(move |minute| minute.settings == settings && minute.at_ms >= oldest)
        };
        let sensors: Vec<_> = state
            .sensors
            .iter()
            .map(|sensor| {
                let of = |length| window(length).filter_map(|m| m.sensors.get(&sensor.id.0));
                SensorTuning {
                    name: sensor.name.clone(),
                    hour: sensor_signals(of(HOUR)),
                    day: sensor_signals(of(DAY)),
                }
            })
            .collect();
        let groups = state.groups.iter().map(|group| {
            let of = |length| window(length).filter_map(|m| m.groups.get(&group.id.0));
            let day = group_signals(of(DAY));
            let calibration = self.calibrations.get(&group.id.0);
            GroupTuning {
                id: group.id.clone(),
                advice: advice::judge(state, group, &day, &sensors),
                hour: group_signals(of(HOUR)),
                day,
                calibration: calibration.cloned(),
                notes: calibration.map_or_else(Vec::new, |found| advice::notes(group, found)),
                self_tuner: self.self_tuner(state, group, window(DAY)),
            }
        });
        TuningReport {
            groups: groups.collect(),
            sensors,
        }
    }
}

/// Count a temperature that held for `secs`.
fn add_reading(sum: &mut SensorMinute, value: f32, sensor: &SensorState, secs: f32) {
    sum.average = weighted(sum.average, sum.secs, value, secs);
    sum.highest = if sum.secs > 0.0 {
        sum.highest.max(value)
    } else {
        value
    };
    sum.secs += secs;
    if value > sensor.target {
        sum.target_secs += secs;
    }
    if value >= sensor.ceiling {
        sum.ceiling_secs += secs;
    }
}

/// The new average after adding a value that held for `secs`.
fn weighted(average: f32, before: f32, value: f32, secs: f32) -> f32 {
    let total = before + secs;
    if total <= 0.0 {
        value
    } else {
        (average * before + value * secs) / total
    }
}

/// Which way a group has just started to move, if it has.
fn started_moving(earlier: &GroupState, now: &GroupState) -> Option<Motion> {
    // A movement can be over within one tick.
    let way = match now.motion {
        Motion::Resting if now.duty > earlier.duty => Motion::Rising,
        Motion::Resting if now.duty < earlier.duty => Motion::Falling,
        motion => motion,
    };
    let starts = way != Motion::Resting && earlier.motion != way;
    // Coming to rest at the end of a movement is not a new one.
    let ends = now.motion == Motion::Resting && earlier.motion != Motion::Resting;
    (starts && !ends).then_some(way)
}

/// Identify the settings in force, including whether they are in force at all.
fn settings_of(state: &DaemonState) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    state.observing.hash(&mut hasher);
    for sensor in &state.sensors {
        (&sensor.name, &sensor.id).hash(&mut hasher);
        for value in [sensor.target, sensor.ceiling, sensor.limit] {
            value.to_bits().hash(&mut hasher);
        }
    }
    for group in &state.groups {
        group.id.hash(&mut hasher);
        for value in [group.floor, group.ceiling] {
            value.to_bits().hash(&mut hasher);
        }
        let mut edges: Vec<_> = group
            .cools
            .iter()
            .map(|edge| (&edge.sensor, edge.weight.to_bits()))
            .collect();
        edges.sort();
        edges.hash(&mut hasher);
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::sample_state;
    use crate::tuning::Effect;

    /// Run one group through these duties, a second each, and report.
    fn after(duties: impl IntoIterator<Item = f32>) -> TuningReport {
        let mut tuner = Tuner::default();
        let mut state = sample_state();
        state.groups.truncate(1);
        state.at_ms = 60_000 * 1_000;
        let mut last = state.groups[0].duty;
        for duty in duties {
            state.at_ms += 1_000;
            let group = &mut state.groups[0];
            group.motion = match duty.total_cmp(&last) {
                std::cmp::Ordering::Greater => Motion::Rising,
                std::cmp::Ordering::Less => Motion::Falling,
                std::cmp::Ordering::Equal => Motion::Resting,
            };
            group.duty = duty;
            last = duty;
            tuner.observe(&state);
        }
        // Whatever is still in progress does not count yet.
        state.at_ms += 60_000;
        tuner.observe(&state).expect("a minute ended")
    }

    #[test]
    fn a_ramp_is_one_movement_however_many_steps_it_has() {
        // Up over 60 s, level, down over 60 s, level.
        let up = (0..60).map(|step| 0.4 + step as f32 / 200.0);
        let down = (0..60).map(|step| 0.7 - step as f32 / 200.0);
        let level = |duty| std::iter::repeat_n(duty, 240);
        let duties = up.chain(level(0.7)).chain(down).chain(level(0.4));
        let hour = &after(duties).groups[0].hour;
        let count = |rate: f32| (rate * hour.minutes / 60.0).round();
        assert!((9.9..=10.1).contains(&hour.minutes), "{hour:?}");
        assert_eq!(count(hour.movements), 2.0);
        assert_eq!(count(hour.reversals), 1.0);
        assert!(count(hour.changes) > 100.0);
        assert_eq!(hour.follows, [("cpu".to_owned(), 1.0)]);
    }

    #[test]
    fn changing_a_setting_starts_over() {
        let mut tuner = Tuner::default();
        let mut state = sample_state();
        for _ in 0..300 {
            state.at_ms += 1_000;
            tuner.observe(&state);
        }
        assert!(tuner.report(&state).groups[0].day.minutes > 3.0);
        state.sensors[0].target += 1.0;
        state.at_ms += 1_000;
        let report = tuner.observe(&state).expect("a report at once");
        assert_eq!(report.groups[0].day.minutes, 0.0);
        assert!(!tuner.day().times_ms.is_empty(), "graphs keep the past");
    }

    #[test]
    fn the_self_tuner_is_compared_once_it_knows_the_fans() {
        let mut tuner = Tuner::default();
        let mut state = sample_state();
        let mut run = |tuner: &mut Tuner, minutes: u32| {
            for _ in 0..minutes * 60 {
                state.at_ms += 1_000;
                tuner.observe(&state);
            }
            tuner.report(&state).groups.swap_remove(0).self_tuner
        };
        let before = run(&mut tuner, 2);
        assert!(
            matches!(&before, SelfTuner::Waiting { reason } if reason.contains("calibrate front"))
        );
        tuner.calibrated(GroupCalibration {
            id: "front".into(),
            at_ms: 0,
            low: 0.25,
            high: 0.75,
            low_rpm: None,
            high_rpm: None,
            effects: vec![Effect {
                sensor: "cpu".to_owned(),
                cooler: 5.0,
                uncertainty: 0.5,
                lag_secs: Some(40.0),
            }],
        });
        let SelfTuner::Compared(found) = run(&mut tuner, 30) else {
            panic!("no comparison");
        };
        // The sample sits above the set point, so the tuner asks for more.
        assert!(found.tuner.duty > found.curves.duty, "{found:?}");
        assert_eq!(found.highest.len(), 1, "the disk cannot be read: {found:?}");
        assert!(found.hour.len() > 25);
    }

    #[test]
    fn a_suspended_machine_does_not_count_as_hours_of_rest() {
        let mut tuner = Tuner::default();
        let mut state = sample_state();
        tuner.observe(&state);
        state.at_ms += 8 * 3_600_000;
        tuner.observe(&state);
        state.at_ms += 60_000;
        let report = tuner.observe(&state).expect("a minute ended");
        assert!(report.groups[0].day.minutes < 0.1);
    }
}
