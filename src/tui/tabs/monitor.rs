//! The monitor tab: every sensor and fan group with a rolling sparkline.

use std::collections::HashMap;
use std::collections::VecDeque;

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, Borders, Cell, Row, Table};

use crate::ipc::DaemonState;
use crate::types::{GroupId, SensorId};

/// Number of points retained in each sparkline.
const HISTORY: usize = 60;
/// Block characters used to draw sparklines, from lowest to highest.
const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// State for the monitor tab: rolling per-series history for the sparklines.
#[derive(Debug, Default)]
pub struct MonitorTab {
    /// Recent temperature values per sensor.
    sensor_history: HashMap<SensorId, VecDeque<f32>>,
    /// Recent duty fractions per fan group.
    duty_history: HashMap<GroupId, VecDeque<f32>>,
}

impl MonitorTab {
    /// Create an empty monitor tab.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ingest a fresh daemon-state snapshot into the rolling histories.
    pub fn update(&mut self, state: &DaemonState) {
        for (id, snapshot) in &state.sensors {
            push_capped(
                self.sensor_history.entry(id.clone()).or_default(),
                snapshot.value,
            );
        }
        for (id, duty) in &state.commands {
            push_capped(self.duty_history.entry(id.clone()).or_default(), *duty);
        }
    }

    /// Render the monitor tab into `area`.
    pub fn render(&self, frame: &mut Frame, area: Rect, state: Option<&DaemonState>) {
        let block = Block::default().borders(Borders::ALL).title(" Monitor ");
        let Some(state) = state else {
            frame.render_widget(block, area);
            return;
        };

        let mut rows: Vec<Row> = Vec::new();

        let mut sensors: Vec<_> = state.sensors.iter().collect();
        sensors.sort_by(|a, b| a.0.cmp(b.0));
        for (id, snapshot) in sensors {
            let smoothed = state
                .smoothed_sensors
                .get(id)
                .copied()
                .unwrap_or(snapshot.value);
            rows.push(Row::new([
                Cell::from(id.0.clone()),
                Cell::from(format!("{:.1}°C", snapshot.value)),
                Cell::from(format!("{smoothed:.1}°C")),
                Cell::from("—"),
                Cell::from("—"),
                Cell::from(sparkline(self.sensor_history.get(id))),
            ]));
        }

        let mut groups: Vec<_> = state.commands.iter().collect();
        groups.sort_by(|a, b| a.0.cmp(b.0));
        for (id, duty) in groups {
            let tach = state
                .tachs
                .get(id)
                .copied()
                .flatten()
                .map_or_else(|| "—".to_owned(), |rpm| format!("{rpm}r"));
            rows.push(Row::new([
                Cell::from(id.0.clone()),
                Cell::from("—"),
                Cell::from("—"),
                Cell::from(format!("{:.1}%", duty * 100.0)),
                Cell::from(tach),
                Cell::from(sparkline(self.duty_history.get(id))),
            ]));
        }

        let widths = [
            Constraint::Length(20),
            Constraint::Length(9),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Min(20),
        ];
        let header = Row::new([
            "Sensor / Group",
            "Current",
            "Smoothed",
            "Command",
            "Tach",
            "Last 60s",
        ])
        .style(Style::default().add_modifier(Modifier::BOLD));
        let table = Table::new(rows, widths).header(header).block(block);
        frame.render_widget(table, area);
    }
}

/// Push `value` onto `series`, evicting the oldest point past [`HISTORY`].
fn push_capped(series: &mut VecDeque<f32>, value: f32) {
    series.push_back(value);
    while series.len() > HISTORY {
        series.pop_front();
    }
}

/// Render a series as a block-character sparkline string.
fn sparkline(series: Option<&VecDeque<f32>>) -> String {
    let Some(series) = series.filter(|series| !series.is_empty()) else {
        return String::new();
    };
    let min = series.iter().copied().fold(f32::INFINITY, f32::min);
    let max = series.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let span = (max - min).max(f32::EPSILON);
    series
        .iter()
        .map(|value| {
            let level = (((value - min) / span) * 7.0).round();
            SPARK[level.clamp(0.0, 7.0) as usize]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::SensorSnapshot;

    fn state_with_sensor(value: f32) -> DaemonState {
        let mut state = DaemonState::default();
        state.sensors.insert(
            SensorId::from("k10temp:Tctl"),
            SensorSnapshot {
                value,
                timestamp_ms: 0,
            },
        );
        state.commands.insert(GroupId::from("front"), 0.5);
        state
    }

    #[test]
    fn update_appends_history_capped_at_sixty() {
        let mut tab = MonitorTab::new();
        for tick in 0..75 {
            tab.update(&state_with_sensor(60.0 + tick as f32));
        }
        assert_eq!(
            tab.sensor_history
                .get(&SensorId::from("k10temp:Tctl"))
                .map_or(0, VecDeque::len),
            HISTORY,
        );
    }

    #[test]
    fn first_update_records_one_point() {
        let mut tab = MonitorTab::new();
        tab.update(&state_with_sensor(70.0));
        assert_eq!(
            tab.sensor_history
                .get(&SensorId::from("k10temp:Tctl"))
                .map_or(0, VecDeque::len),
            1,
        );
    }

    #[test]
    fn sparkline_spans_the_block_characters() {
        let series: VecDeque<f32> = (0..8).map(|n| n as f32).collect();
        let line = sparkline(Some(&series));
        assert!(line.starts_with('▁'));
        assert!(line.ends_with('█'));
        assert_eq!(line.chars().count(), 8);
    }

    #[test]
    fn sparkline_of_empty_series_is_empty() {
        assert!(sparkline(None).is_empty());
        assert!(sparkline(Some(&VecDeque::new())).is_empty());
    }
}
