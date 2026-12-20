//! The configuration in use, and whether it is the one in the file.

use std::collections::HashSet;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize as _};
use ratatui::text::{Line as Text, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::client::{Level, View};
use crate::ipc::DaemonState;
use crate::tui::style::{panel, quiet, strong, symbol};

/// The texts to show.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Texts {
    /// What the daemon uses.
    pub running: String,
    /// What is in the file, if it could be read.
    pub file: Option<String>,
}

/// Draw the view, scrolled down by `down` lines.
pub(in crate::tui) fn draw(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    texts: Option<&Texts>,
    down: usize,
) {
    let path = view
        .daemon
        .as_ref()
        .map(|daemon| daemon.config_path.as_path());
    let path = path.map_or_else(String::new, |path| path.display().to_string());
    let rejected = state.last_reload.is_some_and(|reload| !reload.accepted);
    let (level, text) = if rejected {
        let text = "The last change was rejected, so this older configuration is in use. Health \
                    says why";
        (Level::Warning, text.to_owned())
    } else if state.config_in_file {
        (Level::Good, format!("In use, and the same as {path}"))
    } else {
        let text = format!("In use but NOT SAVED: lost at the next restart. w saves it to {path}");
        (Level::Notice, text)
    };
    let [top, body] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(area);
    let (mark, colour) = symbol(Some(level));
    let line = Text::from(vec![
        Span::styled(format!(" {mark} "), Style::new().fg(colour)),
        strong(text),
    ]);
    frame.render_widget(Paragraph::new(line).wrap(Wrap { trim: false }), top);

    let Some(texts) = texts else {
        frame.render_widget(Paragraph::new(" Loading"), body);
        return;
    };
    // Lines that the file does not have are the ones that would be lost.
    let saved: Option<HashSet<_>> = texts.file.as_ref().map(|file| file.lines().collect());
    let total = texts.running.lines().count();
    let mut block = panel("Configuration");
    let height = usize::from(block.inner(body).height);
    let down = down.min(total.saturating_sub(height));
    if total > height {
        let place = format!(
            " {}-{} of {total}  ↑↓ ",
            down + 1,
            (down + height).min(total)
        );
        block = block.title_bottom(Text::from(quiet(place)).right_aligned());
    }
    let numbered = texts.running.lines().enumerate().skip(down).take(height);
    let lines: Vec<_> = numbered
        .map(|(number, line)| {
            let new =
                !state.config_in_file && saved.as_ref().is_some_and(|saved| !saved.contains(line));
            let mark = if new { "+" } else { " " };
            let text = match line.trim_start() {
                comment if comment.starts_with('#') => quiet(line.to_owned()),
                _ => Span::raw(line.to_owned()),
            };
            Text::from(vec![
                quiet(format!("{:>4} ", number + 1)),
                strong(mark).yellow(),
                Span::raw(" "),
                text,
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).block(block), body);
}
