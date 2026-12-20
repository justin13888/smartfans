//! Terminal UI: shows what the daemon does and why.
//!
//! It runs unprivileged and never touches hardware: everything it shows comes
//! from the daemon, and everything it does is a request to it.
//!
//! The connection, the keyboard and commands each run on their own, so keys work
//! whatever the daemon does. [`App`] holds what is shown and knows none of them.

mod app;
mod graph;
mod orders;
mod parts;
mod style;
#[cfg(test)]
mod tests;
mod views;

use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEvent, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

use crate::client::{News, follow};

pub use app::{App, Effect, Tab};
pub use orders::Order;

/// How often to redraw if nothing happens, so that ages go on.
const REDRAW: Duration = Duration::from_millis(500);

/// Why the terminal UI cannot go on.
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    /// The terminal cannot be used.
    #[error("terminal error: {0}")]
    Terminal(#[from] io::Error),
}

/// Run the TUI for the daemon at `socket`, whether or not it is there.
///
/// # Errors
///
/// Returns [`TuiError`] if the terminal cannot be used.
pub async fn run(socket: &Path) -> Result<(), TuiError> {
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    event_loop(&mut terminal, socket.to_owned()).await
}

/// Restores the terminal to its normal state when dropped.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // A terminal that cannot be restored cannot show an error either.
        drop(disable_raw_mode());
        drop(execute!(io::stdout(), LeaveAlternateScreen));
    }
}

/// Something from the keyboard.
enum Input {
    /// A key was pressed.
    Key(KeyEvent),
    /// The terminal has a new size.
    Resized,
}

/// Read the keyboard on a plain thread, because the runtime would wait for a
/// blocking task, and so for another key press, before letting the program quit.
fn read_keys() -> mpsc::UnboundedReceiver<Input> {
    let (sender, receiver) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        while let Ok(event) = crossterm::event::read() {
            let input = match event {
                Event::Key(key) if key.kind == KeyEventKind::Press => Input::Key(key),
                Event::Resize(..) => Input::Resized,
                _ => continue,
            };
            if sender.send(input).is_err() {
                break;
            }
        }
    });
    receiver
}

/// Show what happens until told to quit.
async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    socket: PathBuf,
) -> Result<(), TuiError> {
    let mut app = App::default();
    let mut news = follow(socket.clone(), "smartfans-tui");
    let (answer, mut answers) = mpsc::unbounded_channel();
    let mut keys = read_keys();
    let mut redraw = tokio::time::interval(REDRAW);
    loop {
        terminal.draw(|frame| app.draw(frame, Instant::now()))?;
        tokio::select! {
            input = keys.recv() => match input {
                // The terminal is gone.
                None => return Ok(()),
                Some(Input::Resized) => {}
                Some(Input::Key(key)) => match app.handle_key(key) {
                    Some(Effect::Quit) => return Ok(()),
                    Some(Effect::Ask(order)) => {
                        let (socket, answer) = (socket.clone(), answer.clone());
                        tokio::spawn(async move {
                            // Nobody waits for it any more if the TUI is closing.
                            drop(answer.send(orders::carry_out(&socket, order).await));
                        });
                    }
                    None => {}
                },
            },
            event = news.recv() => {
                let ended = || News::Lost("the connection task ended".to_owned());
                app.apply(event.unwrap_or_else(ended), Instant::now());
            }
            Some(outcome) = answers.recv() => app.answered(outcome, Instant::now()),
            _ = redraw.tick() => {}
        }
    }
}

/// How long before `now_ms` something happened.
fn ago(now_ms: u64, at_ms: u64) -> String {
    parts::seconds(Duration::from_secs(now_ms.saturating_sub(at_ms) / 1_000)).replace(".0 s", " s")
}
