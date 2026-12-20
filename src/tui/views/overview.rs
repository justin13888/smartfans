//! The overview: what is hot, what the fans do about it, and why.
//!
//! With little room, every fan group and sensor gets a line. Numbers are never
//! left out; graphs are. With more, the lines grow, and then become full graphs
//! side by side.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize as _};
use ratatui::text::{Line as Text, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::client::View;
use crate::ipc::{DaemonState, GroupState, SensorState};
use crate::tui::ago;
use crate::tui::graph::{Graph, Line, Mark, past_for};
use crate::tui::parts::level_of;
use crate::tui::style::{FAN, QUIET, frame as outline, heat_colour, panel, quiet, strong, symbol};

/// Least size of a tile with a full graph, borders included.
const TILE: (u16, u16) = (48, 8);
/// Terminal size from which events and tuning fit beside the graphs.
const SIDE: (u16, u16) = (220, 45);
/// Width of that side panel.
const SIDE_WIDTH: u16 = 58;
/// Seconds without a reading that make a gap in a graph.
const GAP: u32 = 5;
/// Temperature at the bottom of every graph.
const COLD: f32 = 20.0;

/// What to show, in order.
pub(in crate::tui) enum Item<'a> {
    /// A fan group.
    Fan(&'a GroupState),
    /// A sensor.
    Sensor(&'a SensorState),
}

/// Every sensor, those that need attention first: unreadable ones, then by
/// distance to the limit.
pub(in crate::tui) fn by_headroom(state: &DaemonState) -> Vec<&SensorState> {
    let mut sensors: Vec<_> = state.sensors.iter().collect();
    let room = |sensor: &SensorState| sensor.headroom().unwrap_or(f32::NEG_INFINITY);
    sensors.sort_by(|a, b| room(a).total_cmp(&room(b)));
    sensors
}

/// Draw the view. `selected` is the index of the fan group that Enter opens.
pub(in crate::tui) fn draw(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    selected: usize,
) {
    let area = if area.width >= SIDE.0 && area.height >= SIDE.1 {
        let [main, side] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(SIDE_WIDTH)]).areas(area);
        draw_side(frame, side, view, state);
        main
    } else {
        area
    };
    let sensors = by_headroom(state);
    if let Some(tiles) = tile(area, state.groups.len(), sensors.len()) {
        let (fans, parts) = tiles.split_at(state.groups.len());
        for (index, (group, area)) in state.groups.iter().zip(fans).enumerate() {
            fan_tile(frame, *area, view, state, group, index == selected);
        }
        for (sensor, area) in sensors.iter().zip(parts) {
            sensor_tile(frame, *area, view, state, sensor);
        }
    } else {
        lists(frame, area, view, state, &sensors, selected);
    }
}

/// Share out the area into a tile for each fan group, then one for each sensor.
/// `None` if they would be too small.
fn tile(area: Rect, fans: usize, sensors: usize) -> Option<Vec<Rect>> {
    let columns = usize::from(area.width / TILE.0);
    if columns < 2 || fans == 0 || sensors == 0 {
        return None;
    }
    // Of all shapes with room for every graph, take the one whose tiles are best to
    // read: three cells wide for each cell of height, or 3 to 2 as seen.
    let shape = |fan_columns: usize, sensor_columns: usize| {
        let width = f32::from(area.width) / (fan_columns + sensor_columns) as f32;
        let height =
            |count: usize, columns: usize| f32::from(area.height / count.div_ceil(columns) as u16);
        let heights = [height(fans, fan_columns), height(sensors, sensor_columns)];
        let fits = width >= f32::from(TILE.0) && heights.iter().all(|h| *h >= f32::from(TILE.1));
        let badness = heights.map(|height| (width / height / 3.0).ln().abs());
        fits.then_some((badness[0] + badness[1], fan_columns, sensor_columns))
    };
    let shapes = (1..=fans.min(columns))
        .flat_map(|fans| (1..=sensors.min(columns)).filter_map(move |s| shape(fans, s)));
    let (_, fan_columns, sensor_columns) = shapes.min_by(|a, b| a.0.total_cmp(&b.0))?;
    let total = (fan_columns + sensor_columns) as u32;
    let [left, right] = Layout::horizontal([
        Constraint::Ratio(fan_columns as u32, total),
        Constraint::Ratio(sensor_columns as u32, total),
    ])
    .areas(area);
    let mut tiles = grid(left, fans, fan_columns);
    tiles.extend(grid(right, sensors, sensor_columns));
    Some(tiles)
}

/// Split an area into `count` tiles. A last row that is not full is stretched.
fn grid(area: Rect, count: usize, columns: usize) -> Vec<Rect> {
    let rows = count.div_ceil(columns);
    let lines = Layout::vertical(vec![Constraint::Fill(1); rows]).split(area);
    let mut tiles = Vec::with_capacity(count);
    for (row, line) in lines.iter().enumerate() {
        let here = columns.min(count - row * columns);
        let cells = Layout::horizontal(vec![Constraint::Fill(1); here]).split(*line);
        tiles.extend(cells.iter().copied());
    }
    tiles
}

/// A fan group as a graph with a title.
fn fan_tile(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    group: &GroupState,
    selected: bool,
) {
    let mut title = vec![
        Span::raw(" "),
        strong(group.id.0.clone()).fg(Color::Reset),
        Span::raw(" ── "),
        strong(percent(group.duty)).fg(FAN),
    ];
    if let Some(speed) = speed(group) {
        title.extend([Span::raw(" ── "), trimmed(speed)]);
    }
    title.push(Span::raw(" "));
    let mut block = outline().title(Text::from(title));
    if selected {
        block = block.border_style(Style::new().fg(FAN));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [reason, graph] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    frame.render_widget(Text::from(Span::raw(group.reason())), reason);
    let past = past_for(graph.width);
    frame.render_widget(duty_graph(view, state, group, past), graph);
}

/// A sensor as a graph with a title.
pub(in crate::tui) fn sensor_tile(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    sensor: &SensorState,
) {
    let mut title = vec![
        Span::raw(" "),
        strong(sensor.name.clone()).fg(Color::Reset),
        Span::raw(" ── "),
        trimmed(reading(sensor)),
    ];
    if let Some(room) = sensor.headroom() {
        title.push(Span::raw(format!(" ── {room:.0} °C to limit")));
    }
    title.push(Span::raw(" "));
    let block = outline().title(Text::from(title));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [cooled, graph] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    frame.render_widget(Text::from(quiet(cooled_by(state, sensor))), cooled);
    let past = past_for(graph.width);
    frame.render_widget(heat_graph(view, state, sensor, past), graph);
}

/// Every fan group and sensor on lines of its own.
fn lists(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    state: &DaemonState,
    sensors: &[&SensorState],
    selected: usize,
) {
    let (fans, count) = (state.groups.len() as u16, sensors.len() as u16);
    let room = area.height.saturating_sub(4);
    // Fans get the first spare lines, and everyone gets the same otherwise.
    let each = (room / (fans + count).max(1)).max(1);
    let spare = room.saturating_sub(each * (fans + count));
    let fan_lines = if fans > 0 && spare >= fans {
        each + 1
    } else {
        each
    };
    // Few sensors need attention at a time, so they give way first.
    let fan_area = (fans * fan_lines + 2).min(area.height.saturating_sub(3));
    let [top, bottom] =
        Layout::vertical([Constraint::Length(fan_area), Constraint::Min(0)]).areas(area);

    let names = state
        .sensors
        .iter()
        .map(|sensor| sensor.name.chars().count());
    let groups = state.groups.iter().map(|group| group.id.0.chars().count());
    let name = names.chain(groups).max().unwrap_or(0).min(16) as u16;

    let fan_items = state.groups.iter().map(Item::Fan).collect();
    section(
        frame,
        top,
        (view, state),
        "Fans",
        fan_items,
        (fan_lines, name),
        Some(selected),
    );
    let items = sensors.iter().map(|sensor| Item::Sensor(sensor)).collect();
    let title = "Temperatures, closest to the limit first";
    section(
        frame,
        bottom,
        (view, state),
        title,
        items,
        (each, name),
        None,
    );
}

/// A frame with a few lines for each item.
fn section(
    frame: &mut Frame,
    area: Rect,
    (view, state): (&View, &DaemonState),
    title: &str,
    items: Vec<Item<'_>>,
    (lines, name): (u16, u16),
    selected: Option<usize>,
) {
    let mut block = panel(title);
    let inner = block.inner(area);
    let fitting = usize::from(inner.height / lines.max(1));
    // Whatever is selected stays visible.
    let skip = selected.map_or(0, |selected| (selected + 1).saturating_sub(fitting));
    let hidden = items.len().saturating_sub(fitting);
    if hidden > 0 {
        let more = format!(" {hidden} more; make the terminal taller ");
        block = block.title_bottom(Text::from(more.yellow()).right_aligned());
    }
    // Name, numbers, graph, words. What does not fit goes from the middle out.
    let (numbers, words) = match items.first() {
        Some(Item::Fan(_)) | None => (17, if inner.width >= 90 { 38 } else { 34 }),
        Some(Item::Sensor(_)) if inner.width >= 90 => (33, 38),
        Some(Item::Sensor(_)) => (33, 0),
    };
    let graph_width = inner.width.saturating_sub(name + numbers + words + 6);
    let past = past_for(graph_width);
    let minutes = past / 60;
    if graph_width >= 8 {
        let when = format!(" last {minutes} min ");
        block = block.title_top(Text::from(quiet(when)).right_aligned());
    }
    frame.render_widget(block, area);

    for (row, item) in items.iter().skip(skip).take(fitting).enumerate() {
        let line = Rect {
            y: inner.y + row as u16 * lines,
            height: lines,
            ..inner
        };
        let [_, name_at, _, numbers_at, _, graph_at, _, words_at] = Layout::horizontal([
            Constraint::Length(1),
            Constraint::Length(name),
            Constraint::Length(2),
            Constraint::Length(numbers),
            Constraint::Length(1),
            Constraint::Length(graph_width),
            Constraint::Length(2),
            Constraint::Min(0),
        ])
        .areas(line);
        let chosen = selected == Some(row + skip);
        let style = if chosen {
            Style::new().bold().reversed()
        } else {
            Style::new().bold()
        };
        let (title, figures, text, graph) = match item {
            Item::Fan(group) => {
                let figures = Text::from(vec![
                    strong(format!("{:>5}", percent(group.duty))).fg(FAN),
                    Span::raw("  "),
                    speed(group).unwrap_or_default(),
                ]);
                let graph = duty_graph(view, state, group, past);
                (
                    group.id.0.as_str(),
                    figures,
                    Span::raw(group.reason()),
                    graph,
                )
            }
            Item::Sensor(sensor) => {
                let limits = format!(
                    "  target {:<3.0} limit {:<3.0}",
                    sensor.target, sensor.limit
                );
                let figures = Text::from(vec![reading(sensor), quiet(limits)]);
                let graph = heat_graph(view, state, sensor, past);
                let text = quiet(cooled_by(state, sensor));
                (sensor.name.as_str(), figures, text, graph)
            }
        };
        frame.render_widget(Paragraph::new(title.to_owned()).style(style), name_at);
        frame.render_widget(figures, numbers_at);
        if graph_width >= 8 {
            frame.render_widget(graph, graph_at);
        }
        frame.render_widget(Text::from(text), words_at);
    }
}

/// Recent events and how well everything is tuned.
fn draw_side(frame: &mut Frame, area: Rect, view: &View, state: &DaemonState) {
    let tuning = view.tuning.groups.len() as u16 * 4 + 1;
    let [top, bottom] =
        Layout::vertical([Constraint::Length(tuning.max(3)), Constraint::Min(0)]).areas(area);
    let mut lines = Vec::new();
    for group in &view.tuning.groups {
        lines.push(Text::from(vec![
            strong(group.id.0.clone()),
            Span::raw(format!(": {}", group.advice.finding.name())),
        ]));
        lines.push(Text::from(format!("  {}", group.advice.reason)));
        if let Some(change) = &group.advice.change {
            lines.push(Text::from(format!("  {change}")));
        }
    }
    let wrap = ratatui::widgets::Wrap { trim: false };
    frame.render_widget(Paragraph::new(lines).wrap(wrap).block(panel("Tuning")), top);

    let events = view.health.events.iter().rev().map(|event| {
        let (mark, colour) = symbol(Some(level_of(event.severity)));
        Text::from(vec![
            Span::styled(mark, Style::new().fg(colour)),
            quiet(format!(" {:>7}  ", ago(state.at_ms, event.at_ms))),
            Span::raw(event.message.clone()),
        ])
    });
    let lines: Vec<_> = events.take(bottom.height.into()).collect();
    frame.render_widget(Paragraph::new(lines).block(panel("What happened")), bottom);
}

/// A duty over time.
pub(in crate::tui) fn duty_graph<'a>(
    view: &'a View,
    state: &DaemonState,
    group: &GroupState,
    past: u32,
) -> Graph<'a> {
    let duties = view.history.duties.get(&group.id.0);
    let duties = duties.map_or(&[][..], Vec::as_slice);
    let values = duties.iter().map(|duty| duty.map(|duty| duty * 100.0));
    Graph {
        lines: vec![Line {
            times: &view.history.times_ms,
            values: values.collect(),
            colour: FAN,
        }],
        marks: vec![Mark {
            at: group.floor * 100.0,
            name: "floor",
            colour: QUIET,
        }],
        scale: (0.0, 100.0),
        unit: " %",
        end: state.at_ms,
        past,
        gap: GAP,
    }
}

/// A temperature over time, from cold to its limit.
pub(in crate::tui) fn heat_graph<'a>(
    view: &'a View,
    state: &DaemonState,
    sensor: &SensorState,
    past: u32,
) -> Graph<'a> {
    let values = view.history.sensors.get(&sensor.id.0);
    let mark = |at, name, colour| Mark { at, name, colour };
    let now = sensor.value.unwrap_or(sensor.limit);
    Graph {
        lines: vec![Line {
            times: &view.history.times_ms,
            values: values.cloned().unwrap_or_default(),
            colour: heat_colour(now, sensor.target, sensor.ceiling),
        }],
        marks: vec![
            mark(sensor.target, "target", QUIET),
            mark(sensor.limit, "limit", Color::Red),
        ],
        scale: (COLD, sensor.limit),
        unit: "",
        end: state.at_ms,
        past,
        gap: GAP,
    }
}

/// The latest reading.
fn reading(sensor: &SensorState) -> Span<'static> {
    match sensor.value {
        Some(value) => {
            strong(format!("{value:>5.1} °C")).fg(heat_colour(value, sensor.target, sensor.ceiling))
        }
        None => strong("✖ FAILED").fg(Color::Red),
    }
}

/// A fan's speed, or why there is none.
pub(in crate::tui) fn speed(group: &GroupState) -> Option<Span<'static>> {
    match group.rpm {
        Some(0) if group.is_stopped() => Some(strong("  ✖ 0 RPM").fg(Color::Red)),
        Some(rpm) => Some(Span::raw(format!("{rpm:>5} RPM"))),
        None if group.is_stopped() => Some(strong("✖ no RPM").fg(Color::Red)),
        None if group.simulated => Some(quiet("simulated")),
        None => None,
    }
}

/// The same text without the space that lines up columns.
fn trimmed(mut span: Span<'static>) -> Span<'static> {
    span.content = span.content.trim().to_owned().into();
    span
}

/// Which fans cool a sensor.
fn cooled_by(state: &DaemonState, sensor: &SensorState) -> String {
    let cools = |group: &&GroupState| group.cools.iter().any(|edge| edge.sensor == sensor.name);
    let groups: Vec<_> = state.groups.iter().filter(cools).collect();
    let names: Vec<_> = groups.iter().map(|group| group.id.0.as_str()).collect();
    format!("cooled by {}", names.join(", "))
}

/// A share as a percentage.
pub(in crate::tui) fn percent(share: f32) -> String {
    format!("{:.0} %", share * 100.0)
}

/// Nothing to show yet.
pub(in crate::tui) fn draw_empty(frame: &mut Frame, area: Rect) {
    let text = "Waiting for the first readings from smartfansd.";
    let block = Block::new().borders(Borders::NONE);
    frame.render_widget(Paragraph::new(text).block(block).centered(), area);
}
