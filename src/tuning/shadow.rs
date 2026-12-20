//! A self-tuner that only watches. It works out what it would have done, so that
//! it can be compared with the curves before it is ever trusted with a fan.
//!
//! It takes a state and returns numbers for people. It has no access to an
//! actuator, the controller or the configuration.

use std::collections::{BTreeMap, VecDeque};

use crate::ipc::{DaemonState, GroupState, SensorState};

use super::GroupCalibration;

/// How many time constants a correction takes. Slow, because fans that overshoot
/// are heard.
const PATIENCE: f32 = 3.0;
/// Time constant to assume if the calibration could not see one, in seconds.
const USUAL_LAG: f32 = 60.0;
/// Time constants that are believable, in seconds.
const LAGS: std::ops::RangeInclusive<f32> = 20.0..=600.0;
/// Most that the duty may change per degree, however weak the fan.
const MAX_GAIN: f32 = 0.05;
/// Seconds that temperatures are averaged over.
const AVERAGE: f32 = 30.0;
/// Degrees from the set point that are close enough. Chasing the last one would
/// move the fans up and down for ever.
const TOLERANCE: f32 = 1.5;
/// Duty by which a goal must differ before the fans are bothered.
const DEADBAND: f32 = 0.04;
/// Duty per second on the way up.
const RISE: f32 = 2.0 / 255.0;
/// Duty per second on the way down.
const FALL: f32 = RISE / 4.0;
/// Duty per second past a sensor's ceiling.
const EMERGENCY: f32 = 50.0 / 255.0;
/// Reversals in an hour that count as hunting.
const HUNTING: usize = 12;
/// Least that the gains are scaled down to.
const MIN_SCALE: f32 = 1.0 / 16.0;
/// How long it has to stay calm before the gains go up again.
const FORGIVE_MS: u64 = 6 * HOUR_MS;
/// An hour in milliseconds.
const HOUR_MS: u64 = 3_600_000;

/// What the self-tuner would do, for every group that has been calibrated.
#[derive(Debug, Default)]
pub(super) struct Shadow {
    /// By group.
    regulators: BTreeMap<String, Regulator>,
    /// How much warmer each sensor would be with the self-tuner's duties.
    offsets: BTreeMap<String, f32>,
}

/// What one group's fans would have done in one tick.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Move {
    /// Their duty.
    pub duty: f32,
    /// Whether it changed.
    pub changed: bool,
    /// Whether they started to speed up or slow down.
    pub started: bool,
    /// Whether that was the other way than last time.
    pub turned: bool,
}

/// What the self-tuner would have done in one tick.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Alternative {
    /// What each group's fans do.
    pub moves: BTreeMap<String, Move>,
    /// The temperature of each sensor, by name.
    pub temperatures: BTreeMap<String, f32>,
}

impl Shadow {
    /// Work out the next `secs` seconds.
    pub(super) fn step(
        &mut self,
        state: &DaemonState,
        calibrations: &BTreeMap<String, GroupCalibration>,
        secs: f32,
    ) -> Alternative {
        self.regulators
            .retain(|id, _| calibrations.contains_key(id));
        let mut alternative = Alternative::default();
        for sensor in &state.sensors {
            let Some(value) = sensor.value else { continue };
            let offset = self.predict(&sensor.name, state, calibrations, secs);
            let temperature = value + offset;
            alternative
                .temperatures
                .insert(sensor.name.clone(), temperature);
        }
        for group in &state.groups {
            let Some(calibration) = calibrations.get(&group.id.0) else {
                continue;
            };
            let parts = parts(state, group, calibration, &alternative.temperatures);
            if parts.is_empty() {
                continue;
            }
            let regulator = self
                .regulators
                .entry(group.id.0.clone())
                .or_insert_with(|| Regulator::at(group.duty));
            let moved = regulator.step(&parts, (group.floor, group.ceiling), secs, state.at_ms);
            alternative.moves.insert(group.id.0.clone(), moved);
        }
        alternative
    }

    /// How much warmer a sensor would be by now, had the self-tuner's duties been
    /// used.
    fn predict(
        &mut self,
        sensor: &str,
        state: &DaemonState,
        calibrations: &BTreeMap<String, GroupCalibration>,
        secs: f32,
    ) -> f32 {
        let (mut goal, mut lag) = (0.0, USUAL_LAG);
        for group in &state.groups {
            let regulator = self.regulators.get(&group.id.0);
            let (Some(regulator), Some(calibration)) = (regulator, calibrations.get(&group.id.0))
            else {
                continue;
            };
            if let Some((gain, found)) = response(calibration, sensor) {
                goal += gain * (group.duty - regulator.position);
                lag = found;
            }
        }
        let offset = self.offsets.entry(sensor.to_owned()).or_default();
        *offset += (goal - *offset) * (secs / lag).min(1.0);
        *offset
    }

    /// How far a group's gains were scaled down because it was hunting.
    pub(super) fn scale(&self, group: &str) -> Option<f32> {
        self.regulators.get(group).map(|found| found.scale)
    }
}

/// How many degrees cooler a sensor gets per unit of duty, and the time constant
/// in seconds. `None` if the group does nothing for it.
fn response(calibration: &GroupCalibration, sensor: &str) -> Option<(f32, f32)> {
    let effect = calibration
        .effects
        .iter()
        .find(|effect| effect.sensor == sensor && effect.is_measurable())?;
    let span = calibration.high - calibration.low;
    if span <= 0.0 {
        return None;
    }
    let lag = effect.lag_secs.unwrap_or(USUAL_LAG);
    Some((effect.cooler / span, lag.clamp(*LAGS.start(), *LAGS.end())))
}

/// Whether a group does anything for the parts it is meant to cool.
pub(super) fn can_help(group: &GroupState, calibration: &GroupCalibration) -> bool {
    let mut cools = group.cools.iter();
    cools.any(|edge| response(calibration, &edge.sensor).is_some())
}

/// A part that a group cools, as its regulator sees it.
#[derive(Debug, Clone)]
struct Part {
    /// The sensor's name.
    name: String,
    /// Its temperature.
    temperature: f32,
    /// Where to keep it.
    setpoint: f32,
    /// Where only full airflow will do.
    ceiling: f32,
    /// Degrees per unit of duty.
    gain: f32,
    /// Time constant in seconds.
    lag: f32,
}

/// The parts that a group is meant to cool and can.
fn parts(
    state: &DaemonState,
    group: &GroupState,
    calibration: &GroupCalibration,
    temperatures: &BTreeMap<String, f32>,
) -> Vec<Part> {
    let listed = |sensor: &&SensorState| group.cools.iter().any(|edge| edge.sensor == sensor.name);
    let sensors = state.sensors.iter().filter(listed);
    sensors
        .filter_map(|sensor| {
            let (gain, lag) = response(calibration, &sensor.name)?;
            Some(Part {
                name: sensor.name.clone(),
                temperature: *temperatures.get(&sensor.name)?,
                setpoint: f32::midpoint(sensor.target, sensor.ceiling),
                ceiling: sensor.ceiling,
                gain,
                lag,
            })
        })
        .collect()
}

/// A PI loop for one group of fans.
///
/// It has no derivative term: that reacts to how fast a temperature changes, and
/// a CPU's jumps by 20 °C in a second without needing any more airflow.
#[derive(Debug)]
struct Regulator {
    /// The duty now.
    position: f32,
    /// Where it is going.
    goal: f32,
    /// The integral of each part's error, as a duty.
    integrals: BTreeMap<String, f32>,
    /// Average temperatures.
    averages: BTreeMap<String, f32>,
    /// Factor on all gains, lowered when it hunts.
    scale: f32,
    /// Whether the last movement was up.
    rising: Option<bool>,
    /// Whether it moved in the last tick.
    moving: bool,
    /// When it changed direction within the last hour.
    reversals: VecDeque<u64>,
    /// When the factor changed last.
    scaled_at: u64,
}

impl Regulator {
    /// Start from a duty.
    fn at(duty: f32) -> Self {
        Self {
            position: duty,
            goal: duty,
            integrals: BTreeMap::new(),
            averages: BTreeMap::new(),
            scale: 1.0,
            rising: None,
            moving: false,
            reversals: VecDeque::new(),
            scaled_at: 0,
        }
    }

    /// Move for `secs` seconds.
    fn step(
        &mut self,
        parts: &[Part],
        (floor, ceiling): (f32, f32),
        secs: f32,
        at_ms: u64,
    ) -> Move {
        let mut wanted = floor;
        let mut outputs = Vec::with_capacity(parts.len());
        for part in parts {
            let average = self
                .averages
                .entry(part.name.clone())
                .or_insert(part.temperature);
            *average += (part.temperature - *average) * (secs / AVERAGE).min(1.0);
            let error = *average - part.setpoint;
            // The textbook rule for a part that answers with one time constant.
            let proportional = (1.0 / (PATIENCE * part.gain)).min(MAX_GAIN) * self.scale;
            let start = self.position;
            let integral = self
                .integrals
                .entry(part.name.clone())
                .or_insert(start - proportional * error);
            if error.abs() > TOLERANCE {
                *integral += proportional / part.lag * error * secs;
            }
            let output = proportional * error + *integral;
            wanted = wanted.max(output);
            outputs.push((part, output));
        }
        wanted = wanted.min(ceiling);
        // Only the most demanding part decides. The others' integrals follow, or
        // they would wind up while they wait. They also follow fans that still run
        // faster, as after an emergency: the parts are cooler because of it, which
        // must not look as if less would do.
        let actual = wanted.max(self.position);
        for (part, output) in outputs {
            if let Some(integral) = self.integrals.get_mut(&part.name) {
                *integral += (actual - output) * (secs / (PATIENCE * part.lag)).min(1.0);
            }
        }

        let emergency = parts.iter().any(|part| part.temperature >= part.ceiling);
        if emergency {
            self.goal = ceiling;
        } else if (wanted - self.goal).abs() >= DEADBAND || wanted <= floor || wanted >= ceiling {
            self.goal = wanted;
        }
        let distance = self.goal - self.position;
        if distance == 0.0 {
            self.moving = false;
            return Move {
                duty: self.position,
                changed: false,
                started: false,
                turned: false,
            };
        }
        let rate = match (emergency, distance > 0.0) {
            (true, _) => EMERGENCY,
            (false, true) => RISE,
            (false, false) => FALL,
        };
        let turned = self.turn(distance > 0.0, at_ms);
        let started = turned || !std::mem::replace(&mut self.moving, true);
        let step = (rate * secs).min(distance.abs());
        self.position = if step < distance.abs() {
            self.position + step.copysign(distance)
        } else {
            self.goal
        };
        Move {
            duty: self.position,
            changed: true,
            started,
            turned,
        }
    }

    /// Note the direction, and calm down if it changes too often. Returns whether
    /// it did.
    fn turn(&mut self, rising: bool, at_ms: u64) -> bool {
        let turned = self
            .rising
            .replace(rising)
            .is_some_and(|last| last != rising);
        if turned {
            self.reversals.push_back(at_ms);
        }
        let old = |at: &u64| at_ms.saturating_sub(*at) > HOUR_MS;
        while self.reversals.front().is_some_and(old) {
            self.reversals.pop_front();
        }
        if self.reversals.len() > HUNTING {
            self.scale = (self.scale / 2.0).max(MIN_SCALE);
            self.scaled_at = at_ms;
            self.reversals.clear();
        } else if self.scale < 1.0 && at_ms.saturating_sub(self.scaled_at) > FORGIVE_MS {
            // It may have been the load that came and went.
            self.scale = (self.scale * 2.0).min(1.0);
            self.scaled_at = at_ms;
        }
        turned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::sample_state;
    use crate::tuning::Effect;
    use crate::types::GroupId;

    /// A part in a case, heated by a load and cooled by the fans.
    struct Case {
        /// How many degrees the fans take off at full duty.
        gain: f32,
        /// Time constant in seconds.
        lag: f32,
        /// Temperature without airflow from the fans.
        heat: f32,
    }

    /// Let a regulator that believes in `gain` drive a case for an hour, with
    /// noise and a load that comes and goes. Returns the regulator, the
    /// temperatures and the duties of the last half hour.
    fn drive(case: &Case, gain: f32) -> (Regulator, Vec<f32>, Vec<f32>) {
        let mut regulator = Regulator::at(0.25);
        let (mut temperature, mut duty) = (case.heat - 5.0, 0.25);
        let (mut temperatures, mut duties) = (Vec::new(), Vec::new());
        for second in 0..3_600_u32 {
            let spike = if second % 300 < 5 { 12.0 } else { 0.0 };
            let goal = case.heat - case.gain * duty;
            temperature += (goal - temperature) / case.lag;
            let part = Part {
                name: "cpu".to_owned(),
                temperature: temperature + spike,
                setpoint: 78.0,
                ceiling: 95.0,
                gain,
                lag: case.lag,
            };
            duty = regulator
                .step(&[part], (0.25, 1.0), 1.0, u64::from(second) * 1_000)
                .duty;
            if second > 1_800 {
                temperatures.push(temperature);
                duties.push(duty);
            }
        }
        (regulator, temperatures, duties)
    }

    fn spread(values: &[f32]) -> f32 {
        let highest = values.iter().copied().fold(f32::MIN, f32::max);
        highest - values.iter().copied().fold(f32::MAX, f32::min)
    }

    #[test]
    fn it_settles_in_any_kind_of_case() {
        let cases = [
            (
                "open",
                Case {
                    gain: 25.0,
                    lag: 40.0,
                    heat: 92.0,
                },
            ),
            (
                "enclosed",
                Case {
                    gain: 40.0,
                    lag: 240.0,
                    heat: 98.0,
                },
            ),
            (
                "weak",
                Case {
                    gain: 6.0,
                    lag: 90.0,
                    heat: 81.0,
                },
            ),
        ];
        for (name, case) in cases {
            let (regulator, temperatures, duties) = drive(&case, case.gain);
            let last = temperatures[temperatures.len() - 1];
            assert!((last - 78.0).abs() < 3.0, "{name}: {last} °C");
            assert!(spread(&duties) < 0.15, "{name}: {}", spread(&duties));
            let turns = regulator.reversals.len();
            assert!(turns <= HUNTING / 2, "{name} turned {turns} times");
        }
    }

    #[test]
    fn it_settles_although_the_calibration_is_off() {
        let case = Case {
            gain: 25.0,
            lag: 60.0,
            heat: 92.0,
        };
        for believed in [8.0, 75.0] {
            let (_, temperatures, duties) = drive(&case, believed);
            let last = temperatures[temperatures.len() - 1];
            assert!((last - 78.0).abs() < 4.0, "{believed}: {last} °C");
            assert!(spread(&duties) < 0.25, "{believed}: {}", spread(&duties));
        }
    }

    #[test]
    fn it_calms_down_when_it_hunts() {
        let mut regulator = Regulator::at(0.5);
        for turn in 0..=HUNTING as u64 + 1 {
            regulator.turn(turn % 2 == 0, turn * 60_000);
        }
        assert_eq!(regulator.scale, 0.5);
        regulator.turn(true, 8 * HOUR_MS);
        assert_eq!(regulator.scale, 1.0, "forgiven");
    }

    #[test]
    fn a_fan_that_does_not_help_is_left_alone() {
        let state = sample_state();
        let effect = |cooler| Effect {
            sensor: "cpu".to_owned(),
            cooler,
            uncertainty: 0.5,
            lag_secs: Some(40.0),
        };
        let calibration = |cooler| GroupCalibration {
            id: GroupId::from("front"),
            at_ms: 0,
            low: 0.25,
            high: 0.75,
            low_rpm: None,
            high_rpm: None,
            effects: vec![effect(cooler)],
        };
        let mut shadow = Shadow::default();
        let useless = [("front".to_owned(), calibration(0.1))].into();
        assert!(shadow.step(&state, &useless, 1.0).moves.is_empty());

        // One that does is asked for something, and the prediction follows.
        let useful = [("front".to_owned(), calibration(5.0))].into();
        for _ in 0..600 {
            shadow.step(&state, &useful, 1.0);
        }
        let found = shadow.step(&state, &useful, 1.0);
        let (duty, cpu) = (found.moves["front"].duty, found.temperatures["cpu"]);
        // The sample is above the set point and its fans run at 50 %.
        assert!(duty > 0.6, "{duty}");
        assert!((cpu - (81.5 - 10.0 * (duty - 0.5))).abs() < 0.5, "{cpu}");
    }
}
