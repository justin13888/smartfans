//! Terminal UI: shows what the daemon does and why.
//!
//! It runs unprivileged and never touches hardware: everything it shows comes
//! from the daemon, and everything it does is a request to it.
//!
//! The connection, the keyboard and commands each run on their own, so keys work
//! whatever the daemon does. [`App`] holds what is shown and knows none of them.

mod app;
mod editor;
mod graph;
mod orders;
mod parts;
mod style;
#[cfg(test)]
mod tests;
mod views;

use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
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
pub use views::config::Texts;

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

/// The keyboard, read on a plain thread, because the runtime would wait for a
/// blocking task, and so for another key press, before letting the program quit.
struct Keyboard {
    /// What was typed.
    inputs: mpsc::UnboundedReceiver<Input>,
    /// Held while reading. An editor needs the keyboard for itself.
    reading: Arc<Mutex<()>>,
}

impl Keyboard {
    /// How long one look at the keyboard takes at most.
    const LOOK: Duration = Duration::from_millis(50);

    /// Start to read.
    fn open() -> Self {
        let (sender, inputs) = mpsc::unbounded_channel();
        let reading = Arc::new(Mutex::new(()));
        let lock = Arc::clone(&reading);
        std::thread::spawn(move || {
            while !sender.is_closed() {
                let turn = lock.lock().unwrap_or_else(PoisonError::into_inner);
                let event = match crossterm::event::poll(Self::LOOK) {
                    Ok(true) => crossterm::event::read(),
                    Ok(false) => {
                        drop(turn);
                        // Let somebody else have it.
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => Err(error),
                };
                let input = match event {
                    Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => Input::Key(key),
                    Ok(Event::Resize(..)) => Input::Resized,
                    Ok(_) => continue,
                    Err(_) => break,
                };
                if sender.send(input).is_err() {
                    break;
                }
            }
        });
        Self { inputs, reading }
    }
}

/// What comes back from tasks.
enum Answer {
    /// How a command went.
    Done(Result<String, String>),
    /// The configuration.
    Config(Result<Texts, String>),
    /// An edited configuration was rejected, and why.
    Rejected(String, String),
}

/// Show what happens until told to quit.
async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    socket: PathBuf,
) -> Result<(), TuiError> {
    let mut app = App::default();
    let mut news = follow(socket.clone(), "smartfans-tui");
    let (answer, mut answers) = mpsc::unbounded_channel();
    let mut keyboard = Keyboard::open();
    let mut redraw = tokio::time::interval(REDRAW);
    loop {
        if app.wants_config() {
            let (socket, answer) = (socket.clone(), answer.clone());
            tokio::spawn(async move {
                // Nobody waits for any answer if the TUI is closing.
                drop(answer.send(Answer::Config(orders::load_config(&socket).await)));
            });
        }
        terminal.draw(|frame| app.draw(frame, Instant::now()))?;
        tokio::select! {
            input = keyboard.inputs.recv() => match input {
                // The terminal is gone.
                None => return Ok(()),
                Some(Input::Resized) => {}
                Some(Input::Key(key)) => match app.handle_key(key) {
                    Some(Effect::Quit) => return Ok(()),
                    Some(Effect::Ask(order)) => {
                        let (socket, answer) = (socket.clone(), answer.clone());
                        tokio::spawn(async move {
                            let outcome = orders::carry_out(&socket, order).await;
                            drop(answer.send(Answer::Done(outcome)));
                        });
                    }
                    Some(Effect::Edit(text)) => {
                        let edited = edit(terminal, &keyboard, &text)?;
                        let (socket, answer) = (socket.clone(), answer.clone());
                        tokio::spawn(async move {
                            drop(answer.send(try_edited(&socket, &text, edited).await));
                        });
                    }
                    Some(Effect::Save(path, text)) => {
                        let saved = editor::save(&path, &text);
                        let text = || format!("Saved to {}", path.display());
                        app.answered(saved.map(|()| text()), Instant::now());
                    }
                    None => {}
                },
            },
            event = news.recv() => {
                let ended = || News::Lost("the connection task ended".to_owned());
                app.apply(event.unwrap_or_else(ended), Instant::now());
            }
            Some(answer) = answers.recv() => match answer {
                Answer::Done(outcome) => app.answered(outcome, Instant::now()),
                Answer::Config(texts) => app.loaded(texts, Instant::now()),
                Answer::Rejected(draft, reason) => app.rejected(draft, &reason, Instant::now()),
            },
            _ = redraw.tick() => {}
        }
    }
}

/// Give the terminal to an editor for a while.
fn edit(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    keyboard: &Keyboard,
    text: &str,
) -> io::Result<io::Result<String>> {
    let lock = &keyboard.reading;
    let _mine = lock.lock().unwrap_or_else(PoisonError::into_inner);
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen)?;
    let edited = tokio::task::block_in_place(|| editor::edit(text));
    execute!(io::stdout(), EnterAlternateScreen)?;
    enable_raw_mode()?;
    terminal.clear()?;
    Ok(edited)
}

/// Try what came out of the editor, if anything changed.
async fn try_edited(socket: &Path, before: &str, edited: io::Result<String>) -> Answer {
    let text = match edited {
        Err(error) => return Answer::Done(Err(format!("Nothing was changed: {error}"))),
        Ok(text) if text == before => return Answer::Done(Ok("Nothing was changed".to_owned())),
        Ok(text) => text,
    };
    match orders::try_config(socket, text.clone()).await {
        Ok(()) => {
            let text = "In use until the next restart. w saves it";
            Answer::Done(Ok(text.to_owned()))
        }
        Err(reason) => Answer::Rejected(text, reason),
    }
}

/// How long before `now_ms` something happened.
fn ago(now_ms: u64, at_ms: u64) -> String {
    parts::seconds(Duration::from_secs(now_ms.saturating_sub(at_ms) / 1_000)).replace(".0 s", " s")
}
