//! Filters that keep sensor noise away from the fans.

use std::time::Duration;

use crate::types::Celsius;

/// Exponential moving average, for parts that heat and cool within seconds.
#[derive(Debug, Clone, Copy)]
pub struct AverageFilter {
    /// Time constant. Zero passes readings through.
    pub window: Duration,
}

impl AverageFilter {
    /// Fold a reading taken `elapsed_secs` after the last one into the average.
    #[must_use]
    pub fn apply(&self, raw: Celsius, average: Celsius, elapsed_secs: f32) -> Celsius {
        if self.window.is_zero() {
            return raw;
        }
        let weight = 1.0 - (-elapsed_secs / self.window.as_secs_f32()).exp();
        Celsius(average.0 + (raw.0 - average.0) * weight)
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_average_does_not_depend_on_how_often_it_is_updated() {
        let filter = AverageFilter {
            window: Duration::from_secs(30),
        };
        let after_30s = |ticks: u8| {
            (0..ticks).fold(Celsius(50.0), |average, _| {
                filter.apply(Celsius(80.0), average, 30.0 / f32::from(ticks))
            })
        };
        // One time constant covers 63 % of the step.
        assert!((after_30s(30).0 - 68.96).abs() < 0.1);
        assert!((after_30s(1).0 - after_30s(240).0).abs() < 0.1);
    }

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
}
