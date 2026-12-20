//! Colours and symbols. Nothing is told by colour alone.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, BorderType};

use crate::client::Level;

/// Duties and fans.
pub(super) const FAN: Color = Color::Green;
/// Temperatures.
pub(super) const HEAT: Color = Color::Cyan;
/// Anything that is there but not the point.
pub(super) const QUIET: Color = Color::DarkGray;

/// The symbol and colour of a level. `None` is for what nobody can know.
pub(super) fn symbol(level: Option<Level>) -> (&'static str, Color) {
    match level {
        Some(Level::Good) => ("✔", Color::Green),
        Some(Level::Notice) => ("●", Color::Yellow),
        Some(Level::Warning) => ("▲", Color::Yellow),
        Some(Level::Critical) => ("✖", Color::Red),
        None => ("?", Color::Red),
    }
}

/// Text that is there but not the point.
pub(super) fn quiet(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::new().fg(QUIET))
}

/// Text to look at first.
pub(super) fn strong(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::new().add_modifier(Modifier::BOLD))
}

/// The frame around a section.
pub(super) fn panel(title: impl Into<String>) -> Block<'static> {
    let title = Span::styled(
        format!(" {} ", title.into()),
        Style::new().add_modifier(Modifier::BOLD).fg(Color::Reset),
    );
    frame().title(title)
}

/// A frame without a title.
pub(super) fn frame() -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(QUIET))
}

/// The colour of a temperature: how close it is to its ceiling.
pub(super) fn heat_colour(value: f32, target: f32, ceiling: f32) -> Color {
    if value >= ceiling {
        Color::Red
    } else if value > target {
        Color::Yellow
    } else {
        HEAT
    }
}
