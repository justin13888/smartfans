//! Everything that has to work, what is wrong, and what happened.

use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Style, Stylize as _};
use ratatui::text::{Line as Text, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::client::View;
use crate::ipc::DaemonState;
use crate::tui::ago;
use crate::tui::parts::{level_of, parts, seconds};
use crate::tui::style::{panel, quiet, strong, symbol};

/// Draw the view, with the events scrolled `back` lines into the past.
pub(in crate::tui) fn draw(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    back: usize,
    now: Instant,
) {
    let works = components(view, state, now);
    let problems = problems(view, state);
    let (left, events) = if area.width >= 140 {
        let halves = [Constraint::Percentage(45), Constraint::Percentage(55)];
        let [left, events] = Layout::horizontal(halves).areas(area);
        (left, events)
    } else {
        let wrapped = |lines: &[Text<'_>]| {
            let inner = area.width.saturating_sub(2).max(1);
            let rows = lines
                .iter()
                .map(|l| (l.width() as u16).div_ceil(inner).max(1));
            rows.sum::<u16>() + 2
        };
        let height = wrapped(&works) + wrapped(&problems);
        let [left, events] =
            Layout::vertical([Constraint::Max(height), Constraint::Min(4)]).areas(area);
        (left, events)
    };
    let [parts_at, problems_at] = Layout::vertical([
        Constraint::Length(works.len() as u16 + 2),
        Constraint::Min(0),
    ])
    .areas(left);
    frame.render_widget(
        Paragraph::new(works).block(panel("What has to work")),
        parts_at,
    );
    if problems_at.height > 2 {
        let text = Paragraph::new(problems).wrap(Wrap { trim: false });
        frame.render_widget(text.block(panel("What is wrong")), problems_at);
    }
    draw_events(frame, events, view, state, back);
}

/// Every part, how it is doing, and what shows it.
fn components(view: &View, state: &DaemonState, now: Instant) -> Vec<Text<'static>> {
    let mut lines: Vec<_> = parts(view, now)
        .into_iter()
        .map(|part| {
            let (mark, colour) = symbol(part.level);
            let proof = match part.name {
                "loop" => format!("tick {}, {} ago", state.tick, seconds(view.age(now))),
                "sensors" => {
                    let oldest = state.sensors.iter().filter_map(|s| s.read_at_ms).min();
                    oldest.map_or_else(String::new, |at| {
                        format!("oldest reading {} ago", ago(state.at_ms, at))
                    })
                }
                "fans" => {
                    let blind = state.groups.iter().filter(|g| !g.has_tach).count();
                    match blind {
                        0 => "every group has a tachometer".to_owned(),
                        _ => format!("{blind} without a tachometer"),
                    }
                }
                "safety" => "forces full speed if the loop or a sensor fails".to_owned(),
                "config" => state.last_reload.map_or_else(
                    || "as of the start".to_owned(),
                    |reload| {
                        let how = if reload.accepted {
                            "loaded"
                        } else {
                            "REJECTED"
                        };
                        format!("{how} {} ago", ago(state.at_ms, reload.timestamp_ms))
                    },
                ),
                _ => state.csv_path.as_ref().map_or_else(
                    || "no CSV file configured".to_owned(),
                    |path| format!("to {}", path.display()),
                ),
            };
            Text::from(vec![
                Span::styled(format!(" {mark} "), Style::new().fg(colour)),
                strong(format!("{:<8}", part.name)),
                Span::raw(format!(" {:<12} ", part.text)),
                quiet(proof),
            ])
        })
        .collect();
    if let Some(daemon) = &view.daemon {
        let up = ago(state.at_ms, daemon.started_ms);
        let (version, protocol) = (&daemon.version, daemon.protocol);
        lines.push(Text::from(quiet(format!(
            "   smartfansd {version}, protocol {protocol}, up for {up}"
        ))));
    }
    lines
}

/// Every problem with what to do about it.
fn problems(view: &View, state: &DaemonState) -> Vec<Text<'static>> {
    if view.lost.is_some() {
        return vec![Text::from(" Nobody can know without a connection".yellow())];
    }
    let mut lines = Vec::new();
    for problem in &view.health.problems {
        let (mark, colour) = symbol(Some(level_of(problem.severity)));
        lines.push(Text::from(vec![
            Span::styled(format!(" {mark} "), Style::new().fg(colour)),
            strong(problem.message.clone()),
            quiet(format!("  for {}", ago(state.at_ms, problem.since_ms))),
        ]));
        if !problem.remedy.is_empty() {
            lines.push(Text::from(format!("   {}", problem.remedy)));
        }
    }
    if lines.is_empty() {
        lines.push(Text::from(quiet(" Nothing")));
    }
    lines
}

/// What happened, newest first.
fn draw_events(frame: &mut Frame, area: Rect, view: &View, state: &DaemonState, back: usize) {
    let total = view.health.events.len();
    let mut block = panel("What happened, newest first");
    let height = usize::from(block.inner(area).height);
    let back = back.min(total.saturating_sub(height));
    if total > height {
        let place = format!(
            " {}-{} of {total}  ↑↓ ",
            back + 1,
            (back + height).min(total)
        );
        block = block.title_bottom(Text::from(quiet(place)).right_aligned());
    }
    let events = view.health.events.iter().rev().skip(back).take(height);
    let lines: Vec<_> = events
        .map(|event| {
            let (mark, colour) = symbol(Some(level_of(event.severity)));
            Text::from(vec![
                quiet(format!(" {:>7} ago ", ago(state.at_ms, event.at_ms))),
                Span::styled(format!("{mark} "), Style::new().fg(colour)),
                Span::raw(event.message.clone()),
            ])
        })
        .collect();
    let text = if lines.is_empty() {
        Paragraph::new(" Nothing yet")
    } else {
        Paragraph::new(lines)
    };
    frame.render_widget(text.block(block), area);
}
