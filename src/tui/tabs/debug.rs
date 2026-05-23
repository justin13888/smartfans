//! The debug tab: controller internals for diagnosing surprising behaviour.

use std::collections::{BTreeMap, HashMap, HashSet};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Row, Table};

use crate::ipc::{DaemonState, SafetyStatus};
use crate::telemetry::TelemetryFrame;
use crate::types::GroupId;

/// The most recent duty changes shown on the debug tab.
const RECENT_CHANGES: usize = 12;

/// Minimum non-zero `dPWM` samples needed before correlation is reported.
const MIN_DPWM_SAMPLES: usize = 8;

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
    /// Rolling `(dPWM, dT)` Pearson correlation per `(group, sensor)`.
    correlations: CorrelationGrid,
    /// Sample-count summary for the correlation table header.
    correlation_samples: usize,
}

/// `(group, sensor) → (Pearson r, dPWM-range, sample count)`.
///
/// `r ∈ [-1.0, 1.0]`. A negative `r` means "more PWM → cooler sensor", which
/// is what the user wants the controller to be doing. Cells with too few
/// non-zero `dPWM` samples render as `—`.
type CorrelationGrid = BTreeMap<(String, String), Correlation>;

/// One correlation cell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Correlation {
    /// Pearson `r`.
    pub r: f32,
    /// Range of `dPWM` values observed (max − min).
    pub dpwm_range: f32,
    /// Total sample count.
    pub samples: usize,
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
        let pairs = pairs_of_interest(state);
        self.correlations = derive_correlations(&state.history, &pairs);
        self.correlation_samples = state.history.len();
    }

    /// Render the debug tab into `area`.
    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default().borders(Borders::ALL).title(" Debug ");
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let [bindings, safety, correlations, changes] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(2),
            Constraint::Length(8),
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

        frame.render_widget(self.render_correlations(), correlations);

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

    /// Build the correlation-table widget (Pearson `r` of `dPWM` vs `dT`).
    fn render_correlations(&self) -> Paragraph<'_> {
        let mut groups: Vec<String> = self
            .correlations
            .keys()
            .map(|(g, _)| g.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        groups.sort();
        let mut sensors: Vec<String> = self
            .correlations
            .keys()
            .map(|(_, s)| s.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        sensors.sort();

        let mut lines = vec![Line::raw(format!(
            "dPWM ↔ dT (5 min, n={})",
            self.correlation_samples,
        ))];
        if groups.is_empty() {
            lines.push(Line::raw("  (no rule-linked group/sensor pairs)"));
            return Paragraph::new(lines);
        }
        let mut header = String::from("  group ↓ \\ sensor →");
        for sensor in &sensors {
            header.push_str(&format!("  {sensor:>14}"));
        }
        lines.push(Line::raw(header));

        for group in &groups {
            // Find the strongest negative r in this row (most "useful" fan).
            let strongest = sensors
                .iter()
                .filter_map(|sensor| {
                    self.correlations
                        .get(&(group.clone(), sensor.clone()))
                        .map(|c| (sensor.clone(), c.r))
                })
                .filter(|(_, r)| *r < 0.0)
                .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

            let mut spans = vec![Span::raw(format!("  {:<22}", group))];
            for sensor in &sensors {
                let cell = self.correlations.get(&(group.clone(), sensor.clone()));
                let text = match cell {
                    None => "             —".to_owned(),
                    Some(c) => format!("        {:>+6.2}", c.r),
                };
                let strongest_match = strongest.as_ref().is_some_and(|(s, _)| s == sensor);
                if strongest_match {
                    spans.push(Span::styled(
                        text,
                        Style::default()
                            .add_modifier(Modifier::BOLD)
                            .fg(Color::Green),
                    ));
                } else {
                    spans.push(Span::raw(text));
                }
            }
            lines.push(Line::from(spans));
        }
        Paragraph::new(lines)
    }
}

/// Enumerate the `(group, sensor)` pairs for the correlation table.
///
/// Only includes pairs where a binding rule has ever pointed the sensor at the
/// group — these are the pairs the user actually wants to inspect; the others
/// are visual noise. Falls back to the cross-product if no binding history is
/// available yet.
fn pairs_of_interest(state: &DaemonState) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for (group, sensor) in &state.binding_rules {
        pairs.push((group.0.clone(), sensor.clone()));
    }
    if pairs.is_empty() {
        for group in state.commands.keys() {
            for sensor in state.smoothed_sensors.keys() {
                pairs.push((group.0.clone(), sensor.0.clone()));
            }
        }
    }
    pairs
}

/// Compute Pearson `r` between `dPWM` and `dT_smoothed` over `history` for
/// each `(group, sensor)` pair. Pairs with too few non-zero `dPWM` samples are
/// omitted.
fn derive_correlations(history: &[TelemetryFrame], pairs: &[(String, String)]) -> CorrelationGrid {
    let mut result = CorrelationGrid::new();
    for (group, sensor) in pairs {
        if let Some(correlation) = rolling_correlation(history, group, sensor) {
            result.insert((group.clone(), sensor.clone()), correlation);
        }
    }
    result
}

/// Per-tick `(dPWM, dT)` deltas, then Pearson `r`. `None` when there are too
/// few non-zero `dPWM` samples to be meaningful.
pub fn rolling_correlation(
    frames: &[TelemetryFrame],
    group: &str,
    sensor: &str,
) -> Option<Correlation> {
    if frames.len() < 2 {
        return None;
    }
    let mut dp: Vec<f32> = Vec::new();
    let mut dt: Vec<f32> = Vec::new();
    let mut nonzero = 0_usize;
    for pair in frames.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let (Some(p0), Some(p1)) = (a.commands.get(group), b.commands.get(group)) else {
            continue;
        };
        let (Some(t0), Some(t1)) = (a.sensors.get(sensor), b.sensors.get(sensor)) else {
            continue;
        };
        let dp_i = p1 - p0;
        let dt_i = t1 - t0;
        if dp_i.abs() > 0.001 {
            nonzero += 1;
        }
        dp.push(dp_i);
        dt.push(dt_i);
    }
    if nonzero < MIN_DPWM_SAMPLES {
        return None;
    }
    let r = pearson(&dp, &dt)?;
    let dpwm_range = dp.iter().copied().fold(f32::NEG_INFINITY, f32::max)
        - dp.iter().copied().fold(f32::INFINITY, f32::min);
    Some(Correlation {
        r,
        dpwm_range,
        samples: dp.len(),
    })
}

/// Pearson `r` between two equal-length samples; `None` if either has zero
/// variance.
fn pearson(xs: &[f32], ys: &[f32]) -> Option<f32> {
    if xs.len() != ys.len() || xs.is_empty() {
        return None;
    }
    let n = xs.len() as f32;
    let mean_x = xs.iter().sum::<f32>() / n;
    let mean_y = ys.iter().sum::<f32>() / n;
    let mut num = 0.0_f32;
    let mut sx = 0.0_f32;
    let mut sy = 0.0_f32;
    for (x, y) in xs.iter().zip(ys.iter()) {
        let dx = *x - mean_x;
        let dy = *y - mean_y;
        num += dx * dy;
        sx += dx * dx;
        sy += dy * dy;
    }
    if sx == 0.0 || sy == 0.0 {
        return None;
    }
    Some(num / (sx.sqrt() * sy.sqrt()))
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

    fn frame_with(timestamp_ms: u64, front_duty: f32, cpu_celsius: f32) -> TelemetryFrame {
        let mut f = TelemetryFrame::new(timestamp_ms);
        f.commands.insert("front".to_owned(), front_duty);
        f.sensors.insert("cpu".to_owned(), cpu_celsius);
        f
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

    #[test]
    fn rolling_correlation_returns_none_when_no_pwm_change() {
        // All duties equal → zero dPWM samples → None.
        let history: Vec<_> = (0..20)
            .map(|t| frame_with(t, 0.5, 60.0 + t as f32))
            .collect();
        assert_eq!(rolling_correlation(&history, "front", "cpu"), None);
    }

    #[test]
    fn rolling_correlation_returns_none_when_too_few_samples() {
        // Only 2 frames → 1 dPWM sample → below MIN_DPWM_SAMPLES.
        let history = vec![frame_with(1, 0.3, 60.0), frame_with(2, 0.6, 65.0)];
        assert_eq!(rolling_correlation(&history, "front", "cpu"), None);
    }

    #[test]
    fn rolling_correlation_detects_strong_negative_relationship() {
        // Varying dPWM (alternating +0.05 and +0.10) paired with proportionally
        // varying dT — a Pearson `r` near -1 with non-zero variance in *both*
        // axes, which is what the formula requires.
        let steps = [
            0.05_f32, 0.10, 0.05, 0.10, 0.05, 0.10, 0.05, 0.10, 0.05, 0.10, 0.05, 0.10,
        ];
        let mut pwm = 0.30_f32;
        let mut temp = 80.0_f32;
        let mut history = vec![frame_with(0, pwm, temp)];
        for (i, dp) in steps.iter().enumerate() {
            pwm += dp;
            temp -= dp * 20.0; // strong inverse relationship
            history.push(frame_with((i + 1) as u64, pwm, temp));
        }
        let c = rolling_correlation(&history, "front", "cpu").expect("correlation");
        assert!(c.r < -0.95, "expected strong negative r, got {}", c.r);
        assert!(c.samples >= 12);
    }

    #[test]
    fn pearson_handles_constant_input() {
        // Constant ys → zero variance → None (not NaN, not crash).
        assert_eq!(pearson(&[1.0, 2.0, 3.0], &[5.0, 5.0, 5.0]), None);
    }

    #[test]
    fn derive_correlations_only_emits_active_pairs() {
        // Two groups, one sensor. "front" has varying duty AND varying dPWM;
        // "rear" is flat (zero dPWM samples). The grid should include the
        // first pair and omit the second.
        let steps = [
            0.05_f32, 0.10, 0.05, 0.10, 0.05, 0.10, 0.05, 0.10, 0.05, 0.10, 0.05, 0.10,
        ];
        let mut pwm = 0.30_f32;
        let mut temp = 80.0_f32;
        let mut history = vec![{
            let mut f = TelemetryFrame::new(0);
            f.commands.insert("front".to_owned(), pwm);
            f.commands.insert("rear".to_owned(), 0.5);
            f.sensors.insert("cpu".to_owned(), temp);
            f
        }];
        for (i, dp) in steps.iter().enumerate() {
            pwm += dp;
            temp -= dp * 20.0;
            let mut f = TelemetryFrame::new((i + 1) as u64);
            f.commands.insert("front".to_owned(), pwm);
            f.commands.insert("rear".to_owned(), 0.5);
            f.sensors.insert("cpu".to_owned(), temp);
            history.push(f);
        }
        let pairs = vec![
            ("front".to_owned(), "cpu".to_owned()),
            ("rear".to_owned(), "cpu".to_owned()),
        ];
        let grid = derive_correlations(&history, &pairs);
        assert!(grid.contains_key(&("front".to_owned(), "cpu".to_owned())));
        assert!(!grid.contains_key(&("rear".to_owned(), "cpu".to_owned())));
    }
}
