//! Filters that keep sensor noise away from the fans.

use crate::types::Celsius;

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
