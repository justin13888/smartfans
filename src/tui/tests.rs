//! What every view must do, at every size.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;

use crate::client::News;
use crate::health::{Health, Severity};
use crate::ipc::Update;
use crate::testkit::{Scenario, SimulatedPc};
use crate::types::unix_millis_now;

use super::{App, Effect};

/// A view of a simulated PC after a while.
fn app() -> App {
    let dir = tempfile::tempdir().expect("tempdir");
    let past = Duration::from_secs(900);
    let mut pc = SimulatedPc::new(dir.path(), Scenario::Daily, past);
    pc.run_for(past);
    let feed = pc.feed();
    let mut state = (*feed.state()).clone();
    state.at_ms = unix_millis_now();
    let (tuning, day) = feed.tuning().borrow().clone();
    let snapshot = Update::Snapshot {
        state: Box::new(state),
        health: (*feed.health().report()).clone(),
        history: feed.history(3_600),
        day: Box::new((*day).clone()),
        tuning: Box::new((*tuning).clone()),
    };
    let mut app = App::default();
    app.apply(News::Update(Box::new(snapshot)), Instant::now());
    app
}

/// Draw at a size.
fn draw(app: &App, width: u16, height: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
    let now = Instant::now();
    terminal.draw(|frame| app.draw(frame, now)).expect("draw");
    terminal.backend().buffer().clone()
}

/// The same as text.
fn text(app: &App, width: u16, height: u16) -> String {
    let buffer = draw(app, width, height);
    let row = |y| (0..width).map(move |x| (x, y));
    let mut out = String::new();
    for y in 0..height {
        out.extend(row(y).map(|at| buffer[at].symbol()));
        out.push('\n');
    }
    out
}

fn press(app: &mut App, code: KeyCode) -> Option<Effect> {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

const SIZES: [(u16, u16); 10] = [
    (1, 1),
    (20, 5),
    (79, 23),
    (80, 24),
    (100, 30),
    (120, 40),
    (160, 50),
    (200, 60),
    (280, 80),
    (400, 110),
];

#[test]
fn every_view_fits_every_size_without_filled_bars() {
    let mut app = app();
    for tab in ['1', '2', '3', '4', '5'] {
        press(&mut app, KeyCode::Char(tab));
        for (width, height) in SIZES {
            let drawn = text(&app, width, height);
            let blocks = |c: char| ('▀'..='▟').contains(&c);
            let filled = drawn.contains(blocks) || drawn.contains("⣿⣿⣿");
            assert!(!filled, "{tab} at {width}x{height}:\n{drawn}");
        }
    }
}

#[test]
fn the_overview_never_drops_a_number() {
    let app = app();
    for (width, height) in SIZES.into_iter().skip(3) {
        let drawn = text(&app, width, height);
        for needed in [
            "front", "rear", "cpu", "vram", "nvme0", "RPM", "°C", "ALL GOOD",
        ] {
            assert!(
                drawn.contains(needed),
                "{needed} at {width}x{height}:\n{drawn}"
            );
        }
        for word in ["✔ loop", "✔ sensors 3/3", "✔ fans 2/2", "✔ safety", "live"] {
            assert!(drawn.contains(word), "{word} at {width}x{height}:\n{drawn}");
        }
    }
}

#[test]
fn large_terminals_get_full_graphs() {
    let app = app();
    assert!(!text(&app, 80, 24).contains("now"));
    let large = text(&app, 160, 50);
    for label in ["limit", "target", "-5 min", "now", "100 %"] {
        assert!(large.contains(label), "{label}:\n{large}");
    }
    let huge = text(&app, 280, 80);
    assert!(
        huge.contains("What happened") && huge.contains("Tuning"),
        "{huge}"
    );
}

#[test]
fn trouble_is_on_every_view_with_what_to_do() {
    let mut app = app();
    let health = Health::default();
    health.raise(
        "fault:stalled:front",
        Severity::Critical,
        "The front fan stopped",
        "Look at it",
    );
    health.raise("other", Severity::Warning, "x", "y");
    app.view.health = (*health.report()).clone();
    for tab in ['1', '2', '3', '4', '5'] {
        press(&mut app, KeyCode::Char(tab));
        for (width, height) in SIZES.into_iter().skip(2) {
            let drawn = text(&app, width, height);
            for needed in [
                "✖",
                "The front fan stopped",
                "Look at it",
                "+1 more problem",
            ] {
                assert!(
                    drawn.contains(needed),
                    "{needed} at {width}x{height}:\n{drawn}"
                );
            }
            assert!(!drawn.contains("ALL GOOD"));
        }
    }
}

#[test]
fn a_lost_connection_keeps_the_last_values_but_calls_them_old() {
    let mut app = app();
    app.apply(News::Lost("smartfansd is gone".to_owned()), Instant::now());
    let drawn = text(&app, 100, 30);
    for needed in [
        "NOT CONNECTED",
        "smartfansd is gone",
        "old",
        "cpu",
        "? loop",
    ] {
        assert!(drawn.contains(needed), "{needed}:\n{drawn}");
    }
    assert!(!drawn.contains("● live") && !drawn.contains('✔'), "{drawn}");
}

#[test]
fn it_opens_without_a_daemon() {
    let mut app = App::default();
    assert!(text(&app, 80, 24).contains("CONNECTING"));
    app.apply(News::Lost("no socket".to_owned()), Instant::now());
    assert!(text(&app, 80, 24).contains("no socket"));
    for code in [KeyCode::Down, KeyCode::Up, KeyCode::Enter, KeyCode::Tab] {
        assert_eq!(press(&mut app, code), None);
        text(&app, 80, 24);
    }
    assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Effect::Quit));
}
