//! [`Assessor`] — decides what is wrong, given what the control loop reports.

use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::types::{DutyCycle, GroupId, PwmChannel, Rpm};

use super::{Fault, Heartbeat, SafetyConfig};

/// Duty above which a fan is expected to turn.
pub(crate) const SPINNING_DUTY: DutyCycle = DutyCycle(40);

/// A rise in duty, of 255, that any working fan answers with more speed.
const NOTICEABLE_RISE: u8 = 64;
/// Bad writes to one channel within [`BAD_WRITE_WINDOW`] that mean we have
/// lost it.
const MAX_BAD_WRITES: usize = 5;
/// How long a bad write is held against a channel.
const BAD_WRITE_WINDOW: Duration = Duration::from_secs(60);

/// Judges heartbeats. Does no I/O and reads no clock.
#[derive(Debug)]
pub struct Assessor {
    /// Thresholds.
    config: SafetyConfig,
    /// When each currently motionless fan stopped.
    stalled_since: HashMap<GroupId, Instant>,
    /// Where each fan last responded to its duty.
    responses: HashMap<GroupId, Response>,
    /// When each channel's recent bad writes happened.
    bad_writes: HashMap<PwmChannel, VecDeque<Instant>>,
}

/// A fan's speed at some duty, for comparison with later ones.
#[derive(Debug, Clone, Copy)]
struct Response {
    /// The duty.
    duty: DutyCycle,
    /// The speed it gave.
    rpm: Rpm,
    /// When the duty had risen enough that the fan should have followed.
    raised_at: Option<Instant>,
}

impl Assessor {
    /// Create an assessor.
    #[must_use]
    pub fn new(config: SafetyConfig) -> Self {
        Self {
            config,
            stalled_since: HashMap::new(),
            responses: HashMap::new(),
            bad_writes: HashMap::new(),
        }
    }

    /// The thresholds in force.
    #[must_use]
    pub fn config(&self) -> &SafetyConfig {
        &self.config
    }

    /// Replace the thresholds, keeping what has been observed so far.
    pub fn reconfigure(&mut self, config: SafetyConfig) {
        self.config = config;
    }

    /// Return every fault in a heartbeat, the most serious first.
    pub fn assess(&mut self, heartbeat: &Heartbeat) -> Vec<Fault> {
        let stalls = self.stalls(heartbeat);
        let unresponsive = self.unresponsive(heartbeat);
        let lost_control = self.lost_control(heartbeat);
        let mut faults: Vec<_> = self
            .hard_limits(heartbeat)
            .chain(self.lost_sensors(heartbeat))
            .chain(lost_control)
            .chain(self.lost_tachs(heartbeat))
            .chain(unresponsive)
            .chain(stalls)
            .collect();
        // Maps iterate in no particular order, and a list that keeps changing
        // order cannot be read.
        faults.sort_by_cached_key(|fault| (Reverse(fault.severity()), fault.to_string()));
        faults
    }

    /// Tachometers that have stopped answering.
    fn lost_tachs<'a>(&'a self, heartbeat: &'a Heartbeat) -> impl Iterator<Item = Fault> + 'a {
        heartbeat
            .tach_misses
            .iter()
            .filter(|(_, misses)| **misses >= self.config.max_sensor_misses)
            .map(|(group, misses)| Fault::TachLost {
                group: group.clone(),
                misses: *misses,
            })
    }

    /// Sensors at or past their hard limit.
    fn hard_limits<'a>(&'a self, heartbeat: &'a Heartbeat) -> impl Iterator<Item = Fault> + 'a {
        self.config.hard_limits.iter().filter_map(|(id, limit)| {
            let value = heartbeat.sensor_values.get(id)?;
            (value.0 >= limit.0).then(|| Fault::HardLimit {
                id: id.clone(),
                limit: *limit,
                value: *value,
            })
        })
    }

    /// Sensors that have stopped answering.
    fn lost_sensors<'a>(&'a self, heartbeat: &'a Heartbeat) -> impl Iterator<Item = Fault> + 'a {
        heartbeat
            .sensor_misses
            .iter()
            .filter(|(_, misses)| **misses >= self.config.max_sensor_misses)
            .map(|(id, misses)| Fault::SensorLost {
                id: id.clone(),
                misses: *misses,
            })
    }

    /// Channels that something else keeps taking back, or that reject writes.
    fn lost_control(&mut self, heartbeat: &Heartbeat) -> Vec<Fault> {
        for channel in &heartbeat.bad_writes {
            self.bad_writes
                .entry(channel.clone())
                .or_default()
                .push_back(heartbeat.at);
        }
        self.bad_writes.retain(|_, times| {
            times.retain(|at| heartbeat.at.saturating_duration_since(*at) < BAD_WRITE_WINDOW);
            !times.is_empty()
        });
        self.bad_writes
            .iter()
            .filter(|(_, times)| times.len() >= MAX_BAD_WRITES)
            .map(|(channel, times)| Fault::ControlLost {
                channel: channel.clone(),
                faults: times.len(),
            })
            .collect()
    }

    /// Fans whose speed ignores a substantial rise in duty.
    fn unresponsive(&mut self, heartbeat: &Heartbeat) -> Vec<Fault> {
        let mut faults = Vec::new();
        for (group, duty) in &heartbeat.duties {
            // A motionless fan is a stall, not this.
            let Some(Some(rpm)) = heartbeat.tachs.get(group).filter(|t| **t != Some(Rpm(0))) else {
                self.responses.remove(group);
                continue;
            };
            let now = Response {
                duty: *duty,
                rpm: *rpm,
                raised_at: None,
            };
            let last = self.responses.entry(group.clone()).or_insert(now);
            let sped_up = u64::from(rpm.0) * 100 > u64::from(last.rpm.0) * 105;
            if sped_up || *duty <= last.duty {
                *last = now;
            } else if duty.0 - last.duty.0 >= NOTICEABLE_RISE {
                let since = *last.raised_at.get_or_insert(heartbeat.at);
                if heartbeat.at.saturating_duration_since(since) >= self.config.stall_tolerance {
                    faults.push(Fault::Unresponsive {
                        group: group.clone(),
                        from: last.duty,
                        to: *duty,
                    });
                }
            }
        }
        faults
    }

    /// Fans that have been motionless for longer than tolerated.
    fn stalls(&mut self, heartbeat: &Heartbeat) -> Vec<Fault> {
        let mut faults = Vec::new();
        for (group, duty) in &heartbeat.duties {
            let motionless = heartbeat.tachs.get(group) == Some(&Some(Rpm(0)));
            if !motionless || *duty <= SPINNING_DUTY {
                self.stalled_since.remove(group);
                continue;
            }
            let since = *self
                .stalled_since
                .entry(group.clone())
                .or_insert(heartbeat.at);
            if heartbeat.at.saturating_duration_since(since) >= self.config.stall_tolerance {
                faults.push(Fault::Stalled {
                    group: group.clone(),
                    duty: *duty,
                });
            }
        }
        faults
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Severity;
    use crate::types::{Celsius, SensorId};

    /// An assessor with a 95 °C limit on `cpu`.
    fn assessor() -> Assessor {
        Assessor::new(SafetyConfig {
            hard_limits: HashMap::from([(SensorId::from("cpu"), Celsius(95.0))]),
            ..SafetyConfig::default()
        })
    }

    fn with_temperature(at: Instant, value: f32) -> Heartbeat {
        let mut heartbeat = Heartbeat::empty(at);
        heartbeat
            .sensor_values
            .insert(SensorId::from("cpu"), Celsius(value));
        heartbeat
    }

    fn with_fan(at: Instant, rpm: u32, duty: u8) -> Heartbeat {
        let mut heartbeat = Heartbeat::empty(at);
        let group = GroupId::from("front");
        heartbeat.tachs.insert(group.clone(), Some(Rpm(rpm)));
        heartbeat.duties.insert(group, DutyCycle(duty));
        heartbeat
    }

    /// The only fault in a heartbeat.
    fn only(mut faults: Vec<Fault>) -> Option<Fault> {
        assert!(faults.len() <= 1, "{faults:?}");
        faults.pop()
    }

    #[test]
    fn reaching_the_hard_limit_is_critical() {
        let now = Instant::now();
        assert_eq!(assessor().assess(&with_temperature(now, 94.9)), []);
        let fault = only(assessor().assess(&with_temperature(now, 95.0))).expect("fault");
        assert_eq!(fault.severity(), Severity::Critical);
    }

    #[test]
    fn a_sensor_is_lost_after_the_configured_misses() {
        let mut heartbeat = Heartbeat::empty(Instant::now());
        heartbeat.sensor_misses.insert(SensorId::from("cpu"), 4);
        assert_eq!(assessor().assess(&heartbeat), []);
        heartbeat.sensor_misses.insert(SensorId::from("cpu"), 5);
        assert!(matches!(
            only(assessor().assess(&heartbeat)),
            Some(Fault::SensorLost { misses: 5, .. })
        ));
    }

    #[test]
    fn a_stall_is_a_warning_and_clears_when_the_fan_turns() {
        let mut assessor = assessor();
        let start = Instant::now();
        let later = start + Duration::from_secs(10);
        assert_eq!(assessor.assess(&with_fan(start, 0, 150)), []);
        let fault = only(assessor.assess(&with_fan(later, 0, 150))).expect("stalled");
        assert_eq!(fault.severity(), Severity::Warning);
        assert_eq!(assessor.assess(&with_fan(later, 600, 150)), []);
        assert_eq!(assessor.assess(&with_fan(later, 0, 150)), []);
    }

    #[test]
    fn a_fan_at_a_stopping_duty_is_not_stalled() {
        let mut assessor = assessor();
        let start = Instant::now();
        assessor.assess(&with_fan(start, 0, 30));
        let later = start + Duration::from_secs(60);
        assert_eq!(assessor.assess(&with_fan(later, 0, 30)), []);
    }

    #[test]
    fn a_fan_that_ignores_its_duty_is_a_warning() {
        let mut assessor = assessor();
        let start = Instant::now();
        let after = |secs| start + Duration::from_secs(secs);
        assert_eq!(assessor.assess(&with_fan(after(0), 900, 80)), []);
        assert_eq!(assessor.assess(&with_fan(after(1), 910, 160)), []);
        assert!(matches!(
            only(assessor.assess(&with_fan(after(11), 905, 160))),
            Some(Fault::Unresponsive { .. })
        ));
        assert_eq!(assessor.assess(&with_fan(after(12), 1_500, 160)), []);
    }

    #[test]
    fn repeated_bad_writes_are_critical_but_old_ones_are_forgiven() {
        let mut assessor = assessor();
        let start = Instant::now();
        let mut bad_write = |secs| {
            let mut heartbeat = Heartbeat::empty(start + Duration::from_secs(secs));
            heartbeat.bad_writes = vec![PwmChannel::new("/fake/hwmon0", 1)];
            only(assessor.assess(&heartbeat))
        };
        for secs in [0, 30, 60, 90, 120, 121, 122] {
            assert_eq!(bad_write(secs), None);
        }
        let fault = bad_write(123).expect("too many");
        assert!(matches!(fault, Fault::ControlLost { faults: 5, .. }));
        assert_eq!(fault.severity(), Severity::Critical);
    }

    #[test]
    fn every_fault_is_reported_the_worst_first() {
        let mut assessor = assessor();
        let start = Instant::now();
        assessor.assess(&with_fan(start, 0, 150));
        let mut both = with_fan(start + Duration::from_secs(30), 0, 150);
        both.sensor_values
            .insert(SensorId::from("cpu"), Celsius(99.0));
        both.tach_misses.insert(GroupId::from("rear"), 5);
        assert!(matches!(
            assessor.assess(&both)[..],
            [
                Fault::HardLimit { .. },
                Fault::Stalled { .. },
                Fault::TachLost { misses: 5, .. }
            ]
        ));
    }

    #[test]
    fn new_limits_apply_to_the_next_heartbeat() {
        let mut assessor = assessor();
        let now = Instant::now();
        assert_eq!(assessor.assess(&with_temperature(now, 85.0)), []);
        assessor.reconfigure(SafetyConfig {
            hard_limits: HashMap::from([(SensorId::from("cpu"), Celsius(80.0))]),
            ..SafetyConfig::default()
        });
        assert_eq!(assessor.assess(&with_temperature(now, 85.0)).len(), 1);
    }
}
