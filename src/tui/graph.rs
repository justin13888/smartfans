//! [`Graph`] — values over time as lines of braille dots.
//!
//! The scale is fixed and labelled, so that a flat line looks flat and two graphs
//! can be compared. More room means more detail or a longer past, never thicker
//! lines.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::widgets::Widget;

/// Dots in a cell, across and down.
const CELL: (usize, usize) = (2, 4);
/// The bit of each dot in a braille character, by row and column.
const BITS: [[u8; 2]; 4] = [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]];
/// Dots between those of a reference line.
const SPACING: usize = 4;
/// Width of the labels on the left.
const LABELS: u16 = 6;
/// Least size at which labels leave enough room for the graph.
const LABELLED: (u16, u16) = (30, 5);

/// Pasts that a graph can show, in seconds.
const PASTS: [u32; 5] = [300, 600, 900, 1_800, 3_600];

/// How much of the past suits a graph this wide, in seconds: as long as a
/// reading per second still fills every dot, but at least five minutes.
pub(super) fn past_for(width: u16) -> u32 {
    let dots = u32::from(width) * CELL.0 as u32;
    let fitting = PASTS.into_iter().rev().find(|past| *past <= dots * 5 / 4);
    fitting.unwrap_or(PASTS[0])
}

/// One line.
#[derive(Debug, Clone)]
pub(super) struct Line<'a> {
    /// When each value was taken, in milliseconds, oldest first.
    pub times: &'a [u64],
    /// The values, `None` where there was none.
    pub values: Vec<Option<f32>>,
    /// Its colour.
    pub colour: Color,
}

/// A level worth marking.
#[derive(Debug, Clone)]
pub(super) struct Mark {
    /// Where it is.
    pub at: f32,
    /// What it is called.
    pub name: &'static str,
    /// Its colour.
    pub colour: Color,
}

/// A graph of one or more lines.
#[derive(Debug, Clone)]
pub(super) struct Graph<'a> {
    /// The lines. Later ones are drawn over earlier ones.
    pub lines: Vec<Line<'a>>,
    /// Levels to mark with dotted lines.
    pub marks: Vec<Mark>,
    /// The values at the bottom and at the top.
    pub scale: (f32, f32),
    /// What to write after numbers.
    pub unit: &'static str,
    /// The time at the right edge, in milliseconds.
    pub end: u64,
    /// How much of the past to show, in seconds.
    pub past: u32,
    /// Longest time between two values that belong together, in seconds. A longer
    /// one is a gap.
    pub gap: u32,
}

/// Dots, and the colour of each cell.
struct Canvas {
    /// Cells across and down.
    size: (usize, usize),
    /// Dots and colour, row by row.
    cells: Vec<(u8, Color)>,
}

impl Canvas {
    /// Set a dot, counted from the bottom left.
    fn dot(&mut self, x: usize, y: usize, colour: Color) {
        let (width, height) = (self.size.0 * CELL.0, self.size.1 * CELL.1);
        if x >= width || y >= height {
            return;
        }
        let down = height - 1 - y;
        let cell = &mut self.cells[down / CELL.1 * self.size.0 + x / CELL.0];
        // A cell has one colour, so a line replaces what is below it.
        if cell.1 != colour {
            *cell = (0, colour);
        }
        cell.0 |= BITS[down % CELL.1][x % CELL.0];
    }

    /// Join two dots.
    fn join(&mut self, from: (usize, usize), to: (usize, usize), colour: Color) {
        let (across, up) = (to.0.abs_diff(from.0), to.1.abs_diff(from.1));
        let steps = across.max(up).max(1);
        let between = |a: usize, b: usize, step: usize| {
            let share = step as f32 / steps as f32;
            (a as f32 + (b as f32 - a as f32) * share).round() as usize
        };
        for step in 0..=steps {
            let x = between(from.0, to.0, step);
            self.dot(x, between(from.1, to.1, step), colour);
        }
    }
}

impl Graph<'_> {
    /// Which row of dots a value is on, from the bottom.
    fn row(&self, value: f32, rows: usize) -> usize {
        let (low, high) = self.scale;
        let share = ((value - low) / (high - low)).clamp(0.0, 1.0);
        (share * (rows - 1) as f32).round() as usize
    }

    /// Draw everything into dots.
    fn plot(&self, width: usize, height: usize) -> Canvas {
        let mut canvas = Canvas {
            size: (width, height),
            cells: vec![(0, Color::Reset); width * height],
        };
        let (columns, rows) = (width * CELL.0, height * CELL.1);
        for mark in &self.marks {
            let y = self.row(mark.at, rows);
            for x in (0..columns).step_by(SPACING) {
                canvas.dot(x, y, mark.colour);
            }
        }
        let past_ms = u64::from(self.past) * 1_000;
        let start = self.end.saturating_sub(past_ms);
        for line in &self.lines {
            let mut last: Option<(u64, (usize, usize))> = None;
            let mut column: Option<(usize, u64, f32, f32)> = None;
            let mut finish = |canvas: &mut Canvas, column: (usize, u64, f32, f32)| {
                let (x, at, sum, count) = column;
                let dot = (x, self.row(sum / count, rows));
                let from = last.filter(|(then, _)| at - then <= u64::from(self.gap) * 1_000);
                canvas.join(from.map_or(dot, |(_, from)| from), dot, line.colour);
                last = Some((at, dot));
            };
            let first = line.times.partition_point(|at| *at < start);
            let points = line.times.iter().zip(&line.values).skip(first);
            for (&at, value) in points {
                let Some(value) = value.filter(|_| at <= self.end) else {
                    continue;
                };
                let x = ((at - start) as usize * (columns - 1)) / past_ms.max(1) as usize;
                // Several values in one column of dots become their average, or
                // the line would turn into a band.
                column = match column {
                    Some((same, _, sum, count)) if same == x => {
                        Some((x, at, sum + value, count + 1.0))
                    }
                    done => {
                        if let Some(done) = done {
                            finish(&mut canvas, done);
                        }
                        Some((x, at, value, 1.0))
                    }
                };
            }
            if let Some(done) = column {
                finish(&mut canvas, done);
            }
        }
        canvas
    }

    /// Write the numbers on the left, the names of marks and the times.
    fn label(&self, area: Rect, plot: Rect, buffer: &mut Buffer) {
        let quiet = Style::new().fg(Color::DarkGray);
        let rows = usize::from(plot.height) * CELL.1;
        let line = |value: f32| {
            let up = self.row(value, rows) / CELL.1;
            plot.bottom() - 1 - up as u16
        };
        let mut taken = Vec::new();
        let ends = [self.scale.0, self.scale.1].map(|at| (at, "", Color::DarkGray));
        let marks = self
            .marks
            .iter()
            .map(|mark| (mark.at, mark.name, mark.colour));
        for (at, name, colour) in marks.chain(ends) {
            let y = line(at);
            if taken.contains(&y) {
                continue;
            }
            taken.push(y);
            let number = format!("{:>3.0}{}", at, self.unit);
            buffer.set_stringn(area.x, y, number, usize::from(LABELS) - 1, quiet);
            // Where the line itself has not been for long enough to collide.
            if !name.is_empty() && plot.width > 36 {
                buffer.set_string(plot.x + 1, y, format!(" {name} "), Style::new().fg(colour));
            }
        }
        let past = match self.past / 60 {
            minutes if minutes >= 120 => format!("-{} h", minutes / 60),
            minutes => format!("-{minutes} min"),
        };
        let y = area.bottom() - 1;
        buffer.set_string(plot.x, y, past, quiet);
        buffer.set_string(plot.right() - 3, y, "now", quiet);
    }
}

impl Widget for Graph<'_> {
    fn render(self, area: Rect, buffer: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let labelled = area.width >= LABELLED.0 && area.height >= LABELLED.1;
        let plot = if labelled {
            Rect {
                x: area.x + LABELS,
                width: area.width - LABELS,
                height: area.height - 1,
                ..area
            }
        } else {
            area
        };
        let canvas = self.plot(plot.width.into(), plot.height.into());
        for (cell, position) in canvas.cells.iter().zip(plot.positions()) {
            if cell.0 != 0
                && let Some(character) = char::from_u32(0x2800 + u32::from(cell.0))
            {
                buffer[position].set_char(character).set_fg(cell.1);
            }
        }
        if labelled {
            self.label(area, plot, buffer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(values: &[Option<f32>], width: u16, height: u16) -> Vec<String> {
        let times: Vec<u64> = (0..values.len() as u64).map(|at| at * 1_000).collect();
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);
        let end = times.last().copied().unwrap_or(0);
        let graph = Graph {
            lines: vec![Line {
                times: &times,
                values: values.to_vec(),
                colour: Color::Cyan,
            }],
            marks: Vec::new(),
            scale: (0.0, 100.0),
            unit: " %",
            end,
            past: (end / 1_000) as u32,
            gap: 3,
        };
        graph.render(area, &mut buffer);
        let cell = |x, y| buffer[(x, y)].symbol().to_owned();
        (0..height)
            .map(|y| (0..width).map(|x| cell(x, y)).collect())
            .collect()
    }

    #[test]
    fn a_rise_is_a_line_of_dots() {
        let rise: Vec<_> = (0..8).map(|step| Some(step as f32 * 100.0 / 7.0)).collect();
        assert_eq!(draw(&rise, 4, 2), ["  ⡠⠊", "⡠⠊  "]);
        assert_eq!(draw(&[Some(0.0); 8], 4, 1), ["⣀⣀⣀⣀"]);
    }

    #[test]
    fn missing_values_leave_a_gap() {
        let mut values = vec![Some(0.0); 20];
        values[6..14].fill(None);
        assert_eq!(draw(&values, 10, 1), ["⣀⣀⣀    ⣀⣀⣀"]);
    }

    #[test]
    fn any_size_and_any_value_can_be_drawn() {
        let odd = [f32::NAN, f32::INFINITY, -5.0, 1e9].map(Some);
        for (width, height) in [(1, 1), (2, 1), (29, 5), (30, 5), (300, 90)] {
            draw(&odd, width, height);
            draw(&[], width, height);
        }
    }

    #[test]
    fn wide_graphs_show_a_longer_past() {
        assert_eq!(past_for(20), 300);
        assert_eq!(past_for(250), 600);
        assert!(past_for(1_000) > past_for(250));
    }
}
