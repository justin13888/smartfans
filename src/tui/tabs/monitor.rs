//! The monitor tab: what is hot, what the fans are doing about it, and why.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize as _};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Cell, Padding, Row, Table};

use crate::ipc::DaemonState;
use crate::telemetry::History;

/// Block characters used to draw sparklines, from lowest to highest.
const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// A temperature graph spans at least this much, so that noise looks small.
const MIN_SPAN_C: f32 = 10.0;
/// Width of the duty bar.
const BAR: usize = 12;
/// Widest a name may be before it is cut.
const MAX_NAME: usize = 36;

/// Render the tab.
pub fn render(frame: &mut Frame, area: Rect, state: Option<&DaemonState>, history: &History) {
    let Some(state) = state else {
        frame.render_widget(panel("Waiting for the daemon"), area);
        return;
    };
    let names = state.sensors.iter().map(|sensor| sensor.name.len());
    let name_width = names
        .chain(state.groups.iter().map(|group| group.id.0.len()))
        .max()
        .unwrap_or(0)
        .min(MAX_NAME) as u16;

    let fans_height = state.groups.len() as u16 + 4;
    let [temperatures, fans] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(fans_height)]).areas(area);
    frame.render_widget(
        temperature_table(state, history, name_width, area.width),
        temperatures,
    );
    frame.render_widget(fan_table(state, name_width), fans);
}

/// Every sensor with its recent history.
fn temperature_table<'a>(
    state: &'a DaemonState,
    history: &History,
    name_width: u16,
    width: u16,
) -> Table<'a> {
    let graph_width = usize::from(width.saturating_sub(name_width + 18));
    let rows = state.sensors.iter().map(|sensor| {
        let past = history.sensors.get(&sensor.id.0);
        let past = past.map_or(&[][..], Vec::as_slice);
        let recent = &past[past.len().saturating_sub(graph_width)..];
        let recent: Vec<f32> = recent.iter().copied().flatten().collect();
        let value = match sensor.value {
            Some(value) => Cell::from(format!("{value:>5.1} °C")).bold(),
            None => Cell::from("  FAILED").red().bold(),
        };
        Row::new([
            Cell::from(sensor.name.as_str()),
            value,
            Cell::from(sparkline(&recent)).cyan(),
        ])
    });
    let widths = [
        Constraint::Length(name_width),
        Constraint::Length(8),
        Constraint::Min(0),
    ];
    Table::new(rows, widths)
        .column_spacing(3)
        .block(panel("Temperatures"))
}

/// Every fan group with its duty, speed and the reason for them.
fn fan_table(state: &DaemonState, name_width: u16) -> Table<'_> {
    let rows = state.groups.iter().map(|group| {
        let rpm = group.rpm.map(|rpm| format!("{rpm:>5} RPM"));
        Row::new([
            Cell::from(group.id.0.as_str()),
            Cell::from(format!("{:>4.0} %", group.duty * 100.0)).bold(),
            Cell::from(bar(group.duty)).green(),
            Cell::from(rpm.unwrap_or_default()),
            Cell::from(group.reason()),
        ])
    });
    let widths = [
        Constraint::Length(name_width),
        Constraint::Length(8),
        Constraint::Length(BAR as u16),
        Constraint::Length(9),
        Constraint::Min(0),
    ];
    Table::new(rows, widths)
        .column_spacing(3)
        .block(panel("Fans"))
}

/// The frame around a section.
fn panel(title: &str) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().dark_gray())
        .title(Span::styled(
            format!(" {title} "),
            Style::new().add_modifier(Modifier::BOLD).fg(Color::Reset),
        ))
        .padding(Padding::symmetric(1, 1))
}

/// A duty fraction as a horizontal bar.
fn bar(duty: f32) -> String {
    let filled = (duty.clamp(0.0, 1.0) * BAR as f32).round() as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(BAR - filled))
}

/// Draw temperatures as a block-character graph.
fn sparkline(series: &[f32]) -> String {
    let min = series.iter().copied().fold(f32::INFINITY, f32::min);
    let max = series.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let span = (max - min).max(MIN_SPAN_C);
    series
        .iter()
        .map(|value| {
            let level = ((value - min) / span * 7.0).round();
            SPARK[level.clamp(0.0, 7.0) as usize]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rise_fills_the_graph_but_noise_does_not() {
        assert_eq!(sparkline(&[40.0, 60.0, 80.0]), "▁▅█");
        assert_eq!(sparkline(&[40.0, 40.5, 40.0]), "▁▁▁");
        assert_eq!(sparkline(&[]), "");
    }

    #[test]
    fn bars_are_always_the_same_width() {
        for duty in [-1.0, 0.0, 0.5, 1.0, 2.0] {
            assert_eq!(bar(duty).chars().count(), BAR);
        }
        assert!(bar(0.5).starts_with("██████░"));
    }
}
