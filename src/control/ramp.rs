//! [`Ramp`] — moves a fan group's duty slowly, then leaves it alone.

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use crate::types::DutyCycle;

/// How a group's duty may move.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// PWM steps per second.
    pub normal: f32,
    /// PWM steps per second once a sensor is past its ceiling.
    pub emergency: f32,
    /// How long to rest after a movement ends.
    pub dwell: Duration,
}

/// A fan group's duty over time.
///
/// A movement runs all the way to what is demanded, and only then is there a
/// dwell. People notice a fan starting to change far more than how far it goes,
/// so one long ramp is quieter than many short ones.
#[derive(Debug, Clone, PartialEq)]
pub struct Ramp {
    /// The duty, kept fractional so that a rate below one step per tick still
    /// adds up.
    position: f32,
    /// What it is doing.
    motion: Motion,
}

/// Whether a duty is moving.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Motion {
    /// At rest since then, or with no dwell to respect.
    Resting(Option<Instant>),
    /// Getting faster.
    Rising,
    /// Getting slower.
    Falling,
}

impl Ramp {
    /// A duty that is at rest and free to move.
    #[must_use]
    pub fn resting_at(duty: DutyCycle) -> Self {
        Self {
            position: f32::from(duty.0),
            motion: Motion::Resting(None),
        }
    }

    /// The duty now.
    #[must_use]
    pub fn duty(&self) -> DutyCycle {
        DutyCycle(self.position.round().clamp(0.0, 255.0) as u8)
    }

    /// Whether the duty is on its way somewhere.
    #[must_use]
    pub fn is_moving(&self) -> bool {
        !matches!(self.motion, Motion::Resting(_))
    }

    /// Which way the duty is going: up if `Greater`, down if `Less`.
    #[must_use]
    pub fn direction(&self) -> Ordering {
        match self.motion {
            Motion::Rising => Ordering::Greater,
            Motion::Falling => Ordering::Less,
            Motion::Resting(_) => Ordering::Equal,
        }
    }

    /// How much of the dwell is left.
    #[must_use]
    pub fn rest_left(&self, dwell: Duration, now: Instant) -> Duration {
        match self.motion {
            Motion::Resting(Some(since)) => {
                dwell.saturating_sub(now.saturating_duration_since(since))
            }
            _ => Duration::ZERO,
        }
    }

    /// Move towards `demand` for `elapsed_secs`.
    ///
    /// Turning round counts as a new movement, so it waits for the dwell. An
    /// emergency ignores the dwell, and never lowers the duty.
    pub fn advance(
        &mut self,
        demand: DutyCycle,
        pace: &Pace,
        elapsed_secs: f32,
        now: Instant,
        emergency: bool,
    ) {
        let mut goal = f32::from(demand.0);
        let rate = if emergency {
            goal = goal.max(self.position);
            pace.emergency
        } else {
            pace.normal
        };
        let wanted = if goal > self.position {
            Motion::Rising
        } else if goal < self.position {
            Motion::Falling
        } else {
            self.rest(now);
            return;
        };
        let allowed = emergency
            || match self.motion {
                Motion::Resting(None) => true,
                Motion::Resting(Some(since)) => now.saturating_duration_since(since) >= pace.dwell,
                current => current == wanted,
            };
        if !allowed {
            self.rest(now);
            return;
        }
        self.motion = wanted;
        let step = (rate * elapsed_secs).max(0.0);
        if (goal - self.position).abs() <= step {
            self.position = goal;
            self.rest(now);
        } else {
            self.position += step.copysign(goal - self.position);
        }
    }

    /// Come to rest, unless resting already.
    fn rest(&mut self, now: Instant) {
        if self.is_moving() {
            self.motion = Motion::Resting(Some(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const PACE: Pace = Pace {
        normal: 2.0,
        emergency: 50.0,
        dwell: Duration::from_secs(30),
    };

    /// Advance for some seconds at one demand, returning the duty at each.
    fn run(ramp: &mut Ramp, start: &mut Instant, demand: u8, seconds: u64) -> Vec<u8> {
        (0..seconds)
            .map(|_| {
                *start += Duration::from_secs(1);
                ramp.advance(DutyCycle(demand), &PACE, 1.0, *start, false);
                ramp.duty().0
            })
            .collect()
    }

    #[test]
    fn a_ramp_finishes_before_it_dwells() {
        let (mut ramp, mut now) = (Ramp::resting_at(DutyCycle(60)), Instant::now());
        assert_eq!(run(&mut ramp, &mut now, 70, 5), [62, 64, 66, 68, 70]);
        let dwell = run(&mut ramp, &mut now, 60, 29);
        assert!(dwell.iter().all(|duty| *duty == 70), "{dwell:?}");
        assert_eq!(run(&mut ramp, &mut now, 60, 2), [68, 66]);
    }

    #[test]
    fn a_ramp_follows_a_demand_that_keeps_growing() {
        let (mut ramp, mut now) = (Ramp::resting_at(DutyCycle(60)), Instant::now());
        run(&mut ramp, &mut now, 70, 3);
        assert_eq!(run(&mut ramp, &mut now, 80, 3), [68, 70, 72]);
    }

    #[test]
    fn turning_round_waits_for_the_dwell() {
        let (mut ramp, mut now) = (Ramp::resting_at(DutyCycle(60)), Instant::now());
        run(&mut ramp, &mut now, 100, 5);
        let resting = run(&mut ramp, &mut now, 60, 30);
        assert!(resting.iter().all(|duty| *duty == 70), "{resting:?}");
        assert_eq!(run(&mut ramp, &mut now, 60, 1), [68]);
    }

    #[test]
    fn an_emergency_ignores_the_dwell_and_never_slows_a_fan() {
        let (mut ramp, mut now) = (Ramp::resting_at(DutyCycle(60)), Instant::now());
        run(&mut ramp, &mut now, 62, 2);
        ramp.advance(DutyCycle(255), &PACE, 1.0, now, true);
        assert_eq!(ramp.duty(), DutyCycle(112));
        ramp.advance(DutyCycle(60), &PACE, 1.0, now, true);
        assert_eq!(ramp.duty(), DutyCycle(112));
    }

    proptest! {
        /// Rounding every tick once froze any ramp slower than half a step.
        #[test]
        fn every_accepted_rate_and_interval_arrives_on_time(
            rate in 0.01_f32..300.0,
            interval_ms in 100_u64..=2_000,
            emergency in proptest::bool::ANY,
        ) {
            let pace = Pace { normal: rate, emergency: rate, dwell: PACE.dwell };
            let interval = Duration::from_millis(interval_ms);
            let (mut ramp, mut now) = (Ramp::resting_at(DutyCycle(60)), Instant::now());
            // Ten steps of duty, and a little for rounding.
            let ticks = (10.0 / rate / interval.as_secs_f32() * 1.01).ceil() as u32 + 1;
            for _ in 0..ticks {
                now += interval;
                ramp.advance(DutyCycle(70), &pace, interval.as_secs_f32(), now, emergency);
            }
            prop_assert_eq!(ramp.duty(), DutyCycle(70));
        }

        #[test]
        fn a_step_is_bounded_and_never_passes_the_demand(
            from in 0_u8..=255,
            demand in 0_u8..=255,
            elapsed in 0.0_f32..30.0,
        ) {
            let mut ramp = Ramp::resting_at(DutyCycle(from));
            ramp.advance(DutyCycle(demand), &PACE, elapsed, Instant::now(), false);
            let duty = ramp.duty().0;
            prop_assert!(duty >= from.min(demand) && duty <= from.max(demand));
            prop_assert!(f32::from(duty.abs_diff(from)) <= PACE.normal * elapsed + 1.0);
        }
    }
}
