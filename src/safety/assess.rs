//! [`Assessor`] — decides what is wrong, given what the control loop reports.

use std::collections::HashMap;
use std::time::Instant;

use crate::types::{DutyCycle, GroupId, Rpm};

use super::{Fault, Heartbeat, SafetyConfig};

/// Duty above which a fan is expected to turn.
const SPINNING_DUTY: DutyCycle = DutyCycle(40);

/// Judges heartbeats. Does no I/O and reads no clock.
#[derive(Debug)]
pub struct Assessor {
    /// Thresholds.
    config: SafetyConfig,
    /// When each currently motionless fan stopped.
    stalled_since: HashMap<GroupId, Instant>,
}

impl Assessor {
    /// Create an assessor.
    #[must_use]
    pub fn new(config: SafetyConfig) -> Self {
        Self {
            config,
            stalled_since: HashMap::new(),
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

    /// Return the most serious fault in a heartbeat.
    pub fn assess(&mut self, heartbeat: &Heartbeat) -> Option<Fault> {
        let stalls = self.stalls(heartbeat);
        self.hard_limits(heartbeat)
            .chain(self.lost_sensors(heartbeat))
            .chain(stalls)
            .max_by_key(Fault::severity)
    }

    /// Return a fault if the loop has been silent too long.
    #[must_use]
    pub fn silence(&self, last_heartbeat: Instant, now: Instant) -> Option<Fault> {
        let silent = now.saturating_duration_since(last_heartbeat);
        (silent > self.config.heartbeat_timeout).then_some(Fault::LoopSilent(silent))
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
    use crate::safety::Severity;
    use crate::types::{Celsius, SensorId};
    use std::time::Duration;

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

    #[test]
    fn reaching_the_hard_limit_is_critical() {
        let now = Instant::now();
        assert_eq!(assessor().assess(&with_temperature(now, 94.9)), None);
        let fault = assessor()
            .assess(&with_temperature(now, 95.0))
            .expect("fault");
        assert_eq!(fault.severity(), Severity::Critical);
    }

    #[test]
    fn a_sensor_is_lost_after_the_configured_misses() {
        let mut heartbeat = Heartbeat::empty(Instant::now());
        heartbeat.sensor_misses.insert(SensorId::from("cpu"), 4);
        assert_eq!(assessor().assess(&heartbeat), None);
        heartbeat.sensor_misses.insert(SensorId::from("cpu"), 5);
        assert!(matches!(
            assessor().assess(&heartbeat),
            Some(Fault::SensorLost { misses: 5, .. })
        ));
    }

    #[test]
    fn a_stall_is_a_warning_and_clears_when_the_fan_turns() {
        let mut assessor = assessor();
        let start = Instant::now();
        let later = start + Duration::from_secs(10);
        assert_eq!(assessor.assess(&with_fan(start, 0, 150)), None);
        let fault = assessor.assess(&with_fan(later, 0, 150)).expect("stalled");
        assert_eq!(fault.severity(), Severity::Warning);
        assert_eq!(assessor.assess(&with_fan(later, 600, 150)), None);
        assert_eq!(assessor.assess(&with_fan(later, 0, 150)), None);
    }

    #[test]
    fn a_fan_at_a_stopping_duty_is_not_stalled() {
        let mut assessor = assessor();
        let start = Instant::now();
        assessor.assess(&with_fan(start, 0, 30));
        let later = start + Duration::from_secs(60);
        assert_eq!(assessor.assess(&with_fan(later, 0, 30)), None);
    }

    #[test]
    fn a_warning_does_not_hide_a_critical_fault() {
        let mut assessor = assessor();
        let start = Instant::now();
        assessor.assess(&with_fan(start, 0, 150));
        let mut both = with_fan(start + Duration::from_secs(30), 0, 150);
        both.sensor_values
            .insert(SensorId::from("cpu"), Celsius(99.0));
        assert!(matches!(
            assessor.assess(&both),
            Some(Fault::HardLimit { .. })
        ));
    }

    #[test]
    fn silence_is_critical_once_past_the_deadline() {
        let assessor = assessor();
        let last = Instant::now();
        assert_eq!(assessor.silence(last, last + Duration::from_secs(5)), None);
        let fault = assessor
            .silence(last, last + Duration::from_secs(6))
            .expect("silent");
        assert_eq!(fault.severity(), Severity::Critical);
    }

    #[test]
    fn new_limits_apply_to_the_next_heartbeat() {
        let mut assessor = assessor();
        let now = Instant::now();
        assert_eq!(assessor.assess(&with_temperature(now, 85.0)), None);
        assessor.reconfigure(SafetyConfig {
            hard_limits: HashMap::from([(SensorId::from("cpu"), Celsius(80.0))]),
            ..SafetyConfig::default()
        });
        assert!(assessor.assess(&with_temperature(now, 85.0)).is_some());
    }
}
