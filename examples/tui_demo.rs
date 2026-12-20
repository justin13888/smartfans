//! The TUI on a simulated PC, which runs the real control loop.
//!
//! ```text
//! cargo run --example tui_demo                           # try it
//! cargo run --example tui_demo -- --scenario stalled-fan # with trouble after 10 s
//! cargo run --example tui_demo -- --draw monitor.svg     # draw it, for the README
//! ```

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Parser;
use clap::builder::PossibleValuesParser;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::style::{Color, Modifier};
use smartfans::client::follow;
use smartfans::testkit::{Scenario, SimulatedPc};
use smartfans::tui::App;
use tokio_util::sync::CancellationToken;

/// Try the TUI without any hardware.
#[derive(Parser)]
struct Args {
    /// What happens 10 seconds after the start.
    #[arg(long, default_value = "daily", value_parser = scenarios())]
    scenario: String,
    /// Draw it to this SVG file instead.
    #[arg(long)]
    draw: Option<PathBuf>,
    /// Columns of the drawing.
    #[arg(long, default_value_t = 100)]
    width: u16,
    /// Rows of the drawing.
    #[arg(long, default_value_t = 26)]
    height: u16,
}

/// The names of all scenarios.
fn scenarios() -> PossibleValuesParser {
    Scenario::ALL.map(|(name, _)| name).into()
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args = Args::parse();
    let dir = tempfile::tempdir()?;
    let socket = dir.path().join("socket");
    let scenario = Scenario::named(&args.scenario).unwrap_or_default();
    // Enough of the past to fill the graphs and to judge the tuning by.
    eprintln!("Simulating the last three hours...");
    let past = Duration::from_secs(3 * 3_600);
    let mut pc = SimulatedPc::new(dir.path(), scenario, past);
    pc.calibrate();
    pc.run_for(past - Duration::from_secs(1_802));
    tokio::spawn(pc.serve(socket.clone(), CancellationToken::new()));
    let Some(path) = args.draw else {
        return Ok(smartfans::tui::run(&socket).await?);
    };

    let mut app = App::default();
    let mut news = follow(socket, "demo");
    while app.view.state.as_ref().is_none_or(|state| state.tick == 0) {
        let event = news.recv().await.expect("the simulation goes on");
        app.apply(event, Instant::now());
    }
    let mut terminal = Terminal::new(TestBackend::new(args.width, args.height))?;
    terminal.draw(|frame| app.draw(frame, Instant::now()))?;
    std::fs::write(path, svg(terminal.backend().buffer()))?;
    Ok(())
}

/// Cell size in the drawing.
const CELL: (f32, f32) = (8.4, 18.0);
/// Space around the terminal.
const MARGIN: f32 = 14.0;

/// Draw a terminal buffer. Lines and dots become shapes, because fonts leave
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

/// The shape for a line-drawing or braille character, if it is one.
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
        '\u{2801}'..='\u{28ff}' => return Some(dots(character, left, top, fill)),
        _ => return None,
    };
    Some(format!(
        "<path d=\"{path}\" stroke=\"{fill}\" fill=\"none\"/>\n"
    ))
}

/// The dots of a braille character.
fn dots(character: char, left: f32, top: f32, fill: &str) -> String {
    let set = character as u32 - 0x2800;
    let places = [
        (0, 0),
        (0, 1),
        (0, 2),
        (1, 0),
        (1, 1),
        (1, 2),
        (0, 3),
        (1, 3),
    ];
    let mut out = String::new();
    for (bit, (x, y)) in places.into_iter().enumerate() {
        if set & (1 << bit) != 0 {
            let across = left + (f32::from(x as u8) + 0.5) * CELL.0 / 2.0;
            let down = top + (f32::from(y as u8) + 0.5) * CELL.1 / 4.0;
            let _ = writeln!(
                out,
                "<circle cx=\"{across:.1}\" cy=\"{down:.1}\" r=\"1.3\" fill=\"{fill}\"/>"
            );
        }
    }
    out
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
