//! The monitor tab: what is hot, what the fans are doing about it, and why.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize as _};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType, Cell, Padding, Row, Table};

use crate::ipc::DaemonState;

/// Block characters used to draw sparklines, from lowest to highest.
const SPARK: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
/// A temperature graph spans at least this much, so that noise looks small.
const MIN_SPAN_C: f32 = 10.0;
/// Width of the duty bar.
const BAR: usize = 12;
/// Widest a name may be before it is cut.
const MAX_NAME: usize = 36;

/// Render the tab. All of it, history included, comes from the snapshot.
pub fn render(frame: &mut Frame, area: Rect, state: Option<&DaemonState>) {
    let Some(state) = state else {
        frame.render_widget(panel("Waiting for the daemon"), area);
        return;
    };
    let names = state.sensors.keys().map(|id| id.0.chars().count());
    let name_width = names
        .chain(state.commands.keys().map(|id| id.0.chars().count()))
        .max()
        .unwrap_or(0)
        .min(MAX_NAME) as u16;

    let fans_height = state.commands.len() as u16 + 4;
    let [temperatures, fans] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(fans_height)]).areas(area);
    frame.render_widget(
        temperature_table(state, name_width, area.width),
        temperatures,
    );
    frame.render_widget(fan_table(state, name_width), fans);
}

/// Every sensor with its recent history.
fn temperature_table(state: &DaemonState, name_width: u16, width: u16) -> Table<'_> {
    let graph_width = width.saturating_sub(name_width + 18);
    let mut sensors: Vec<_> = state.sensors.iter().collect();
    sensors.sort_by_key(|(id, _)| *id);
    let rows = sensors.into_iter().map(|(id, snapshot)| {
        let first = state.history.len().saturating_sub(graph_width.into());
        let history: Vec<f32> = state.history[first..]
            .iter()
            .filter_map(|tick| tick.sensors.get(&id.0).copied())
            .collect();
        Row::new([
            Cell::from(id.0.as_str()),
            Cell::from(format!("{:>5.1} °C", snapshot.value)).bold(),
            Cell::from(sparkline(&history)).cyan(),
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
    let mut groups: Vec<_> = state.commands.iter().collect();
    groups.sort_by_key(|(id, _)| *id);
    let rows = groups.into_iter().map(|(id, duty)| {
        let rpm = state.tachs.get(id).copied().flatten();
        let why = match (state.overrides.get(id), state.binding_rules.get(id)) {
            (Some(secs), _) => {
                Span::from(format!("override, {} min left", secs.div_ceil(60))).fg(Color::Yellow)
            }
            (None, Some(sensor)) => Span::from(format!("follows {sensor}")),
            (None, None) => Span::from("at its floor"),
        };
        Row::new([
            Cell::from(id.0.as_str()),
            Cell::from(format!("{:>4.0} %", duty * 100.0)).bold(),
            Cell::from(bar(*duty)).green(),
            Cell::from(rpm.map_or_else(String::new, |rpm| format!("{rpm:>5} RPM"))),
            Cell::from(why),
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
