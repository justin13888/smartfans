//! How much each fan group cools each sensor, from a controlled experiment.
//!
//! Watching alone cannot tell, because fans speed up *when* something heats up:
//! they would seem to heat it.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::types::GroupId;

/// Share of each hold that is measured. Before that, temperatures settle.
const MEASURED: f32 = 0.4;
/// Parts the measured share is split into, to see how much it varies.
const BLOCKS: usize = 4;
/// No sensor is trusted with less than this, in degrees Celsius.
const RESOLUTION: f32 = 0.3;
/// Share of the way that a temperature goes within one time constant.
const ONE_LAG: f32 = 0.632;

/// What was measured for one fan group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupCalibration {
    /// The group.
    pub id: GroupId,
    /// When, in Unix-epoch milliseconds.
    pub at_ms: u64,
    /// The lower duty tried, from 0 to 1.
    pub low: f32,
    /// The higher duty tried.
    pub high: f32,
    /// Fan speed at the lower duty, if it has a tachometer.
    pub low_rpm: Option<u32>,
    /// Fan speed at the higher duty.
    pub high_rpm: Option<u32>,
    /// The effect on every sensor, largest first.
    pub effects: Vec<Effect>,
}

/// What a fan group does for a sensor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Effect {
    /// The sensor's name.
    pub sensor: String,
    /// How much cooler it was at the higher duty, in degrees Celsius.
    pub cooler: f32,
    /// How far off that may be.
    pub uncertainty: f32,
    /// Seconds until most of the change had happened, if that could be seen.
    pub lag_secs: Option<f32>,
}

impl Effect {
    /// Whether there is an effect at all, as opposed to chance.
    #[must_use]
    pub fn is_measurable(&self) -> bool {
        self.cooler > self.uncertainty
    }
}

/// Readings of one sensor while a duty was held: when since the start, and the
/// temperature.
pub(crate) type Readings = Vec<(Duration, f32)>;

/// Work out the effect from readings at the low duty, the high one, and the low
/// one again. A load that drifts steadily cancels out, and one that does not
/// shows as uncertainty.
///
/// `None` if there are too few readings to say anything.
pub(crate) fn effect(sensor: &str, phases: &[Readings; 3], hold: Duration) -> Option<Effect> {
    let [before, high, after] = phases;
    let (before_mean, before_error) = settled(before, hold)?;
    let (high_mean, high_error) = settled(high, hold)?;
    let (after_mean, after_error) = settled(after, hold)?;
    let cooler = f32::midpoint(before_mean, after_mean) - high_mean;
    let noise = ((before_error + after_error) / 4.0 + high_error).sqrt() * 2.0;
    let drift = (before_mean - after_mean).abs() / 2.0;
    let uncertainty = noise.max(drift).max(RESOLUTION);
    let crossing = before_mean - cooler * ONE_LAG;
    let lag = high.windows(5).find_map(|window| {
        let mean = window.iter().map(|(_, value)| value).sum::<f32>() / 5.0;
        (mean <= crossing).then(|| window[2].0.as_secs_f32())
    });
    Some(Effect {
        sensor: sensor.to_owned(),
        cooler,
        uncertainty,
        // Noise crosses any line sooner or later.
        lag_secs: lag.filter(|_| cooler > 3.0 * uncertainty),
    })
}

/// The mean of the last part of a hold, and that mean's variance.
fn settled(readings: &Readings, hold: Duration) -> Option<(f32, f32)> {
    let start = hold.mul_f32(1.0 - MEASURED);
    let values: Vec<f32> = readings
        .iter()
        .filter(|(at, _)| *at >= start)
        .map(|(_, value)| *value)
        .collect();
    if values.len() < BLOCKS {
        return None;
    }
    let mean = |values: &[f32]| values.iter().sum::<f32>() / values.len() as f32;
    let blocks: Vec<f32> = values
        .chunks_exact(values.len() / BLOCKS)
        .map(mean)
        .collect();
    let centre = mean(&blocks);
    let spread = blocks.iter().map(|block| (block - centre).powi(2));
    let variance = spread.sum::<f32>() / (blocks.len() - 1) as f32;
    Some((mean(&values), variance / blocks.len() as f32))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Duration = Duration::from_secs(300);

    /// A part that takes `lag` seconds to settle and is `gain` °C cooler at the
    /// high duty, with a load that drifts and a sensor that jitters.
    fn experiment(gain: f32, lag: f32, drift: f32, jitter: f32) -> Effect {
        let mut temperature = 60.0;
        let mut second = 0.0_f32;
        let phases = [0.0, gain, 0.0].map(|cooling| {
            let readings = (0..300).map(|at| {
                let goal = 60.0 - cooling + drift * second / 900.0;
                temperature += (goal - temperature) / lag;
                second += 1.0;
                let noise = jitter * ((second * 12.9898).sin() * 43_758.547).fract();
                (Duration::from_secs(at), temperature + noise)
            });
            readings.collect()
        });
        effect("cpu", &phases, HOLD).expect("enough readings")
    }

    #[test]
    fn it_finds_the_effect_and_how_long_it_takes() {
        let found = experiment(8.0, 40.0, 0.0, 1.0);
        assert!((found.cooler - 8.0).abs() < 0.5, "{found:?}");
        assert!(found.is_measurable());
        let lag = found.lag_secs.expect("lag");
        assert!((30.0..50.0).contains(&lag), "{found:?}");
    }

    #[test]
    fn a_drifting_load_does_not_look_like_cooling() {
        let found = experiment(0.0, 40.0, 6.0, 0.5);
        assert!(!found.is_measurable(), "{found:?}");
        let found = experiment(8.0, 40.0, 4.0, 0.5);
        assert!((found.cooler - 8.0).abs() < 0.7, "{found:?}");
        assert!(found.is_measurable());
    }

    #[test]
    fn no_effect_is_a_result_too() {
        let found = experiment(0.0, 40.0, 0.0, 2.0);
        assert!(!found.is_measurable(), "{found:?}");
        assert_eq!(found.lag_secs, None);
    }

    #[test]
    fn too_few_readings_say_nothing() {
        let few = vec![(HOLD, 50.0); 2];
        assert_eq!(effect("x", &[few.clone(), few.clone(), few], HOLD), None);
    }
}
