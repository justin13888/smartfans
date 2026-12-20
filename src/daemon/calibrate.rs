//! [`CalibrationJob`] — tries each fan group at two speeds and sees what cools.
//!
//! It only proposes duties, inside each group's floor and ceiling. The safety
//! monitor keeps watching, and the job ends as soon as anything gets warm enough
//! to need the fans.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::control::{ControllerState, Pace, Ramp};
use crate::ipc::CalibrationState;
use crate::tuning::{GroupCalibration, Readings, effect};
use crate::types::{DutyCycle, GroupId, Rpm, SensorId, SensorReadings, unix_millis_now};

/// How long to hold each duty if nobody says otherwise. Disks and memory take
/// minutes to settle.
const DEFAULT_HOLD: Duration = Duration::from_secs(300);
/// Holds that make sense, in seconds.
const HOLD_SECS: std::ops::RangeInclusive<u32> = 60..=1_800;
/// Share of the way from floor to ceiling for the higher duty.
const HIGH: f32 = 0.7;
/// The same for the groups whose turn it is not. They must not change meanwhile.
const OTHERS: f32 = 0.3;
/// Consecutive failed reads that end the job.
const MAX_MISSES: u32 = 3;
/// Low, high, and low again, so that a drifting load cancels out.
const PHASES: usize = 3;

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Every group was measured.
    Done,
    /// It had to stop, for this reason.
    Aborted(String),
}

/// A group to measure.
#[derive(Debug)]
struct Subject {
    /// The group.
    id: GroupId,
    /// The lower duty.
    low: DutyCycle,
    /// The higher duty.
    high: DutyCycle,
}

/// A calibration in progress.
#[derive(Debug)]
pub(crate) struct CalibrationJob {
    /// The groups to measure, one after the other.
    subjects: Vec<Subject>,
    /// How every group moves, and where it is.
    ramps: HashMap<GroupId, (Ramp, Pace)>,
    /// What every group runs at while it is not its turn.
    resting: HashMap<GroupId, DutyCycle>,
    /// Every sensor: its name, its ID and the temperature that ends the job.
    sensors: Vec<(String, SensorId, f32)>,
    /// How long to hold each duty.
    hold: Duration,
    /// Which group is being measured.
    subject: usize,
    /// Which phase it is in.
    phase: usize,
    /// When this phase began.
    began: Instant,
    /// When the job last moved the fans.
    moved: Instant,
    /// Readings so far for this group, by sensor and phase.
    readings: Vec<[Readings; PHASES]>,
    /// Fan speeds at the end of each phase.
    speeds: [Option<Rpm>; PHASES],
    /// Consecutive ticks on which some sensor could not be read.
    misses: u32,
    /// Whether somebody asked to stop.
    cancelled: bool,
}

impl CalibrationJob {
    /// Plan to measure `groups`, or every group if empty.
    ///
    /// # Errors
    ///
    /// Returns the reason, for people, if this is not possible now.
    pub(crate) fn start(
        groups: &[GroupId],
        hold_secs: Option<u32>,
        config: &Config,
        control: &ControllerState,
        readings: &SensorReadings,
        now: Instant,
    ) -> Result<Self, String> {
        if let Some(secs) = hold_secs
            && !HOLD_SECS.contains(&secs)
        {
            return Err(format!("hold {secs} s is not between 60 and 1800"));
        }
        let hold = hold_secs.map_or(DEFAULT_HOLD, |secs| Duration::from_secs(secs.into()));
        if let Some(unknown) = groups
            .iter()
            .find(|id| !config.fan_groups.contains_key(*id))
        {
            return Err(format!("fan group '{unknown}' not found"));
        }
        let sensors: Vec<_> = config
            .cooled_sensors()
            .map(|(name, sensor)| {
                let end = sensor.thresholds().ceiling.0;
                (name.clone(), sensor.spec.id.clone(), end)
            })
            .collect();
        if let Some(trouble) = trouble(&sensors, readings) {
            return Err(format!("{trouble}, so this is not a good time"));
        }

        let mut job = Self {
            subjects: Vec::new(),
            ramps: HashMap::new(),
            resting: HashMap::new(),
            readings: vec![Default::default(); sensors.len()],
            sensors,
            hold,
            subject: 0,
            phase: 0,
            began: now,
            moved: now,
            speeds: [None; PHASES],
            misses: 0,
            cancelled: false,
        };
        for (id, group) in &config.fan_groups {
            let band = f32::from(group.ceiling.0 - group.floor.0);
            let at = |share: f32| DutyCycle(group.floor.0 + (band * share).round() as u8);
            let running = control.duty(id).unwrap_or(group.floor);
            let pace = Pace {
                normal: group.slew_emergency,
                emergency: group.slew_emergency,
                dwell: Duration::ZERO,
            };
            job.ramps
                .insert(id.clone(), (Ramp::resting_at(running), pace));
            job.resting.insert(id.clone(), running.max(at(OTHERS)));
            if groups.is_empty() || groups.contains(id) {
                job.subjects.push(Subject {
                    id: id.clone(),
                    low: group.floor,
                    high: at(HIGH),
                });
            }
        }
        Ok(job)
    }

    /// How long it takes altogether.
    pub(crate) fn total(&self) -> Duration {
        self.hold * (self.subjects.len() * PHASES) as u32
    }

    /// Stop at the next tick.
    pub(crate) fn cancel(&mut self) {
        self.cancelled = true;
    }

    /// Take in a tick's readings and the speeds that belong to them. Returns what
    /// was measured when a group is finished, and whether the job is over.
    pub(crate) fn record(
        &mut self,
        readings: &SensorReadings,
        speeds: &HashMap<GroupId, Option<Rpm>>,
        now: Instant,
    ) -> (Option<GroupCalibration>, Option<Ended>) {
        if self.cancelled {
            return (None, Some(Ended::Aborted("it was cancelled".to_owned())));
        }
        let unreadable = |(_, id, _): &(String, SensorId, f32)| !readings.contains_key(id);
        self.misses = if self.sensors.iter().any(unreadable) {
            self.misses + 1
        } else {
            0
        };
        let hot = self.sensors.iter().any(|(_, id, end)| {
            let reading = readings.get(id);
            reading.is_some_and(|reading| reading.value.0 >= *end)
        });
        if (hot || self.misses >= MAX_MISSES)
            && let Some(reason) = trouble(&self.sensors, readings)
        {
            return (None, Some(Ended::Aborted(reason)));
        }

        let at = now.saturating_duration_since(self.began);
        for ((_, id, _), phases) in self.sensors.iter().zip(&mut self.readings) {
            if let Some(reading) = readings.get(id) {
                phases[self.phase].push((at, reading.value.0));
            }
        }
        if let Some(subject) = self.subjects.get(self.subject) {
            self.speeds[self.phase] = speeds.get(&subject.id).copied().flatten();
        }
        if at < self.hold {
            return (None, None);
        }
        self.began = now;
        self.phase += 1;
        if self.phase < PHASES {
            return (None, None);
        }
        let measured = self.conclude();
        self.phase = 0;
        self.subject += 1;
        self.readings = vec![Default::default(); self.sensors.len()];
        self.speeds = [None; PHASES];
        let ended = (self.subject >= self.subjects.len()).then_some(Ended::Done);
        (measured, ended)
    }

    /// Where every group should be now, on its way to where it is wanted.
    pub(crate) fn duties(&mut self, now: Instant) -> HashMap<GroupId, DutyCycle> {
        let elapsed = now.saturating_duration_since(self.moved).as_secs_f32();
        self.moved = now;
        let subject = self.subjects.get(self.subject);
        let mut duties = HashMap::new();
        for (id, (ramp, pace)) in &mut self.ramps {
            let goal = match subject {
                Some(subject) if subject.id == *id && self.phase == 1 => subject.high,
                Some(subject) if subject.id == *id => subject.low,
                _ => self.resting.get(id).copied().unwrap_or(DutyCycle::MAX),
            };
            ramp.advance(goal, pace, elapsed, now, false);
            duties.insert(id.clone(), ramp.duty());
        }
        duties
    }

    /// Progress, for clients.
    pub(crate) fn describe(&self, now: Instant) -> Option<CalibrationState> {
        let subject = self.subjects.get(self.subject)?;
        let done = self.subject * PHASES + self.phase;
        let spent = self.hold * done as u32 + now.saturating_duration_since(self.began);
        Some(CalibrationState {
            group: subject.id.clone(),
            high: self.phase == 1,
            step: done as u32 + 1,
            steps: (self.subjects.len() * PHASES) as u32,
            secs_left: self.total().saturating_sub(spent).as_secs(),
        })
    }

    /// Work out what the group under test does.
    fn conclude(&self) -> Option<GroupCalibration> {
        let subject = self.subjects.get(self.subject)?;
        let sensors = self.sensors.iter().zip(&self.readings);
        let mut effects: Vec<_> = sensors
            .filter_map(|((name, _, _), phases)| effect(name, phases, self.hold))
            .collect();
        effects.sort_by(|a, b| b.cooler.total_cmp(&a.cooler));
        Some(GroupCalibration {
            id: subject.id.clone(),
            at_ms: unix_millis_now(),
            low: subject.low.as_fraction(),
            high: subject.high.as_fraction(),
            low_rpm: self.speeds[0].map(|rpm| rpm.0),
            high_rpm: self.speeds[1].map(|rpm| rpm.0),
            effects,
        })
    }
}

/// Why the fans are needed for something else, if they are.
fn trouble(sensors: &[(String, SensorId, f32)], readings: &SensorReadings) -> Option<String> {
    sensors
        .iter()
        .find_map(|(name, id, end)| match readings.get(id) {
            None => Some(format!("{name} cannot be read")),
            Some(reading) if reading.value.0 >= *end => {
                Some(format!("{name} is at {:.0} °C", reading.value.0))
            }
            Some(_) => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::types::{Celsius, SensorReading};

    const CONFIG: &str = r#"
[sensors]
cpu = { id = "k10temp:Tctl", limit_c = 95 }
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
[[fan_group]]
id = "rear"
channels = [{ hwmon = "nct6798", pwm = 2 }]
cools = ["cpu"]
"#;

    fn at(celsius: f32) -> SensorReadings {
        let id = SensorId::from("k10temp:Tctl");
        let reading = SensorReading {
            id: id.clone(),
            value: Celsius(celsius),
            timestamp_ms: 0,
        };
        [(id, reading)].into()
    }

    fn start(celsius: f32, hold: u32, now: Instant) -> Result<CalibrationJob, String> {
        let config = config::parse(CONFIG).expect("config");
        let control = ControllerState::initial(&config);
        CalibrationJob::start(&[], Some(hold), &config, &control, &at(celsius), now)
    }

    /// Only the front fans cool anything. They are the first group.
    #[test]
    fn it_tells_the_fan_that_helps_from_the_one_that_does_not() {
        let mut now = Instant::now();
        let mut job = start(60.0, 60, now).expect("start");
        assert_eq!(job.total(), Duration::from_secs(360));
        let (mut measured, mut temperature) = (Vec::new(), 60.0);
        let ended = loop {
            now += Duration::from_secs(1);
            let front = job.duties(now)[&GroupId::from("front")];
            let goal = 60.0 - 10.0 * (f32::from(front.0) - 60.0) / 137.0;
            temperature += (goal - temperature) / 8.0;
            let (found, ended) = job.record(&at(temperature), &HashMap::new(), now);
            measured.extend(found);
            if let Some(ended) = ended {
                break ended;
            }
        };
        assert_eq!(ended, Ended::Done);
        let [front, rear] = &measured[..] else {
            panic!("{measured:?}");
        };
        assert!((front.effects[0].cooler - 10.0).abs() < 0.5, "{front:?}");
        assert!(front.effects[0].is_measurable());
        assert!(!rear.effects[0].is_measurable(), "{rear:?}");
    }

    #[test]
    fn heat_a_lost_sensor_or_the_user_end_it() {
        let now = Instant::now();
        assert!(start(88.0, 60, now).is_err(), "too hot to start");

        let mut job = start(60.0, 60, now).expect("start");
        let (_, ended) = job.record(&at(87.0), &HashMap::new(), now);
        assert!(matches!(ended, Some(Ended::Aborted(why)) if why.contains("87 °C")));

        let mut job = start(60.0, 60, now).expect("start");
        let blind = SensorReadings::new();
        assert_eq!(job.record(&blind, &HashMap::new(), now).1, None, "one miss");
        job.record(&blind, &HashMap::new(), now);
        let (_, ended) = job.record(&blind, &HashMap::new(), now);
        assert!(matches!(ended, Some(Ended::Aborted(why)) if why.contains("cannot be read")));

        let mut job = start(60.0, 60, now).expect("start");
        job.cancel();
        assert!(job.record(&at(60.0), &HashMap::new(), now).1.is_some());
    }

    #[test]
    fn no_group_leaves_its_band() {
        let mut now = Instant::now();
        let mut job = start(60.0, 60, now).expect("start");
        for _ in 0..360 {
            now += Duration::from_secs(1);
            for (id, duty) in job.duties(now) {
                assert!((60..=255).contains(&duty.0), "{id} at {duty}");
            }
            job.record(&at(60.0), &HashMap::new(), now);
        }
    }
}
