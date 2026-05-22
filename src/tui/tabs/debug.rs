//! The debug tab: controller internals for diagnosing surprising behaviour.

use std::collections::HashMap;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph, Row, Table};

use crate::ipc::{DaemonState, SafetyStatus};
use crate::telemetry::TelemetryFrame;
use crate::types::GroupId;

/// The most recent duty changes shown on the debug tab.
const RECENT_CHANGES: usize = 12;

/// One observed change in a fan group's commanded duty.
#[derive(Debug, Clone)]
struct DutyChange {
    /// When the change was observed, Unix-epoch milliseconds.
    timestamp_ms: u64,
    /// The fan group that changed.
    group: String,
    /// Duty fraction before the change.
    previous: f32,
    /// Duty fraction after the change.
    next: f32,
}

/// State for the debug tab.
#[derive(Debug, Default)]
pub struct DebugTab {
    /// Binding rule (sensor alias) per group.
    binding_rules: HashMap<GroupId, String>,
    /// Current safety status.
    safety_status: SafetyStatus,
    /// Recent duty changes, oldest first.
    recent_changes: Vec<DutyChange>,
}

impl DebugTab {
    /// Create an empty debug tab.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ingest a fresh daemon-state snapshot.
    pub fn update(&mut self, state: &DaemonState) {
        self.binding_rules = state.binding_rules.clone();
        self.safety_status = state.safety_status.clone();
        self.recent_changes = derive_changes(&state.history);
    }

    /// Render the debug tab into `area`.
    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default().borders(Borders::ALL).title(" Debug ");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [bindings, safety, changes] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(2),
            Constraint::Min(3),
        ])
        .areas(inner);

        let mut rows: Vec<Row> = self
            .binding_rules
            .iter()
            .map(|(group, sensor)| Row::new([group.0.clone(), sensor.clone()]))
            .collect();
        rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        let table = Table::new(rows, [Constraint::Length(24), Constraint::Min(16)]).header(
            Row::new(["Fan group", "Binding rule"])
                .style(Style::default().add_modifier(Modifier::BOLD)),
        );
        frame.render_widget(table, bindings);

        frame.render_widget(
            Paragraph::new(Line::raw(format!("Safety: {}", self.safety_status,))),
            safety,
        );

        let mut lines = vec![Line::raw("Recent duty changes:")];
        for change in self.recent_changes.iter().rev().take(RECENT_CHANGES) {
            lines.push(Line::raw(format!(
                "  [{}] {}: {:.1}% -> {:.1}%",
                change.timestamp_ms,
                change.group,
                change.previous * 100.0,
                change.next * 100.0,
            )));
        }
        frame.render_widget(Paragraph::new(lines), changes);
    }
}

/// Derive duty-change events from consecutive telemetry frames.
fn derive_changes(history: &[TelemetryFrame]) -> Vec<DutyChange> {
    let mut changes = Vec::new();
    for pair in history.windows(2) {
        let (previous, current) = (&pair[0], &pair[1]);
        for (group, &next) in &current.commands {
            if let Some(&prev) = previous.commands.get(group)
                && (prev - next).abs() > f32::EPSILON
            {
                changes.push(DutyChange {
                    timestamp_ms: current.timestamp_ms,
                    group: group.clone(),
                    previous: prev,
                    next,
                });
            }
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(timestamp_ms: u64, front: f32) -> TelemetryFrame {
        let mut frame = TelemetryFrame::new(timestamp_ms);
        frame.commands.insert("front".to_owned(), front);
        frame
    }

    #[test]
    fn derive_changes_finds_duty_transitions() {
        let history = vec![
            frame(1, 0.30),
            frame(2, 0.30),
            frame(3, 0.45),
            frame(4, 0.45),
            frame(5, 0.60),
        ];
        let changes = derive_changes(&history);
        assert_eq!(changes.len(), 2);
        assert!((changes[0].next - 0.45).abs() < 1e-6);
        assert!((changes[1].next - 0.60).abs() < 1e-6);
    }

    #[test]
    fn update_records_safety_and_changes() {
        let mut tab = DebugTab::new();
        let state = DaemonState {
            safety_status: SafetyStatus::Ok,
            history: vec![frame(1, 0.3), frame(2, 0.5)],
            ..DaemonState::default()
        };
        tab.update(&state);
        assert_eq!(tab.recent_changes.len(), 1);
    }
}
