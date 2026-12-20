//! The TUI on made-up data, without a daemon.
//!
//! ```text
//! cargo run --example tui_demo                # try it
//! cargo run --example tui_demo -- monitor.svg # draw it, for the README
//! ```

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

use std::fmt::Write as _;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::style::{Color, Modifier};
use smartfans::ipc::{DaemonState, InMemoryTransport, IpcClient, SensorSnapshot};
use smartfans::telemetry::TelemetryFrame;
use smartfans::testkit::FakeDaemon;
use smartfans::tui::{App, run_app};
use smartfans::types::{GroupId, SensorId};

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let (client_side, server_side) = InMemoryTransport::pair();
    let config = include_str!("../dist/config.example.toml").to_owned();
    tokio::spawn(
        FakeDaemon::new(state())
            .with_config(config)
            .serve(server_side),
    );
    let mut app = App::with_client(IpcClient::new(client_side));
    let Some(path) = std::env::args().nth(1) else {
        return Ok(run_app(app).await?);
    };
    app.refresh().await;
    let mut terminal = Terminal::new(TestBackend::new(92, 17))?;
    terminal.draw(|frame| app.draw(frame))?;
    std::fs::write(path, svg(terminal.backend().buffer()))?;
    Ok(())
}

/// A workload arriving: the CPU heats up and the fans ease after it.
fn state() -> DaemonState {
    const TICKS: usize = 300;
    let sensors: [(&str, f32, f32, f32); 4] = [
        ("k10temp:Tctl", 46.0, 33.0, 18.0),
        ("amdgpu:junction", 44.0, 18.0, 40.0),
        ("nvme:Composite", 41.0, 9.0, 90.0),
        ("drivetemp:temp1", 34.0, 3.0, 200.0),
    ];
    let mut state = DaemonState::default();
    for tick in 0..TICKS {
        let mut frame = TelemetryFrame::new(tick as u64 * 1_000);
        for (index, (id, idle, rise, lag)) in sensors.iter().enumerate() {
            let since = tick as f32 - 262.0;
            let load = if since > 0.0 {
                1.0 - (-since / lag).exp()
            } else {
                0.0
            };
            let wobble = (tick as f32 * (0.9 + index as f32 * 0.37)).sin();
            let value = idle + rise * load + wobble * 0.04 * rise;
            frame.sensors.insert((*id).to_owned(), value);
        }
        state.history.push(frame);
    }
    if let Some(last) = state.history.last() {
        for (id, value) in &last.sensors {
            let snapshot = SensorSnapshot {
                value: *value,
                timestamp_ms: last.timestamp_ms,
            };
            state.sensors.insert(SensorId::from(id.as_str()), snapshot);
        }
    }
    for (group, duty, rpm, sensor) in [
        ("front_intake", 0.42, 870, "cpu"),
        ("drive_bay", 0.31, 640, "disk"),
        ("top_exhaust", 0.36, 790, "gpu"),
    ] {
        let group = GroupId::from(group);
        state.commands.insert(group.clone(), duty);
        state.tachs.insert(group.clone(), Some(rpm));
        state.binding_rules.insert(group, sensor.to_owned());
    }
    state
}

/// Cell size in the drawing.
const CELL: (f32, f32) = (8.4, 18.0);
/// Space around the terminal.
const MARGIN: f32 = 14.0;

/// Draw a terminal buffer. Lines and blocks become shapes, because fonts leave
/// gaps between them.
fn svg(buffer: &Buffer) -> String {
    let (columns, rows) = (buffer.area.width, buffer.area.height);
    let width = f32::from(columns) * CELL.0 + 2.0 * MARGIN;
    let height = f32::from(rows) * CELL.1 + 2.0 * MARGIN;
    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {width} {height}\" \
         role=\"img\" aria-label=\"The smartfans terminal monitor\">\n\
         <rect width=\"100%\" height=\"100%\" rx=\"10\" fill=\"#161b22\"/>\n\
         <g font-family=\"ui-monospace,SFMono-Regular,Menlo,Consolas,'DejaVu Sans Mono',monospace\" \
         font-size=\"14\" xml:space=\"preserve\">\n",
    );
    for y in 0..rows {
        let mut x = 0;
        while x < columns {
            let cell = &buffer[(x, y)];
            let (left, top) = (
                MARGIN + f32::from(x) * CELL.0,
                MARGIN + f32::from(y) * CELL.1,
            );
            if let Some(shape) = shape(cell, left, top) {
                out.push_str(&shape);
                x += 1;
                continue;
            }
            let same = |other: &Cell| {
                other.fg == cell.fg
                    && other.modifier == cell.modifier
                    && shape(other, 0.0, 0.0).is_none()
            };
            let end = (x..columns)
                .find(|&column| !same(&buffer[(column, y)]))
                .unwrap_or(columns);
            let text: String = (x..end)
                .map(|column| buffer[(column, y)].symbol())
                .collect();
            push_text(&mut out, cell, &text, left, top);
            x = end;
        }
    }
    out.push_str("</g>\n</svg>\n");
    out
}

/// Add a run of same-styled text.
fn push_text(out: &mut String, cell: &Cell, text: &str, left: f32, top: f32) {
    let length = text.chars().count() as f32 * CELL.0;
    let reversed = cell.modifier.contains(Modifier::REVERSED);
    if reversed {
        let fill = colour(cell.fg);
        let _ = writeln!(
            out,
            "<rect x=\"{left:.1}\" y=\"{top:.1}\" width=\"{length:.1}\" height=\"{}\" rx=\"3\" fill=\"{fill}\"/>",
            CELL.1,
        );
    }
    if text.trim().is_empty() {
        return;
    }
    let fill = if reversed { "#161b22" } else { colour(cell.fg) };
    let weight = if cell.modifier.contains(Modifier::BOLD) {
        " font-weight=\"600\""
    } else {
        ""
    };
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let _ = writeln!(
        out,
        "<text x=\"{left:.1}\" y=\"{:.1}\" textLength=\"{length:.1}\" fill=\"{fill}\"{weight}>{text}</text>",
        top + 13.5,
    );
}

/// The shape for a line-drawing or block character, if it is one.
fn shape(cell: &Cell, left: f32, top: f32) -> Option<String> {
    let character = cell.symbol().chars().next()?;
    let (width, height) = CELL;
    let fill = colour(cell.fg);
    let (middle, centre) = (left + width / 2.0, top + height / 2.0);
    let (right, bottom) = (left + width, top + height);
    let path = match character {
        '─' => format!("M{left:.1} {centre:.1}H{right:.1}"),
        '│' => format!("M{middle:.1} {top:.1}V{bottom:.1}"),
        '╭' => format!("M{middle:.1} {bottom:.1}Q{middle:.1} {centre:.1} {right:.1} {centre:.1}"),
        '╮' => format!("M{left:.1} {centre:.1}Q{middle:.1} {centre:.1} {middle:.1} {bottom:.1}"),
        '╰' => format!("M{middle:.1} {top:.1}Q{middle:.1} {centre:.1} {right:.1} {centre:.1}"),
        '╯' => format!("M{left:.1} {centre:.1}Q{middle:.1} {centre:.1} {middle:.1} {top:.1}"),
        '▁'..='█' | '░' => {
            let (level, opacity) = match character {
                '░' => (8, 0.2),
                _ => (character as u32 - '▁' as u32 + 1, 1.0),
            };
            let tall = (height - 4.0) * level as f32 / 8.0;
            return Some(format!(
                "<rect x=\"{left:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{tall:.1}\" fill=\"{fill}\" opacity=\"{opacity}\"/>\n",
                bottom - 2.0 - tall,
                width + 0.2,
            ));
        }
        _ => return None,
    };
    Some(format!(
        "<path d=\"{path}\" stroke=\"{fill}\" fill=\"none\"/>\n"
    ))
}

/// Terminal colours on a dark background.
fn colour(colour: Color) -> &'static str {
    match colour {
        Color::DarkGray => "#57606a",
        Color::Cyan => "#56b6c2",
        Color::Green => "#7ec87e",
        Color::Yellow => "#e5c07b",
        Color::Red => "#f47067",
        _ => "#d7dce2",
    }
}
