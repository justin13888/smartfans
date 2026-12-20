//! Terminal UI: an interactive monitor and tuner for the daemon.
//!
//! The TUI runs unprivileged and never touches hardware — every piece of state
//! it shows comes from the daemon over IPC, and every change it makes goes
//! back through IPC. It is an event loop with two inputs: keyboard events and
//! a one-second refresh tick.

mod tabs;

use std::io::{self, Stdout};
use std::path::Path;
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Tabs};
use tokio::sync::mpsc;

use crate::ipc::{DaemonState, IpcClient, IpcError, SafetyStatus, Transport, UnixTransport};

use tabs::{DebugTab, RulesTab};

/// Errors raised by the terminal UI.
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    /// An IPC error talking to the daemon.
    #[error("IPC error: {0}")]
    Ipc(#[from] IpcError),

    /// A terminal I/O error.
    #[error("terminal error: {0}")]
    Terminal(#[from] std::io::Error),
}

/// The three tabs of the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// Live sensor and fan-group monitor.
    Monitor,
    /// Configuration viewer and editor.
    Rules,
    /// Controller internals for diagnosis.
    Debug,
}

/// The outcome of handling one key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventOutcome {
    /// Keep running.
    Continue,
    /// Exit the TUI.
    Quit,
    /// Submit the edited configuration to the daemon.
    SubmitConfig,
}

/// Top-level TUI application state.
pub struct App<T: Transport> {
    /// The currently displayed tab.
    pub current_tab: Tab,
    /// The most recent daemon-state snapshot.
    pub daemon_state: Option<DaemonState>,
    /// An error to show in the status bar; cleared on the next good refresh.
    pub last_error: Option<String>,
    /// IPC connection to the daemon.
    client: IpcClient<T>,
    /// Rules-tab state.
    rules: RulesTab,
    /// Debug-tab state.
    debug: DebugTab,
}

impl App<UnixTransport> {
    /// Connect to the daemon socket and build the application.
    ///
    /// # Errors
    ///
    /// Returns [`TuiError::Ipc`] if the daemon socket cannot be reached.
    pub async fn new(socket: &Path) -> Result<Self, TuiError> {
        Ok(Self::with_client(IpcClient::connect(socket).await?))
    }
}

impl<T: Transport> App<T> {
    /// Build the application around an existing IPC client.
    #[must_use]
    pub fn with_client(client: IpcClient<T>) -> Self {
        Self {
            current_tab: Tab::Monitor,
            daemon_state: None,
            last_error: None,
            client,
            rules: RulesTab::new(),
            debug: DebugTab::new(),
        }
    }

    /// Refresh the cached daemon state and configuration over IPC.
    ///
    /// On failure `last_error` is set and the cached state is left unchanged.
    pub async fn refresh(&mut self) {
        match self.client.get_state().await {
            Ok(state) => {
                self.debug.update(&state);
                self.daemon_state = Some(state);
                self.last_error = None;
            }
            Err(err) => self.last_error = Some(err.to_string()),
        }
        match self.client.get_config().await {
            Ok(toml) => self.rules.set_config(&toml),
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    /// Handle one key event, returning what the event loop should do next.
    pub fn handle_key(&mut self, key: KeyEvent) -> EventOutcome {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return EventOutcome::Quit;
        }

        // Edit mode on the rules tab captures almost every key.
        if self.current_tab == Tab::Rules && self.rules.is_editing() {
            match key.code {
                KeyCode::Esc => self.rules.cancel_edit(),
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return EventOutcome::SubmitConfig;
                }
                _ => self.rules.handle_key_edit(key),
            }
            return EventOutcome::Continue;
        }

        match key.code {
            KeyCode::Char('q') => return EventOutcome::Quit,
            KeyCode::Char('1') | KeyCode::F(1) => {
                self.current_tab = Tab::Monitor;
            }
            KeyCode::Char('2') | KeyCode::F(2) => self.current_tab = Tab::Rules,
            KeyCode::Char('3') | KeyCode::F(3) => self.current_tab = Tab::Debug,
            KeyCode::Char('e') if self.current_tab == Tab::Rules => {
                self.rules.begin_edit();
            }
            _ => {}
        }
        EventOutcome::Continue
    }

    /// Submit the edited configuration to the daemon.
    pub async fn submit_config(&mut self) {
        if let Err(err) = self.rules.submit_edit(&mut self.client).await {
            self.last_error = Some(err.to_string());
        }
    }

    /// One line on how the daemon is doing, and its colour.
    fn health(&self) -> (String, Color) {
        match self.daemon_state.as_ref() {
            None => ("not connected".to_owned(), Color::Red),
            Some(state) => match &state.safety_status {
                SafetyStatus::Ok if state.observing => {
                    ("observing; not in control".to_owned(), Color::Yellow)
                }
                SafetyStatus::Ok => ("all fans under control".to_owned(), Color::Green),
                status @ SafetyStatus::Warning { .. } => (status.to_string(), Color::Yellow),
                status @ SafetyStatus::FullSpeed { .. } => (status.to_string(), Color::Red),
            },
        }
    }

    /// Draw the whole UI for one frame.
    pub fn draw(&self, frame: &mut Frame) {
        let [tab_bar, body, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let selected = match self.current_tab {
            Tab::Monitor => 0,
            Tab::Rules => 1,
            Tab::Debug => 2,
        };
        let (health, colour) = self.health();
        let [tab_bar, health_area] = Layout::horizontal([
            Constraint::Min(34),
            Constraint::Max(health.len() as u16 + 1),
        ])
        .areas(tab_bar);
        frame.render_widget(
            Tabs::new(["1 Monitor", "2 Rules", "3 Debug"])
                .select(selected)
                .highlight_style(Style::default().add_modifier(Modifier::REVERSED)),
            tab_bar,
        );
        frame.render_widget(Line::styled(health, colour), health_area);

        match self.current_tab {
            Tab::Monitor => {
                tabs::render_monitor(frame, body, self.daemon_state.as_ref());
            }
            Tab::Rules => self.rules.render(frame, body),
            Tab::Debug => self.debug.render(frame, body),
        }

        let status_text = match &self.last_error {
            Some(err) => format!(" error: {err}"),
            None if self.current_tab == Tab::Rules => " q quit · 1-3 tabs · e edit".to_owned(),
            None => " q quit · 1-3 tabs".to_owned(),
        };
        frame.render_widget(Paragraph::new(Line::raw(status_text)), status);
    }
}

/// Connect to the daemon at `socket` and run the TUI.
///
/// # Errors
///
/// Returns [`TuiError`] if the daemon cannot be reached or the terminal
/// cannot be driven.
pub async fn run(socket: &Path) -> Result<(), TuiError> {
    run_app(App::new(socket).await?).await
}

/// Run the TUI event loop for an already-built application.
///
/// # Errors
///
/// Returns [`TuiError`] on a terminal I/O failure.
pub async fn run_app<T: Transport>(mut app: App<T>) -> Result<(), TuiError> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let _guard = TerminalGuard;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    event_loop(&mut app, &mut terminal).await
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

/// The keyboard + refresh-tick event loop.
async fn event_loop<T: Transport>(
    app: &mut App<T>,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
) -> Result<(), TuiError> {
    let (key_tx, mut key_rx) = mpsc::unbounded_channel();
    // A plain thread, because the runtime would wait for a blocking task, and so
    // for another key press, before letting the program quit.
    std::thread::spawn(move || {
        while let Ok(event) = crossterm::event::read() {
            if let Event::Key(key) = event
                && key.kind == KeyEventKind::Press
                && key_tx.send(key).is_err()
            {
                break;
            }
        }
    });

    app.refresh().await;
    terminal.draw(|frame| app.draw(frame))?;

    let mut refresh = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = refresh.tick() => app.refresh().await,
            key = key_rx.recv() => match key {
                Some(key) => match app.handle_key(key) {
                    EventOutcome::Quit => break,
                    EventOutcome::SubmitConfig => app.submit_config().await,
                    EventOutcome::Continue => {}
                },
                None => break,
            },
        }
        terminal.draw(|frame| app.draw(frame))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::InMemoryTransport;
    use crate::testkit::FakeDaemon;
    use crate::types::{GroupId, SensorId};
    use ratatui::backend::TestBackend;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    /// Build an app whose client is wired to a `FakeDaemon`.
    fn app_with_fake(state: DaemonState) -> App<InMemoryTransport> {
        let (client_side, server_side) = InMemoryTransport::pair();
        tokio::spawn(
            FakeDaemon::new(state)
                .with_config("# fake config\n".to_owned())
                .serve(server_side),
        );
        App::with_client(IpcClient::new(client_side))
    }

    #[tokio::test]
    async fn refresh_populates_state_from_the_daemon() {
        let mut state = DaemonState::default();
        state.commands.insert(GroupId::from("front"), 0.5);
        state.sensors.insert(
            SensorId::from("k10temp:Tctl"),
            crate::ipc::SensorSnapshot {
                value: 70.0,
                timestamp_ms: 0,
            },
        );
        let mut app = app_with_fake(state);

        app.refresh().await;
        assert!(app.daemon_state.is_some());
        assert!(app.last_error.is_none());
    }

    #[tokio::test]
    async fn number_keys_switch_tabs() {
        let mut app = app_with_fake(DaemonState::default());
        assert_eq!(app.current_tab, Tab::Monitor);
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.current_tab, Tab::Rules);
        app.handle_key(key(KeyCode::Char('3')));
        assert_eq!(app.current_tab, Tab::Debug);
        app.handle_key(key(KeyCode::Char('1')));
        assert_eq!(app.current_tab, Tab::Monitor);
    }

    #[tokio::test]
    async fn q_quits_and_ctrl_c_quits() {
        let mut app = app_with_fake(DaemonState::default());
        assert_eq!(app.handle_key(key(KeyCode::Char('q'))), EventOutcome::Quit);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.handle_key(ctrl_c), EventOutcome::Quit);
    }

    #[tokio::test]
    async fn editing_the_rules_tab_captures_keys() {
        let mut app = app_with_fake(DaemonState::default());
        app.refresh().await;
        app.handle_key(key(KeyCode::Char('2'))); // Rules tab
        app.handle_key(key(KeyCode::Char('e'))); // begin edit
        // While editing, '1' is text input, not a tab switch.
        app.handle_key(key(KeyCode::Char('1')));
        assert_eq!(app.current_tab, Tab::Rules);
        // Ctrl-S requests a submit.
        let ctrl_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(app.handle_key(ctrl_s), EventOutcome::SubmitConfig);
    }

    #[tokio::test]
    async fn submit_records_a_daemon_validation_error() {
        let (client_side, server_side) = InMemoryTransport::pair();
        tokio::spawn(
            FakeDaemon::new(DaemonState::default())
                .with_set_config_error("bad config".to_owned())
                .serve(server_side),
        );
        let mut app = App::with_client(IpcClient::new(client_side));
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Char('e')));
        app.submit_config().await;
        // A daemon validation error is not fatal — no transport error here.
        assert!(app.last_error.is_none());
    }

    #[tokio::test]
    async fn draw_renders_without_panicking() {
        let mut state = DaemonState::default();
        state.commands.insert(GroupId::from("front"), 0.5);
        let mut app = app_with_fake(state);
        app.refresh().await;

        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| app.draw(frame)).expect("draw");

        let rendered = format!("{:?}", terminal.backend().buffer());
        assert!(rendered.contains("Monitor"));
    }

    #[tokio::test]
    async fn every_tab_renders() {
        let mut state = DaemonState::default();
        state.commands.insert(GroupId::from("front"), 0.5);
        state
            .binding_rules
            .insert(GroupId::from("front"), "cpu".to_owned());
        let mut app = app_with_fake(state);
        app.refresh().await;

        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        for tab in [Tab::Monitor, Tab::Rules, Tab::Debug] {
            app.current_tab = tab;
            terminal.draw(|frame| app.draw(frame)).expect("draw");
        }
        // The rules tab also renders correctly while editing.
        app.current_tab = Tab::Rules;
        app.handle_key(key(KeyCode::Char('e')));
        terminal
            .draw(|frame| app.draw(frame))
            .expect("draw editing");
    }
}
