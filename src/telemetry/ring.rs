//! [`RingBuffer`] — a fixed-capacity ring of [`TelemetryFrame`]s.

use std::collections::VecDeque;

use super::TelemetryFrame;

/// A fixed-capacity ring buffer of telemetry frames.
///
/// When at capacity, the oldest frame is evicted on each [`push`](RingBuffer::push).
pub struct RingBuffer {
    /// Maximum number of frames retained.
    capacity: usize,
    /// Stored frames, oldest at the front.
    frames: VecDeque<TelemetryFrame>,
}

impl RingBuffer {
    /// Construct an empty ring buffer with the given capacity.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            frames: VecDeque::with_capacity(capacity),
        }
    }

    /// Compute the capacity needed to hold a `window_secs` window at a given
    /// poll interval. A zero poll interval is treated as `1` ms.
    #[must_use]
    pub fn capacity_for_window(poll_interval_ms: u64, window_secs: u64) -> usize {
        let interval = poll_interval_ms.max(1);
        ((window_secs.saturating_mul(1000)) / interval) as usize
    }

    /// Push a frame, evicting the oldest frame if already at capacity.
    pub fn push(&mut self, frame: TelemetryFrame) {
        self.frames.push_back(frame);
        while self.frames.len() > self.capacity {
            self.frames.pop_front();
        }
    }

    /// All stored frames, oldest first.
    #[must_use]
    pub fn frames(&self) -> &VecDeque<TelemetryFrame> {
        &self.frames
    }

    /// The most recent `n` frames, oldest first. Returns all frames if
    /// `n` exceeds the current length.
    pub fn recent(&self, n: usize) -> impl Iterator<Item = &TelemetryFrame> + '_ {
        let skip = self.frames.len().saturating_sub(n);
        self.frames.iter().skip(skip)
    }

    /// Frames whose `timestamp_ms` falls within `[start_ms, end_ms]`.
    pub fn range(&self, start_ms: u64, end_ms: u64) -> impl Iterator<Item = &TelemetryFrame> + '_ {
        self.frames
            .iter()
            .filter(move |frame| (start_ms..=end_ms).contains(&frame.timestamp_ms))
    }

    /// Number of frames currently stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether the buffer holds no frames.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The maximum number of frames the buffer will hold.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn frame(timestamp_ms: u64) -> TelemetryFrame {
        TelemetryFrame::new(timestamp_ms)
    }

    #[test]
    fn evicts_oldest_when_over_capacity() {
        let mut buffer = RingBuffer::new(3);
        for ts in 0..5 {
            buffer.push(frame(ts));
        }
        assert_eq!(buffer.len(), 3);
        let timestamps: Vec<u64> = buffer.frames().iter().map(|f| f.timestamp_ms).collect();
        assert_eq!(timestamps, vec![2, 3, 4]);
    }

    #[test]
    fn recent_returns_the_last_n_in_order() {
        let mut buffer = RingBuffer::new(10);
        for ts in 0..6 {
            buffer.push(frame(ts));
        }
        let last_two: Vec<u64> = buffer.recent(2).map(|f| f.timestamp_ms).collect();
        assert_eq!(last_two, vec![4, 5]);
        // n larger than len returns everything.
        assert_eq!(buffer.recent(100).count(), 6);
    }

    #[test]
    fn range_filters_by_timestamp() {
        let mut buffer = RingBuffer::new(10);
        for ts in (0..100).step_by(10) {
            buffer.push(frame(ts));
        }
        let inside: Vec<u64> = buffer.range(25, 65).map(|f| f.timestamp_ms).collect();
        assert_eq!(inside, vec![30, 40, 50, 60]);
        assert_eq!(buffer.range(1000, 2000).count(), 0);
    }

    #[test]
    fn empty_buffer_reports_empty() {
        let buffer = RingBuffer::new(4);
        assert!(buffer.is_empty());
        assert_eq!(buffer.len(), 0);
        assert_eq!(buffer.capacity(), 4);
    }

    #[test]
    fn capacity_for_window_scales_with_poll_rate() {
        assert_eq!(RingBuffer::capacity_for_window(1000, 1800), 1800);
        assert_eq!(RingBuffer::capacity_for_window(500, 1800), 3600);
        assert_eq!(RingBuffer::capacity_for_window(2000, 1800), 900);
        // A zero interval must not divide by zero.
        assert_eq!(RingBuffer::capacity_for_window(0, 10), 10_000);
    }

    proptest! {
        #[test]
        fn length_never_exceeds_capacity(
            capacity in 0_usize..50,
            pushes in 0_usize..200,
        ) {
            let mut buffer = RingBuffer::new(capacity);
            for ts in 0..pushes {
                buffer.push(frame(ts as u64));
            }
            prop_assert!(buffer.len() <= capacity);
        }

        #[test]
        fn frames_stay_in_chronological_order(pushes in 1_usize..200) {
            let mut buffer = RingBuffer::new(32);
            for ts in 0..pushes {
                buffer.push(frame(ts as u64));
            }
            let timestamps: Vec<u64> =
                buffer.frames().iter().map(|f| f.timestamp_ms).collect();
            prop_assert!(timestamps.windows(2).all(|w| w[0] <= w[1]));
        }
    }
}
