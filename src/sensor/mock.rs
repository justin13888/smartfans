//! [`MockHwmonSource`] — a sensor source that replays scripted readings.

use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Instant;

use crate::types::{Celsius, SensorId, SensorReading, SensorReadings};

use super::{SensorDescriptor, SensorError, SensorSource, synthetic_descriptor};

/// Sensor source that replays a scripted sequence of readings.
///
/// [`SensorSource::read`] returns the snapshots in order, then repeats the
/// final snapshot indefinitely. [`SensorSource::discover`] returns a fixed
/// descriptor list. Used for unit tests and the `control_sim` example.
pub struct MockHwmonSource {
    /// One [`SensorReadings`] map per scripted tick.
    snapshots: Vec<SensorReadings>,
    /// Index of the next snapshot to return.
    cursor: Mutex<usize>,
    /// Descriptors for the scripted sensors.
    descriptors: Vec<SensorDescriptor>,
}

impl MockHwmonSource {
    /// Build from a map of sensor identifier strings to temperature sequences.
    ///
    /// Sequences may differ in length: a sensor whose sequence is shorter than
    /// the longest holds its final value for the remaining ticks. Sensors with
    /// an empty sequence are ignored.
    #[must_use]
    pub fn from_sequences(sequences: &[(&str, Vec<f32>)]) -> Self {
        let active: Vec<(&str, &Vec<f32>)> = sequences
            .iter()
            .filter(|(_, temps)| !temps.is_empty())
            .map(|(id, temps)| (*id, temps))
            .collect();
        let snapshot_count = active
            .iter()
            .map(|(_, temps)| temps.len())
            .max()
            .unwrap_or(1);

        let mut snapshots = Vec::with_capacity(snapshot_count);
        for tick in 0..snapshot_count {
            let mut frame = SensorReadings::new();
            for (id_str, temps) in &active {
                let idx = tick.min(temps.len() - 1);
                let id = SensorId::from(*id_str);
                frame.insert(
                    id.clone(),
                    SensorReading {
                        id,
                        value: Celsius(temps[idx]),
                        timestamp_ms: tick as u64 * 1000,
                    },
                );
            }
            snapshots.push(frame);
        }

        let descriptors = active
            .iter()
            .map(|(id, _)| synthetic_descriptor(id))
            .collect();
        Self {
            snapshots,
            cursor: Mutex::new(0),
            descriptors,
        }
    }

    /// Build from a single static snapshot returned identically every call.
    #[must_use]
    pub fn from_static(readings: &[(&str, f32)]) -> Self {
        let sequences: Vec<(&str, Vec<f32>)> = readings
            .iter()
            .map(|(id, value)| (*id, vec![*value]))
            .collect();
        Self::from_sequences(&sequences)
    }
}

impl SensorSource for MockHwmonSource {
    fn discover(&self) -> Result<Vec<SensorDescriptor>, SensorError> {
        Ok(self.descriptors.clone())
    }

    fn read(&self, _now: Instant) -> Result<SensorReadings, SensorError> {
        let mut cursor = self.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        let idx = (*cursor).min(self.snapshots.len().saturating_sub(1));
        *cursor += 1;
        Ok(self.snapshots.get(idx).cloned().unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_source_repeats_forever() {
        let source = MockHwmonSource::from_static(&[("k10temp:Tctl", 65.0)]);
        for _ in 0..5 {
            let readings = source.read(Instant::now()).expect("read");
            assert_eq!(
                readings[&SensorId::from("k10temp:Tctl")].value,
                Celsius(65.0),
            );
        }
    }

    #[test]
    fn sequence_advances_then_holds_last() {
        let source = MockHwmonSource::from_sequences(&[("k10temp:Tctl", vec![60.0, 70.0, 80.0])]);
        let values: Vec<f32> = (0..6)
            .map(|_| {
                source.read(Instant::now()).expect("read")[&SensorId::from("k10temp:Tctl")]
                    .value
                    .0
            })
            .collect();
        assert_eq!(values, vec![60.0, 70.0, 80.0, 80.0, 80.0, 80.0]);
    }

    #[test]
    fn shorter_sequences_hold_their_last_value() {
        let source = MockHwmonSource::from_sequences(&[
            ("a:x", vec![10.0, 20.0, 30.0]),
            ("b:y", vec![50.0]),
        ]);
        let _ = source.read(Instant::now()).expect("read");
        let _ = source.read(Instant::now()).expect("read");
        let third = source.read(Instant::now()).expect("read");
        assert_eq!(third[&SensorId::from("a:x")].value, Celsius(30.0));
        assert_eq!(third[&SensorId::from("b:y")].value, Celsius(50.0));
    }

    #[test]
    fn discover_lists_scripted_sensors() {
        let source =
            MockHwmonSource::from_static(&[("k10temp:Tctl", 60.0), ("amdgpu:junction", 55.0)]);
        let mut ids: Vec<String> = source
            .discover()
            .expect("discover")
            .into_iter()
            .map(|d| d.id.0)
            .collect();
        ids.sort();
        assert_eq!(
            ids,
            vec!["amdgpu:junction".to_owned(), "k10temp:Tctl".to_owned(),]
        );
    }

    #[test]
    fn empty_source_yields_empty_readings() {
        let source = MockHwmonSource::from_sequences(&[]);
        assert!(source.read(Instant::now()).expect("read").is_empty());
    }
}
