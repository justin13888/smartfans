//! Pure control filters: hysteresis, slew limiting, and dwell locking.
//!
//! Each filter is a small value type with a single pure method, so the
//! controller's behaviour can be reasoned about and tested one piece at a time.

use std::time::{Duration, Instant};

use crate::types::{Celsius, DutyCycle};

/// Hysteresis filter: the smoothed temperature only updates when the raw
/// reading leaves a deadband around the current smoothed value.
///
/// This prevents small fluctuations (sensor noise) from triggering duty
/// changes.
#[derive(Debug, Clone, Copy)]
pub struct HysteresisFilter {
    /// Full width of the deadband, in degrees Celsius. A reading within
    /// `±(deadband / 2)` of the current smoothed value is ignored.
    pub deadband: f32,
}

impl HysteresisFilter {
    /// Apply the filter: return `raw` if it has left the deadband around
    /// `current`, otherwise return `current` unchanged.
    #[must_use]
    pub fn apply(&self, raw: Celsius, current: Celsius) -> Celsius {
        if (raw.0 - current.0).abs() > self.deadband / 2.0 {
            raw
        } else {
            current
        }
    }
}

/// Slew-rate limiter: caps the maximum per-second change in duty cycle.
///
/// Normal operation uses a slow rate (nearly imperceptible ramps); emergency
/// operation uses a fast rate so a fan group can reach its ceiling quickly.
#[derive(Debug, Clone, Copy)]
pub struct SlewLimiter {
    /// Maximum PWM steps per second in normal operation.
    pub normal_rate: f32,
    /// Maximum PWM steps per second in emergency operation.
    pub emergency_rate: f32,
}

impl SlewLimiter {
    /// Move `current` toward `target` by at most `rate × elapsed_secs` PWM
    /// steps, where `rate` is the emergency rate if `emergency`, else the
    /// normal rate. The result is clamped to `[0, 255]`.
    #[must_use]
    pub fn apply(
        &self,
        current: DutyCycle,
        target: DutyCycle,
        elapsed_secs: f32,
        emergency: bool,
    ) -> DutyCycle {
        let rate = if emergency {
            self.emergency_rate
        } else {
            self.normal_rate
        };
        let max_delta = (rate * elapsed_secs).max(0.0);
        let current_f = f32::from(current.0);
        let target_f = f32::from(target.0);
        let next = if target_f >= current_f {
            (current_f + max_delta).min(target_f)
        } else {
            (current_f - max_delta).max(target_f)
        };
        DutyCycle(next.round().clamp(0.0, 255.0) as u8)
    }
}

/// Minimum dwell lock: prevents a fan group's duty from changing more than
/// once per `min_dwell_secs`, except in an emergency.
#[derive(Debug, Clone, Copy)]
pub struct DwellLock {
    /// Minimum seconds between duty changes under normal conditions.
    pub min_dwell_secs: u32,
}

impl DwellLock {
    /// Return `true` if a duty change is currently permitted.
    ///
    /// A change is allowed when `last_change` is `None` (no change yet), when
    /// at least `min_dwell_secs` have elapsed since it, or when `emergency`.
    #[must_use]
    pub fn may_change(&self, last_change: Option<Instant>, now: Instant, emergency: bool) -> bool {
        if emergency {
            return true;
        }
        match last_change {
            None => true,
            Some(last) => {
                now.saturating_duration_since(last)
                    >= Duration::from_secs(u64::from(self.min_dwell_secs))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn hysteresis_ignores_changes_inside_the_deadband() {
        let filter = HysteresisFilter { deadband: 3.0 };
        // 1.0°C move is within ±1.5°C — smoothed value is unchanged.
        assert_eq!(filter.apply(Celsius(71.0), Celsius(70.0)), Celsius(70.0),);
    }

    #[test]
    fn hysteresis_updates_on_changes_outside_the_deadband() {
        let filter = HysteresisFilter { deadband: 3.0 };
        // 2.0°C move exceeds ±1.5°C — smoothed value jumps to the raw value.
        assert_eq!(filter.apply(Celsius(72.0), Celsius(70.0)), Celsius(72.0),);
    }

    #[test]
    fn slew_respects_the_normal_rate() {
        let limiter = SlewLimiter {
            normal_rate: 2.0,
            emergency_rate: 100.0,
        };
        // 2 steps/sec for 3 sec = 6 steps; target 100 is far, so 50 + 6 = 56.
        assert_eq!(
            limiter.apply(DutyCycle(50), DutyCycle(100), 3.0, false),
            DutyCycle(56),
        );
    }

    #[test]
    fn slew_uses_the_emergency_rate_when_flagged() {
        let limiter = SlewLimiter {
            normal_rate: 2.0,
            emergency_rate: 100.0,
        };
        // 100 steps/sec for 3 sec covers the whole gap; result reaches target.
        assert_eq!(
            limiter.apply(DutyCycle(50), DutyCycle(200), 3.0, true),
            DutyCycle(200),
        );
    }

    #[test]
    fn slew_does_not_overshoot_an_already_reached_target() {
        let limiter = SlewLimiter {
            normal_rate: 2.0,
            emergency_rate: 100.0,
        };
        assert_eq!(
            limiter.apply(DutyCycle(128), DutyCycle(128), 5.0, false),
            DutyCycle(128),
        );
    }

    #[test]
    fn dwell_blocks_changes_within_the_window() {
        let lock = DwellLock { min_dwell_secs: 30 };
        let last = Instant::now();
        let now = last + Duration::from_secs(10);
        assert!(!lock.may_change(Some(last), now, false));
        assert!(lock.may_change(Some(last), now, true)); // emergency bypasses
    }

    #[test]
    fn dwell_allows_changes_after_the_window() {
        let lock = DwellLock { min_dwell_secs: 30 };
        let last = Instant::now();
        let now = last + Duration::from_secs(31);
        assert!(lock.may_change(Some(last), now, false));
    }

    #[test]
    fn dwell_allows_the_first_change() {
        let lock = DwellLock { min_dwell_secs: 30 };
        assert!(lock.may_change(None, Instant::now(), false));
    }

    proptest! {
        #[test]
        fn slew_change_is_bounded_by_rate(
            current in 0_u8..=255,
            target in 0_u8..=255,
            elapsed in 0.0_f32..30.0,
            emergency in proptest::bool::ANY,
        ) {
            let limiter = SlewLimiter { normal_rate: 2.0, emergency_rate: 60.0 };
            let result = limiter.apply(
                DutyCycle(current),
                DutyCycle(target),
                elapsed,
                emergency,
            );
            let rate = if emergency { 60.0 } else { 2.0 };
            let bound = rate * elapsed + 1.0; // +1 absorbs rounding
            let delta = (f32::from(result.0) - f32::from(current)).abs();
            prop_assert!(
                delta <= bound,
                "delta {delta} exceeded bound {bound}",
            );
        }

        #[test]
        fn slew_never_passes_the_target(
            current in 0_u8..=255,
            target in 0_u8..=255,
            elapsed in 0.0_f32..1000.0,
        ) {
            let limiter = SlewLimiter { normal_rate: 5.0, emergency_rate: 80.0 };
            let result = limiter.apply(
                DutyCycle(current),
                DutyCycle(target),
                elapsed,
                false,
            );
            // The result lies between the start and the target (inclusive).
            let lo = current.min(target);
            let hi = current.max(target);
            prop_assert!(result.0 >= lo && result.0 <= hi);
        }
    }
}
