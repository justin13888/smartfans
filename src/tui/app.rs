//! [`App`] — everything the TUI shows, without a terminal or a connection.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};

use crate::client::{Level, News, View};
use crate::types::GroupId;

use super::orders::Order;
use super::parts::{parts, seconds};
use super::style::{panel, quiet, strong, symbol};
use super::views::{fans, health, overview, tuning};

/// How long the answer to a command stays on screen.
const MESSAGE: Duration = Duration::from_secs(8);

/// The views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    /// What is hot, what the fans do about it, and why.
    Overview,
    /// One fan group, from the readings to the fans.
    Fans,
    /// Whether the settings suit the machine.
    Tuning,
    /// What is wrong, and what happened.
    Health,
}

impl Tab {
    /// Every view and its name, in order.
    const ALL: [(Self, &'static str); 4] = [
        (Self::Overview, "Overview"),
        (Self::Fans, "Fans"),
        (Self::Tuning, "Tuning"),
        (Self::Health, "Health"),
    ];
}

/// Something to do that needs the terminal or the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Leave.
    Quit,
    /// Ask the daemon for something.
    Ask(Order),
}

/// Something that is being typed.
#[derive(Debug, Clone, PartialEq)]
enum Prompt {
    /// A duty for this fan group, as far as it has been typed.
    Duty(GroupId, String),
    /// Whether to measure every fan group.
    Calibrate,
}

/// Everything the TUI shows.
#[derive(Debug)]
pub struct App {
    /// What the daemon said.
    pub view: View,
    /// The current view.
    pub tab: Tab,
    /// Which fan group is selected.
    selected: usize,
    /// How far the list in the current view is scrolled.
    scroll: usize,
    /// How much of the past the fans view shows.
    past: fans::Past,
    /// What is being typed, if anything.
    prompt: Option<Prompt>,
    /// Whether the list of keys is shown.
    help: bool,
    /// The answer to the last command, whether it worked, and when it came.
    message: Option<(Result<String, String>, Instant)>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            view: View::default(),
            tab: Tab::Overview,
            selected: 0,
            scroll: 0,
            past: fans::Past::default(),
            prompt: None,
            help: false,
            message: None,
        }
    }
}

impl App {
    /// Take in what happened to the connection.
    pub fn apply(&mut self, news: News, now: Instant) {
        self.view.apply(news, now);
        self.selected = self.selected.min(self.groups().saturating_sub(1));
    }

    /// Take in the outcome of a command.
    pub fn answered(&mut self, outcome: Result<String, String>, now: Instant) {
        self.message = Some((outcome, now));
    }

    /// How many fan groups there are.
    fn groups(&self) -> usize {
        let state = self.view.state.as_ref();
        state.map_or(0, |state| state.groups.len())
    }

    /// The selected fan group.
    #[must_use]
    pub fn group(&self) -> Option<&GroupId> {
        let state = self.view.state.as_ref()?;
        state.groups.get(self.selected).map(|group| &group.id)
    }

    /// Handle a key.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Some(Effect::Quit);
        }
        if self.help {
            self.help = false;
            return None;
        }
        if self.prompt.is_some() {
            return self.answer_prompt(key.code);
        }
        // An answer has been read by whoever goes on.
        self.message = None;
        match key.code {
            KeyCode::Char('q') => return Some(Effect::Quit),
            KeyCode::Char('?' | 'h') => self.help = true,
            KeyCode::Char(digit @ '1'..='9') => {
                let index = digit as usize - '1' as usize;
                if let Some((tab, _)) = Tab::ALL.get(index) {
                    self.open(*tab);
                }
            }
            KeyCode::Tab | KeyCode::Right => self.turn(1),
            KeyCode::BackTab | KeyCode::Left => self.turn(Tab::ALL.len() - 1),
            KeyCode::Up | KeyCode::Char('k') => self.go(-1),
            KeyCode::Down | KeyCode::Char('j') => self.go(1),
            KeyCode::PageUp => self.go(-20),
            KeyCode::PageDown => self.go(20),
            code => return self.handle_own_key(code),
        }
        None
    }

    /// How many lines the current view's list has, if it has one.
    fn lines(&self) -> Option<usize> {
        (self.tab == Tab::Health).then_some(self.view.health.events.len())
    }

    /// Scroll, or select another fan group.
    fn go(&mut self, by: isize) {
        let (place, count) = match self.lines() {
            Some(lines) => (&mut self.scroll, lines),
            None => {
                let groups = self.groups();
                (&mut self.selected, groups)
            }
        };
        *place = place.saturating_add_signed(by).min(count.saturating_sub(1));
    }

    /// Handle a key that only means something in the current view.
    fn handle_own_key(&mut self, code: KeyCode) -> Option<Effect> {
        let group = self.group()?.clone();
        match (self.tab, code) {
            (Tab::Overview, KeyCode::Enter) => self.tab = Tab::Fans,
            (Tab::Fans, KeyCode::Char('t')) => self.past = self.past.next(),
            (Tab::Fans, KeyCode::Char('p')) => {
                self.prompt = Some(Prompt::Duty(group, String::new()));
            }
            (Tab::Fans, KeyCode::Char('c')) => return Some(Effect::Ask(Order::Unpin(group))),
            (Tab::Fans, KeyCode::Char('i')) => return Some(Effect::Ask(Order::Identify(group))),
            (Tab::Tuning, KeyCode::Char('m')) => self.prompt = Some(Prompt::Calibrate),
            (Tab::Tuning, KeyCode::Char('c')) => {
                return Some(Effect::Ask(Order::CancelCalibration));
            }
            _ => {}
        }
        None
    }

    /// Handle a key while something is being asked.
    fn answer_prompt(&mut self, code: KeyCode) -> Option<Effect> {
        match (self.prompt.as_mut()?, code) {
            (Prompt::Duty(_, digits), KeyCode::Char(digit @ '0'..='9')) => {
                digits.push(digit);
                if digits.parse::<u32>().unwrap_or(u32::MAX) > 100 {
                    digits.pop();
                }
            }
            (Prompt::Duty(_, digits), KeyCode::Backspace) => drop(digits.pop()),
            (_, KeyCode::Enter) => {
                let order = match self.prompt.take()? {
                    Prompt::Duty(group, digits) => {
                        Order::Pin(group, digits.parse::<f32>().ok()? / 100.0)
                    }
                    Prompt::Calibrate => Order::Calibrate,
                };
                return Some(Effect::Ask(order));
            }
            (_, KeyCode::Esc) => self.prompt = None,
            _ => {}
        }
        None
    }

    /// Go `by` views further.
    fn turn(&mut self, by: usize) {
        let here = Tab::ALL.iter().position(|(tab, _)| *tab == self.tab);
        let next = (here.unwrap_or(0) + by) % Tab::ALL.len();
        self.open(Tab::ALL[next].0);
    }

    /// Show another view from its top.
    fn open(&mut self, tab: Tab) {
        self.tab = tab;
        self.scroll = 0;
    }

    /// Draw everything.
    pub fn draw(&self, frame: &mut Frame, now: Instant) {
        let area = frame.area();
        let verdict = self.banner(area.width, now);
        let height = (verdict.lines.len() as u16).min(area.height.saturating_sub(2));
        let [tabs, banner, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(height),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(area);
        self.draw_tabs(frame, tabs, now);
        let style = verdict.style;
        frame.render_widget(Paragraph::new(verdict.lines).style(style), banner);
        match &self.view.state {
            None => overview::draw_empty(frame, body),
            Some(state) => match self.tab {
                Tab::Overview => {
                    overview::draw(frame, body, &self.view, state, self.selected);
                }
                Tab::Fans => {
                    fans::draw(frame, body, &self.view, state, self.selected, self.past);
                }
                Tab::Tuning => {
                    tuning::draw(frame, body, &self.view, state, self.selected);
                }
                Tab::Health => {
                    health::draw(frame, body, &self.view, state, self.scroll, now);
                }
            },
        }
        // What is old must not look like what is happening.
        if !self.view.is_live(now) {
            let faded = Style::new()
                .fg(Color::DarkGray)
                .remove_modifier(Modifier::BOLD);
            frame.buffer_mut().set_style(body, faded);
        }
        self.draw_footer(frame, footer, now);
        if self.help {
            draw_help(frame, area);
        }
    }

    /// The names of the views, and whether what is shown is live.
    fn draw_tabs(&self, frame: &mut Frame, area: Rect, now: Instant) {
        let mut names = Vec::new();
        if area.width >= 90 {
            names.push(strong(" smartfans "));
        }
        for (number, (tab, name)) in Tab::ALL.iter().enumerate() {
            let style = if *tab == self.tab {
                Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else {
                Style::new()
            };
            names.push(Span::styled(format!(" {} {name} ", number + 1), style));
        }
        frame.render_widget(Line::from(names), area);
        let age = seconds(self.view.age(now));
        let live = match (&self.view.lost, &self.view.state) {
            (Some(_), Some(_)) => Span::styled(
                format!("✖ {age} old "),
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
            (_, None) => Span::styled("… connecting ", Style::new().fg(Color::Yellow)),
            (None, Some(_)) if self.view.is_live(now) => {
                Span::styled("● live ", Style::new().fg(Color::Green))
            }
            (None, Some(_)) => Span::styled(
                format!("✖ {age} old "),
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
        };
        frame.render_widget(Line::from(live).right_aligned(), area);
    }

    /// The answer to whether all is well.
    fn banner(&self, width: u16, now: Instant) -> Banner {
        let verdict = self.view.verdict(now);
        let (mark, colour) = symbol(Some(verdict.level));
        let style = match verdict.level {
            Level::Good | Level::Notice => Style::new().fg(colour),
            Level::Warning | Level::Critical => Style::new()
                .bg(colour)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        };
        let mut text = format!(" {mark} {}  {}", verdict.headline, verdict.detail);
        if verdict.more > 0 {
            let plural = if verdict.more == 1 { "" } else { "s" };
            text.push_str(&format!("  (+{} more problem{plural})", verdict.more));
        }
        let mut lines = wrap(&text, width, 3);
        if let Some(remedy) = &verdict.remedy {
            lines.extend(wrap(&format!("   {remedy}"), width, 2));
        }
        Banner { lines, style }
    }

    /// Every part that has to work, or the answer to the last command.
    fn draw_footer(&self, frame: &mut Frame, area: Rect, now: Instant) {
        if let Some(prompt) = &self.prompt {
            let question = match prompt {
                Prompt::Duty(group, digits) => {
                    format!(" Hold {group} for an hour at: {digits}_ % ")
                }
                Prompt::Calibrate => {
                    let minutes = self.groups() * 15;
                    format!(" Try the fans slow and fast for {minutes} min, at a steady load? ")
                }
            };
            let keys = quiet(" Enter yes, Esc no");
            frame.render_widget(Line::from(vec![strong(question), keys]), area);
            return;
        }
        if let Some((outcome, at)) = &self.message
            && now.saturating_duration_since(*at) < MESSAGE
        {
            let (text, level) = match outcome {
                Ok(text) => (text, Level::Good),
                Err(text) => (text, Level::Critical),
            };
            let (mark, colour) = symbol(Some(level));
            let style = Style::new().fg(colour).add_modifier(Modifier::BOLD);
            let line = Line::styled(format!(" {mark} {text}"), style);
            frame.render_widget(line, area);
            return;
        }
        let mut spans = Vec::new();
        for part in parts(&self.view, now) {
            let (mark, colour) = symbol(part.level);
            spans.push(Span::styled(format!(" {mark} "), Style::new().fg(colour)));
            let wordy = area.width >= 100 || part.level > Some(Level::Good);
            let text = match part.name {
                _ if part.level.is_none() => part.name.to_owned(),
                "sensors" | "fans" => format!("{} {}", part.name, part.text),
                name if wordy => format!("{name} {}", part.text),
                name => name.to_owned(),
            };
            spans.push(Span::raw(text));
        }
        let line = Line::from(spans);
        let used = line.width() as u16;
        frame.render_widget(line, area);
        let keys = match self.tab {
            Tab::Overview => "↑↓ select  Enter open  ? keys  q quit ",
            Tab::Fans => "t time  p pin  c cancel  i identify  ? keys ",
            Tab::Health => "↑↓ scroll  ? keys ",
            Tab::Tuning => "m measure  c cancel  ? keys ",
        };
        let width = keys.chars().count() as u16;
        let keys = if used + width < area.width {
            keys
        } else if used + 7 < area.width {
            "? keys "
        } else {
            ""
        };
        frame.render_widget(Line::from(quiet(keys)).right_aligned(), area);
    }
}

/// The lines at the top, and how they look.
struct Banner {
    /// What it says.
    lines: Vec<Line<'static>>,
    /// How it looks.
    style: Style,
}

/// Break a text into at most `most` lines, which are padded to the full width.
fn wrap(text: &str, width: u16, most: usize) -> Vec<Line<'static>> {
    let width = usize::from(width).max(10);
    let mut lines = vec![String::new()];
    let indent = text.chars().take_while(|c| *c == ' ').count();
    for word in text.split(' ') {
        let here = lines.last().map_or(0, |line| line.chars().count());
        if here + 1 + word.chars().count() > width && lines.len() < most {
            lines.push(" ".repeat(indent.max(3)));
        }
        if let Some(line) = lines.last_mut() {
            if !line.trim().is_empty() || word.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    let pad = |line: String| Line::from(format!("{line:<width$}"));
    lines.into_iter().map(pad).collect()
}

/// The list of keys.
fn draw_help(frame: &mut Frame, area: Rect) {
    let keys = [
        ("1-5, ←→", "change view"),
        ("↑↓", "select a fan group, or scroll"),
        ("Enter", "open the selected fan group"),
        ("t", "Fans: 5 minutes, an hour or a day"),
        ("p", "Fans: pin to a duty for an hour"),
        ("c", "Fans: cancel the pin"),
        ("i", "Fans: full speed for 10 s, to see which it is"),
        ("m", "Tuning: measure which fans cool what"),
        ("c", "Tuning: stop measuring"),
        ("?", "this list"),
        ("q", "quit; the daemon goes on"),
    ];
    let lines: Vec<_> = keys
        .iter()
        .map(|(key, what)| Line::from(vec![strong(format!(" {key:<9}")), Span::raw(*what)]))
        .collect();
    let height = (lines.len() as u16 + 2).min(area.height);
    let width = 56.min(area.width);
    let place = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, place);
    let text = Paragraph::new(lines).wrap(Wrap { trim: false });
    frame.render_widget(text.block(panel("Keys")), place);
}
