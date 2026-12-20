//! [`RingBuffer`] — the last hour, for clients that connect.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::TelemetryFrame;

/// Frames kept: an hour, as they are at least about a second apart.
const CAPACITY: usize = 3_600;
/// Frames closer together than this are left out, as no graph could show them.
/// A bit under a second, so that jitter does not drop every other tick.
const MIN_GAP_MS: u64 = 900;

/// The most recent frames, oldest first.
#[derive(Debug, Default)]
pub struct RingBuffer(VecDeque<Arc<TelemetryFrame>>);

impl RingBuffer {
    /// Add a frame, unless it is too soon after the last, and forget frames that
    /// are too old.
    pub fn push(&mut self, frame: TelemetryFrame) {
        if let Some(last) = self.0.back() {
            // A clock that was set back must not stop the recording.
            let since = last.timestamp_ms..last.timestamp_ms + MIN_GAP_MS;
            if since.contains(&frame.timestamp_ms) {
                return;
            }
        }
        self.0.push_back(Arc::new(frame));
        while self.0.len() > CAPACITY {
            self.0.pop_front();
        }
    }

    /// The frames from the last `secs` seconds before the newest one.
    #[must_use]
    pub fn last_secs(&self, secs: u32) -> Vec<Arc<TelemetryFrame>> {
        let newest = self.0.back().map_or(0, |frame| frame.timestamp_ms);
        let oldest = newest.saturating_sub(u64::from(secs) * 1_000);
        let recent = self.0.iter().filter(|frame| frame.timestamp_ms >= oldest);
        recent.cloned().collect()
    }
}

/// Readings over time, one column per sensor and fan group. A column has an
/// entry for every time, `None` where there was no reading.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct History {
    /// When, in Unix-epoch milliseconds, oldest first.
    pub times_ms: Vec<u64>,
    /// Temperatures in degrees Celsius, by sensor ID.
    pub sensors: BTreeMap<String, Vec<Option<f32>>>,
    /// Duties from 0 to 1, by fan group.
    pub duties: BTreeMap<String, Vec<Option<f32>>>,
    /// Fan speeds, by fan group.
    pub rpms: BTreeMap<String, Vec<Option<u32>>>,
}

impl History {
    /// Arrange frames in columns.
    #[must_use]
    pub fn from_frames(frames: &[Arc<TelemetryFrame>]) -> Self {
        let mut history = Self::default();
        for frame in frames {
            history.push(frame);
        }
        history
    }

    /// Add a frame.
    pub fn push(&mut self, frame: &TelemetryFrame) {
        let before = self.times_ms.len();
        self.times_ms.push(frame.timestamp_ms);
        let sensors = frame.sensors.iter().map(|(id, value)| (id, Some(*value)));
        extend(&mut self.sensors, before, sensors);
        let duties = frame.commands.iter().map(|(id, duty)| (id, Some(*duty)));
        extend(&mut self.duties, before, duties);
        let rpms = frame.tachs.iter().map(|(id, rpm)| (id, *rpm));
        extend(&mut self.rpms, before, rpms);
    }

    /// Add a new frame, as [`RingBuffer::push`] does, and forget what is older
    /// than `secs`.
    pub fn extend(&mut self, frame: &TelemetryFrame, secs: u32) {
        if let Some(last) = self.times_ms.last()
            && (*last..last + MIN_GAP_MS).contains(&frame.timestamp_ms)
        {
            return;
        }
        self.push(frame);
        self.forget_before(frame.timestamp_ms.saturating_sub(u64::from(secs) * 1_000));
    }

    /// Forget everything before a time.
    pub fn forget_before(&mut self, oldest_ms: u64) {
        let stale = self.times_ms.iter().take_while(|at| **at < oldest_ms);
        let stale = stale.count();
        self.times_ms.drain(..stale);
        trim(&mut self.sensors, stale);
        trim(&mut self.duties, stale);
        trim(&mut self.rpms, stale);
    }
}

/// Add one row to a set of columns that have `before` rows.
fn extend<'a, T: Clone>(
    columns: &mut BTreeMap<String, Vec<Option<T>>>,
    before: usize,
    row: impl Iterator<Item = (&'a String, Option<T>)>,
) {
    for (name, value) in row {
        if !columns.contains_key(name) {
            columns.insert(name.clone(), vec![None; before]);
        }
        if let Some(column) = columns.get_mut(name) {
            column.push(value);
        }
    }
    for column in columns.values_mut() {
        column.resize(before + 1, None);
    }
}

/// Drop the first rows, and columns with nothing left in them.
fn trim<T>(columns: &mut BTreeMap<String, Vec<Option<T>>>, rows: usize) {
    columns.retain(|_, column| {
        column.drain(..rows);
        column.iter().any(Option::is_some)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(timestamp_ms: u64, sensors: &[(&str, f32)]) -> TelemetryFrame {
        let mut frame = TelemetryFrame::new(timestamp_ms);
        let sensors = sensors.iter().map(|(id, value)| ((*id).to_owned(), *value));
        frame.sensors = sensors.collect();
        frame
    }

    #[test]
    fn it_keeps_an_hour_however_fast_the_loop_runs() {
        for gap in [100, 1_000] {
            let mut ring = RingBuffer::default();
            for tick in 0..10_000_000 / gap {
                ring.push(frame(tick * gap, &[]));
            }
            let spans = ring.last_secs(u32::MAX);
            let covered = spans[spans.len() - 1].timestamp_ms - spans[0].timestamp_ms;
            assert!(spans.len() <= CAPACITY);
            assert!(covered >= 3_200_000, "{covered} ms at {gap} ms");
            assert!((11..=12).contains(&ring.last_secs(10).len()));
        }
    }

    #[test]
    fn a_clock_set_back_does_not_stop_the_recording() {
        let mut ring = RingBuffer::default();
        ring.push(frame(10_000, &[]));
        ring.push(frame(2_000, &[]));
        assert_eq!(ring.0.len(), 2);
    }

    #[test]
    fn columns_line_up_when_sensors_come_and_go() {
        let mut history = History::default();
        history.push(&frame(1, &[("a", 1.0)]));
        history.push(&frame(2, &[("b", 2.0)]));
        history.push(&frame(3, &[("a", 3.0), ("b", 4.0)]));
        assert_eq!(history.sensors["a"], [Some(1.0), None, Some(3.0)]);
        assert_eq!(history.sensors["b"], [None, Some(2.0), Some(4.0)]);

        history.forget_before(3);
        assert_eq!(history.times_ms, [3]);
        assert_eq!(history.sensors["a"], [Some(3.0)]);
    }
}
