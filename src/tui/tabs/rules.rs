//! The rules tab: view the daemon's configuration and edit it in place.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph};

use super::super::TuiError;
use crate::ipc::{IpcClient, IpcError, Transport};

/// State for the rules tab.
#[derive(Debug, Default)]
pub struct RulesTab {
    /// Whether the configuration buffer is being edited.
    editing: bool,
    /// The configuration text, one entry per line (always non-empty).
    lines: Vec<String>,
    /// Cursor row within `lines`.
    cursor_row: usize,
    /// Cursor column, as a character index within the current line.
    cursor_col: usize,
    /// Validation error from the last submission, shown inline.
    validation_error: Option<String>,
}

impl RulesTab {
    /// Create an empty rules tab.
    #[must_use]
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            ..Self::default()
        }
    }

    /// Whether the tab is currently in edit mode.
    #[must_use]
    pub fn is_editing(&self) -> bool {
        self.editing
    }

    /// Load fresh configuration text (ignored while editing, so an edit in
    /// progress is never clobbered by a background refresh).
    pub fn set_config(&mut self, toml: &str) {
        if self.editing {
            return;
        }
        self.lines = split_lines(toml);
    }

    /// Enter edit mode, placing the cursor at the start of the buffer.
    pub fn begin_edit(&mut self) {
        self.editing = true;
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.validation_error = None;
    }

    /// Leave edit mode, discarding unsubmitted changes.
    pub fn cancel_edit(&mut self) {
        self.editing = false;
        self.validation_error = None;
    }

    /// The current edit buffer joined back into a single string.
    #[must_use]
    pub fn buffer_text(&self) -> String {
        self.lines.join("\n")
    }

    /// Handle a key press while editing.
    pub fn handle_key_edit(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(ch) => self.insert_char(ch),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Enter => self.insert_newline(),
            KeyCode::Left => self.move_left(),
            KeyCode::Right => self.move_right(),
            KeyCode::Up => self.move_vertical(-1),
            KeyCode::Down => self.move_vertical(1),
            _ => {}
        }
    }

    /// Submit the edit buffer to the daemon as a new configuration.
    ///
    /// On a daemon-side validation error the message is stored for inline
    /// display and the tab stays in edit mode.
    ///
    /// # Errors
    ///
    /// Returns [`TuiError`] for a transport-level failure.
    pub async fn submit_edit<T: Transport>(
        &mut self,
        client: &mut IpcClient<T>,
    ) -> Result<(), TuiError> {
        match client.set_config(self.buffer_text()).await {
            Ok(()) => {
                self.editing = false;
                self.validation_error = None;
                Ok(())
            }
            Err(IpcError::DaemonError { message }) => {
                self.validation_error = Some(message);
                Ok(())
            }
            Err(other) => Err(TuiError::from(other)),
        }
    }

    /// Render the rules tab into `area`.
    pub fn render(&self, frame: &mut Frame, area: Rect) {
        let title = if self.editing {
            " Rules / Config  [EDITING — Ctrl-S submit, Esc cancel] "
        } else {
            " Rules / Config  [e to edit] "
        };
        let block = Block::default().borders(Borders::ALL).title(title);

        let [body, footer] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(block.inner(area));
        frame.render_widget(block, area);

        let text: Vec<Line> = self
            .lines
            .iter()
            .map(|line| Line::raw(line.clone()))
            .collect();
        frame.render_widget(Paragraph::new(text), body);

        if let Some(error) = &self.validation_error {
            frame.render_widget(
                Paragraph::new(Line::raw(format!("invalid: {error}")))
                    .style(Style::default().fg(Color::Red)),
                footer,
            );
        }

        if self.editing {
            let col = u16::try_from(self.cursor_col).unwrap_or(u16::MAX);
            let row = u16::try_from(self.cursor_row).unwrap_or(u16::MAX);
            frame.set_cursor_position((
                body.x + col.min(body.width.saturating_sub(1)),
                body.y + row.min(body.height.saturating_sub(1)),
            ));
        }
    }

    /// Insert a character at the cursor.
    fn insert_char(&mut self, ch: char) {
        let line = &mut self.lines[self.cursor_row];
        let byte = byte_offset(line, self.cursor_col);
        line.insert(byte, ch);
        self.cursor_col += 1;
    }

    /// Split the current line at the cursor.
    fn insert_newline(&mut self) {
        let line = &mut self.lines[self.cursor_row];
        let byte = byte_offset(line, self.cursor_col);
        let tail = line.split_off(byte);
        self.lines.insert(self.cursor_row + 1, tail);
        self.cursor_row += 1;
        self.cursor_col = 0;
    }

    /// Delete the character before the cursor, joining lines at column zero.
    fn backspace(&mut self) {
        if self.cursor_col > 0 {
            let line = &mut self.lines[self.cursor_row];
            let byte = byte_offset(line, self.cursor_col - 1);
            line.remove(byte);
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            let line = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].chars().count();
            self.lines[self.cursor_row].push_str(&line);
        }
    }

    /// Move the cursor one column left.
    fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.lines[self.cursor_row].chars().count();
        }
    }

    /// Move the cursor one column right.
    fn move_right(&mut self) {
        let line_len = self.lines[self.cursor_row].chars().count();
        if self.cursor_col < line_len {
            self.cursor_col += 1;
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
    }

    /// Move the cursor up or down a line, clamping the column.
    fn move_vertical(&mut self, delta: i32) {
        let target = self.cursor_row as i32 + delta;
        if target < 0 || target as usize >= self.lines.len() {
            return;
        }
        self.cursor_row = target as usize;
        self.cursor_col = self
            .cursor_col
            .min(self.lines[self.cursor_row].chars().count());
    }
}

/// Split text into lines, guaranteeing at least one (possibly empty) line.
fn split_lines(text: &str) -> Vec<String> {
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

/// Convert a character column into a byte offset within `line`.
fn byte_offset(line: &str, char_col: usize) -> usize {
    line.char_indices()
        .nth(char_col)
        .map_or(line.len(), |(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::empty())
    }

    #[test]
    fn set_config_loads_lines() {
        let mut tab = RulesTab::new();
        tab.set_config("a = 1\nb = 2");
        assert_eq!(tab.buffer_text(), "a = 1\nb = 2");
    }

    #[test]
    fn editing_blocks_background_refresh() {
        let mut tab = RulesTab::new();
        tab.set_config("original");
        tab.begin_edit();
        tab.set_config("clobbered");
        assert_eq!(tab.buffer_text(), "original");
    }

    #[test]
    fn typing_inserts_characters() {
        let mut tab = RulesTab::new();
        tab.begin_edit();
        for ch in "hi".chars() {
            tab.handle_key_edit(press(KeyCode::Char(ch)));
        }
        assert_eq!(tab.buffer_text(), "hi");
    }

    #[test]
    fn enter_splits_a_line_and_backspace_rejoins() {
        let mut tab = RulesTab::new();
        tab.set_config("ab");
        tab.begin_edit();
        tab.handle_key_edit(press(KeyCode::Right));
        tab.handle_key_edit(press(KeyCode::Enter));
        assert_eq!(tab.buffer_text(), "a\nb");
        tab.handle_key_edit(press(KeyCode::Backspace));
        assert_eq!(tab.buffer_text(), "ab");
    }

    #[test]
    fn cancel_edit_leaves_edit_mode() {
        let mut tab = RulesTab::new();
        tab.begin_edit();
        assert!(tab.is_editing());
        tab.cancel_edit();
        assert!(!tab.is_editing());
    }
}
