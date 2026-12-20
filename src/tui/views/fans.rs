//! One fan group: what it did, and every step from the readings to the fans.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize as _};
use ratatui::text::{Line as Text, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::client::View;
use crate::ipc::{DaemonState, DecidedBy, GroupState, Motion};
use crate::tui::graph::{Graph, Line, Mark};
use crate::tui::style::{FAN, QUIET, heat_colour, panel, quiet, strong};

use super::overview::{percent, sensor_tile, speed};

/// How much of the past to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::tui) enum Past {
    /// Five minutes, every second.
    #[default]
    Minutes,
    /// An hour, every second.
    Hour,
    /// A day, every minute.
    Day,
}

impl Past {
    /// The next longer one, or the shortest.
    pub(in crate::tui) fn next(self) -> Self {
        match self {
            Self::Minutes => Self::Hour,
            Self::Hour => Self::Day,
            Self::Day => Self::Minutes,
        }
    }

    /// Its name, its length in seconds, and what counts as a gap.
    fn describe(self) -> (&'static str, u32, u32) {
        match self {
            Self::Minutes => ("last 5 min", 300, 5),
            Self::Hour => ("last hour", 3_600, 60),
            Self::Day => ("last 24 h", 86_400, 180),
        }
    }
}

/// Draw the view.
pub(in crate::tui) fn draw(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    selected: usize,
    past: Past,
) {
    let Some(group) = state.groups.get(selected) else {
        return super::overview::draw_empty(frame, area);
    };
    let [names, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    draw_names(frame, names, state, selected);

    let steps = steps(view, state, group);
    let height = steps.len() as u16 + 2;
    let (graphs, text) = if area.width >= 140 {
        let [graphs, text] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(66)]).areas(body);
        let [text, below] =
            Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(text);
        draw_parts(frame, below, view, state, group);
        (graphs, text)
    } else {
        // The steps are what this view is for, so graphs get the rest.
        let height = height.min(body.height);
        let [graphs, text] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(height)]).areas(body);
        (graphs, text)
    };
    let wrap = Wrap { trim: false };
    let steps = Paragraph::new(steps).wrap(wrap).block(panel("Why"));
    frame.render_widget(steps, text);

    let (name, _, _) = past.describe();
    let duty = duty_graph(view, state, group, past);
    let has_speed = group.has_tach && !group.simulated;
    if !has_speed || graphs.height < 12 {
        graph_panel(frame, graphs, format!("Duty, {name}"), duty);
        return;
    }
    let halves = [Constraint::Fill(1), Constraint::Fill(1)];
    let [top, bottom] = Layout::vertical(halves).areas(graphs);
    graph_panel(frame, top, format!("Duty, {name}"), duty);
    let speeds = speed_graph(view, state, group, past);
    graph_panel(frame, bottom, format!("Speed in RPM, {name}"), speeds);
}

/// The temperatures of the parts that a group cools, as far as they fit.
fn draw_parts(frame: &mut Frame, area: Rect, view: &View, state: &DaemonState, group: &GroupState) {
    let fitting = usize::from(area.height / 8).min(group.cools.len());
    let places = Layout::vertical(vec![Constraint::Fill(1); fitting]).split(area);
    for (edge, place) in group.cools.iter().zip(places.iter()) {
        let sensor = state.sensors.iter().find(|s| s.name == edge.sensor);
        if let Some(sensor) = sensor {
            sensor_tile(frame, *place, view, state, sensor);
        }
    }
}

/// The names of all groups, with the selected one marked.
pub(in crate::tui) fn draw_names(
    frame: &mut Frame,
    area: Rect,
    state: &DaemonState,
    selected: usize,
) {
    let names = state.groups.iter().enumerate().map(|(index, group)| {
        let name = format!(" {} ", group.id);
        if index == selected {
            Span::styled(name, Style::new().bold().reversed())
        } else {
            Span::raw(name)
        }
    });
    let mut line = vec![quiet(" ↑↓ ")];
    line.extend(names);
    frame.render_widget(Text::from(line), area);
}

/// A graph with a frame, if there is room.
pub(in crate::tui) fn graph_panel(frame: &mut Frame, area: Rect, title: String, graph: Graph) {
    if area.height < 4 {
        return;
    }
    let block = panel(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(graph, inner);
}

/// The duty over time.
pub(in crate::tui) fn duty_graph<'a>(
    view: &'a View,
    state: &DaemonState,
    group: &GroupState,
    past: Past,
) -> Graph<'a> {
    let history = if past == Past::Day {
        &view.day
    } else {
        &view.history
    };
    let duties = history.duties.get(&group.id.0);
    let duties = duties.map_or(&[][..], Vec::as_slice);
    let (_, secs, gap) = past.describe();
    let mark = |at: f32, name| Mark {
        at: at * 100.0,
        name,
        colour: QUIET,
    };
    let mut marks = vec![mark(group.floor, "floor")];
    if group.ceiling < 1.0 {
        marks.push(mark(group.ceiling, "ceiling"));
    }
    Graph {
        lines: vec![Line {
            times: &history.times_ms,
            values: duties
                .iter()
                .map(|duty| duty.map(|duty| duty * 100.0))
                .collect(),
            colour: FAN,
        }],
        marks,
        scale: (0.0, 100.0),
        unit: " %",
        end: state.at_ms,
        past: secs,
        gap,
    }
}

/// The fan speed over time.
fn speed_graph<'a>(
    view: &'a View,
    state: &DaemonState,
    group: &GroupState,
    past: Past,
) -> Graph<'a> {
    let history = if past == Past::Day {
        &view.day
    } else {
        &view.history
    };
    let speeds = history.rpms.get(&group.id.0);
    let speeds = speeds.map_or(&[][..], Vec::as_slice);
    let highest = speeds.iter().copied().flatten().max().unwrap_or(0);
    let tops = [1_000, 1_500, 2_000, 3_000, 5_000, 10_000];
    let top = tops.into_iter().find(|top| highest <= *top);
    let (_, secs, gap) = past.describe();
    Graph {
        lines: vec![Line {
            times: &history.times_ms,
            values: speeds.iter().map(|rpm| rpm.map(|rpm| rpm as f32)).collect(),
            colour: FAN,
        }],
        marks: Vec::new(),
        scale: (0.0, top.unwrap_or(highest) as f32),
        unit: "",
        end: state.at_ms,
        past: secs,
        gap,
    }
}

/// Every step from the readings to the fans, in order.
fn steps(view: &View, state: &DaemonState, group: &GroupState) -> Vec<Text<'static>> {
    let width = group.cools.iter().map(|edge| edge.sensor.chars().count());
    let width = width.max().unwrap_or(0).max(6);
    let mut lines = vec![Text::from(quiet(format!(
        " {:<width$}      now   averaged   asks for",
        "sensor"
    )))];
    for edge in &group.cools {
        let sensor = state.sensors.iter().find(|s| s.name == edge.sensor);
        let mut line = vec![Span::raw(format!(" {:<width$}  ", edge.sensor))];
        let celsius = |value: Option<f32>| match value {
            Some(value) => format!("{value:>5.1} °C"),
            None => "  FAILED".to_owned(),
        };
        if let Some(sensor) = sensor {
            let colour = sensor.value.map_or(Color::Red, |value| {
                heat_colour(value, sensor.target, sensor.ceiling)
            });
            line.push(strong(celsius(sensor.value)).fg(colour));
            line.push(Span::raw(format!("   {}", celsius(sensor.steady))));
        }
        let demand = edge.demand.map_or("?".to_owned(), percent);
        line.push(strong(format!("   {demand:>6}")));
        if edge.weight < 1.0 {
            line.push(quiet(format!("  weight {}", edge.weight)));
        }
        if edge.urgent {
            line.push(strong("  past its ceiling").fg(Color::Red));
        } else if group.follows.as_ref() == Some(&edge.sensor) {
            line.push(strong("  decides").fg(FAN));
        }
        lines.push(Text::from(line));
    }
    lines.push(Text::default());

    let step = |name: &str, text: Vec<Span<'static>>| {
        let mut line = vec![quiet(format!(" {name:<9}"))];
        line.extend(text);
        Text::from(line)
    };
    let goal = percent(group.goal);
    let goal = match group.decided_by {
        DecidedBy::Controller if group.follows.is_some() => format!("{goal}, the most asked for"),
        DecidedBy::Controller => format!("{goal}, its floor, as nothing asks for more"),
        DecidedBy::Pin => {
            let secs = group.pinned.as_ref().map_or(0, |pinned| pinned.secs_left);
            format!(
                "{goal}, pinned for {} more min (c cancels)",
                secs.div_ceil(60)
            )
        }
        DecidedBy::Calibration => format!("{goal}, held for the calibration"),
        DecidedBy::Fault => "100 % until smartfansd is restarted".to_owned(),
    };
    lines.push(step("goal", vec![Span::raw(goal)]));
    let now = match group.motion {
        Motion::Rising => "speeding up".to_owned(),
        Motion::Falling => "slowing down".to_owned(),
        Motion::Resting if group.rest_secs > 0 && group.goal != group.duty => {
            format!("resting for {} s before it moves again", group.rest_secs)
        }
        Motion::Resting => "steady".to_owned(),
    };
    let duty = strong(percent(group.duty)).fg(FAN);
    lines.push(step("duty", vec![duty, Span::raw(format!(", {now}"))]));

    let mut trouble = view.health.problems.iter();
    let trouble = trouble.find(|problem| problem.key.starts_with("channel:"));
    let written = if state.observing {
        Span::raw("no: the daemon only observes")
    } else if let Some(problem) = trouble {
        strong(format!("✖ {}", problem.message)).fg(Color::Red)
    } else {
        Span::raw("yes, and checked")
    };
    lines.push(step("written", vec![written]));
    let turning = if group.has_tach {
        speed(group).unwrap_or_default()
    } else {
        Span::raw("unknown: without tach_channel, nobody notices if it stops").yellow()
    };
    lines.push(step("turning", vec![turning]));
    lines
}
