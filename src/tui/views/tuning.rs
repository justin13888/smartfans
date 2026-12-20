//! Whether the settings suit the machine, and how anyone can tell.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize as _};
use ratatui::text::{Line as Text, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::client::{Level, View};
use crate::ipc::DaemonState;
use crate::tui::graph::{Graph, Line};
use crate::tui::style::{FAN, panel, quiet, strong, symbol};
use crate::tuning::{Comparison, Finding, GroupTuning, SelfTuner, TuningReport};

use super::fans::{Past, draw_names, duty_graph, graph_panel};
use super::overview::percent;

/// Least height of a graph with its frame.
const GRAPH: u16 = 8;
/// Colour of the self-tuner's duty.
const TUNER: Color = Color::Magenta;

/// Draw the view.
pub(in crate::tui) fn draw(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    selected: usize,
) {
    let report = &view.tuning;
    let pair = (report.groups.get(selected), state.groups.get(selected));
    let (Some(group), Some(fans)) = pair else {
        return super::overview::draw_empty(frame, area);
    };
    let [names, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    draw_names(frame, names, state, selected);

    let verdict = verdict(group);
    let signals = signals(report, group);
    let tuner = self_tuner(group);
    let calibration = calibration(state, group);
    let wide = area.width >= 140;
    let (left, right) = if wide {
        let halves = [Constraint::Fill(1), Constraint::Fill(1)];
        let [left, right] = Layout::horizontal(halves).areas(body);
        (left, Some(right))
    } else {
        (body, None)
    };
    let mut sections = vec![
        (group.advice.finding.name().to_owned(), verdict),
        ("What was measured".to_owned(), signals),
    ];
    let more = [
        ("Calibration".to_owned(), calibration),
        ("Self-tuner, for comparison only".to_owned(), tuner),
    ];
    let graph = match &group.self_tuner {
        SelfTuner::Compared(found) if found.hour.len() > 1 => Some(found),
        _ => None,
    };
    let rest = if let Some(right) = right {
        let below = stack(frame, left, sections);
        if below.height >= GRAPH {
            let duty = duty_graph(view, state, fans, Past::Day);
            graph_panel(frame, below, "Duty, last 24 h".to_owned(), duty);
        }
        stack(frame, right, more.into())
    } else {
        sections.extend(more);
        stack(frame, left, sections)
    };
    if let Some(found) = graph
        && rest.height >= GRAPH
    {
        draw_comparison(frame, rest, found);
    }
}

/// Draw sections one below the other. Returns what is left.
fn stack(frame: &mut Frame, area: Rect, sections: Vec<(String, Vec<Text<'static>>)>) -> Rect {
    let inner = area.width.saturating_sub(2).max(1);
    let mut rest = area;
    for (title, lines) in sections {
        let rows = lines
            .iter()
            .map(|line| (line.width() as u16).div_ceil(inner).max(1));
        let height = (rows.sum::<u16>() + 2).min(rest.height);
        // A frame around nothing says nothing.
        if height < 3 {
            let place = Rect {
                y: area.bottom().saturating_sub(1),
                height: 1.min(area.height),
                ..area
            };
            let more = Text::from(" more below; make the terminal taller ".yellow());
            frame.render_widget(more.right_aligned(), place);
            return Rect::default();
        }
        let [here, below] =
            Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(rest);
        let text = Paragraph::new(lines).wrap(Wrap { trim: false });
        frame.render_widget(text.block(panel(title)), here);
        rest = below;
    }
    rest
}

/// The duties of the curves and of the self-tuner over the last hour.
fn draw_comparison(frame: &mut Frame, area: Rect, found: &Comparison) {
    let times: Vec<u64> = (0..found.hour.len() as u64).map(|at| at * 60_000).collect();
    let line = |values: Vec<f32>, colour| Line {
        times: &times,
        values: values.into_iter().map(|duty| Some(duty * 100.0)).collect(),
        colour,
    };
    let curves = found.hour.iter().map(|pair| pair.0).collect();
    let tuner = found.hour.iter().map(|pair| pair.1).collect();
    let end = times.last().copied().unwrap_or(0);
    let graph = Graph {
        lines: vec![line(tuner, TUNER), line(curves, FAN)],
        marks: Vec::new(),
        scale: (0.0, 100.0),
        unit: " %",
        end,
        past: (end / 1_000).max(1) as u32,
        gap: 180,
    };
    let title = "Duty: curves green, self-tuner magenta".to_owned();
    graph_panel(frame, area, title, graph);
}

/// The conclusion, its reason and what to change.
fn verdict(group: &GroupTuning) -> Vec<Text<'static>> {
    let level = match group.advice.finding {
        Finding::WellTuned => Level::Good,
        Finding::NotEnoughAirflow => Level::Warning,
        _ => Level::Notice,
    };
    let (mark, colour) = symbol(Some(level));
    let mut lines = vec![Text::from(vec![
        Span::styled(format!(" {mark} "), Style::new().fg(colour)),
        Span::raw(group.advice.reason.clone()),
    ])];
    if let Some(change) = &group.advice.change {
        lines.push(Text::from(strong(format!("   {change}"))));
    }
    for note in &group.notes {
        lines.push(Text::from(format!("   {note}")));
    }
    lines
}

/// The signals for the fans and for what they cool.
fn signals(report: &TuningReport, group: &GroupTuning) -> Vec<Text<'static>> {
    let mut lines = vec![Text::from(quiet(
        "            moves  turns   average  at floor  at ceiling",
    ))];
    for (name, signals) in [("last hour", &group.hour), ("last 24 h", &group.day)] {
        lines.push(Text::from(vec![
            quiet(format!(" {name}  ")),
            Span::raw(format!(
                "{:>3.0}/h  {:>3.0}/h   {:>7}  {:>8}  {:>10}",
                signals.movements,
                signals.reversals,
                percent(signals.duty),
                percent(signals.at_floor),
                percent(signals.at_ceiling),
            )),
        ]));
    }
    lines.push(Text::default());
    let width = report.sensors.iter().map(|s| s.name.chars().count()).max();
    let width = width.unwrap_or(0).max(9);
    let heading = format!(
        " {:<width$}  average  highest  past target  past ceiling",
        "in 24 h"
    );
    lines.push(Text::from(quiet(heading)));
    for sensor in &report.sensors {
        let day = &sensor.day;
        lines.push(Text::from(format!(
            " {:<width$}  {:>4.0} °C  {:>4.0} °C  {:>11}  {:>12}",
            sensor.name,
            day.average,
            day.highest,
            percent(day.past_target),
            percent(day.past_ceiling),
        )));
    }
    lines
}

/// How much the group cools each part.
fn calibration(state: &DaemonState, group: &GroupTuning) -> Vec<Text<'static>> {
    if let Some(running) = &state.calibration {
        let speed = if running.high { "fast" } else { "slow" };
        return vec![
            Text::from(format!(
                " Running {} {speed}: step {} of {}, {} min left",
                running.group,
                running.step,
                running.steps,
                running.secs_left.div_ceil(60),
            )),
            Text::from(quiet(" Keep the load steady. c stops it")),
        ];
    }
    let Some(found) = &group.calibration else {
        return vec![Text::from(
            " Not done yet. m measures how much each group cools each part, which takes \
             15 min per group. Keep the machine under a steady load meanwhile",
        )];
    };
    let heading = format!(
        " {} from {} to {}, {} ago:",
        group.id,
        percent(found.low),
        percent(found.high),
        crate::tui::ago(state.at_ms, found.at_ms),
    );
    let mut lines = vec![Text::from(quiet(heading))];
    let width = found.effects.iter().map(|e| e.sensor.chars().count()).max();
    let width = width.unwrap_or(0);
    for effect in &found.effects {
        let name = format!(" {:<width$}  ", effect.sensor);
        let result = if effect.is_measurable() {
            let lag = effect
                .lag_secs
                .map_or(String::new(), |lag| format!(", after {lag:.0} s"));
            format!(
                "{:>4.1} °C cooler (± {:.1}){lag}",
                effect.cooler, effect.uncertainty
            )
        } else {
            "no measurable effect".to_owned()
        };
        lines.push(Text::from(format!("{name}{result}")));
    }
    lines
}

/// What the self-tuner would have done.
fn self_tuner(group: &GroupTuning) -> Vec<Text<'static>> {
    let found = match &group.self_tuner {
        SelfTuner::Waiting { reason } => return vec![Text::from(format!(" {reason}"))],
        SelfTuner::Compared(found) => found,
    };
    let hours = found.tuner.minutes / 60.0;
    let heading = format!(" over {hours:.1} h            curves   self-tuner");
    let mut lines = vec![Text::from(quiet(heading))];
    let mut row = |name: &str, curves: String, tuner: String| {
        lines.push(Text::from(vec![
            quiet(format!(" {name:<18}")),
            Span::styled(format!("{curves:>10}"), Style::new().fg(FAN)),
            Span::styled(format!("{tuner:>13}"), Style::new().fg(TUNER)),
        ]));
    };
    let (curves, tuner) = (&found.curves, &found.tuner);
    row("average duty", percent(curves.duty), percent(tuner.duty));
    let rate = |count: f32| format!("{count:.0}/h");
    row("moves", rate(curves.movements), rate(tuner.movements));
    row("turns", rate(curves.reversals), rate(tuner.reversals));
    for part in &found.highest {
        let celsius = |value: f32| format!("{value:.0} °C");
        let name = format!("{} at most", part.sensor);
        row(&name, celsius(part.curves), celsius(part.tuner));
    }
    if found.gain_scale < 1.0 {
        lines.push(Text::from(quiet(format!(
            " It turned round too often and calmed itself to {} of its gain",
            percent(found.gain_scale),
        ))));
    }
    lines
}
