//! What every view must do, at every size.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;

use crate::client::News;
use crate::health::{Health, Severity};
use crate::ipc::{PROTOCOL, Update, Welcome};
use crate::testkit::{Scenario, SimulatedPc};
use crate::types::unix_millis_now;

use super::{App, Effect, Order, Tab, Texts};

/// A view of a simulated PC after a while.
fn app() -> App {
    let past = Duration::from_secs(900);
    app_after(past, |pc| pc.run_for(past))
}

/// A view of a simulated PC that is `past` old, after something happened to it.
fn app_after(past: Duration, happened: impl FnOnce(&mut SimulatedPc)) -> App {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pc = SimulatedPc::new(dir.path(), Scenario::Daily, past);
    happened(&mut pc);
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
        "? logging",
    ] {
        assert!(drawn.contains(needed), "{needed}:\n{drawn}");
    }
    assert!(!drawn.contains("● live") && !drawn.contains('✔'), "{drawn}");
}

#[test]
fn the_footer_names_every_part_whatever_happens() {
    let mut app = app();
    let state = app.view.state.as_mut().expect("state");
    state.observing = true;
    state.config_in_file = false;
    for (width, height) in SIZES.into_iter().skip(3) {
        let drawn = text(&app, width, height);
        let footer = drawn.lines().last().expect("a footer");
        for name in ["loop", "sensors", "fans", "safety", "config", "logging"] {
            assert!(
                footer.contains(name),
                "{name} at {width}x{height}: {footer}"
            );
        }
    }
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

#[test]
fn the_fans_view_explains_every_step() {
    let mut app = app();
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.tab, Tab::Fans);
    for (width, height) in SIZES.into_iter().skip(3) {
        let drawn = text(&app, width, height);
        for needed in [
            "averaged", "asks for", "goal", "duty", "written", "turning", "RPM",
        ] {
            assert!(
                drawn.contains(needed),
                "{needed} at {width}x{height}:\n{drawn}"
            );
        }
    }
    press(&mut app, KeyCode::Char('t'));
    assert!(text(&app, 100, 40).contains("last hour"));
}

#[test]
fn a_pin_is_typed_checked_and_can_be_left() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Char('p'));
    // 1005 % makes no sense, and q is not a digit, nor does it quit now.
    for key in ['1', '0', '0', '5', 'q'] {
        assert_eq!(press(&mut app, KeyCode::Char(key)), None);
    }
    assert!(text(&app, 100, 30).contains("at: 100_ %"));
    press(&mut app, KeyCode::Backspace);
    let pin = Effect::Ask(Order::Pin("front".into(), 0.1));
    assert_eq!(press(&mut app, KeyCode::Enter), Some(pin));

    press(&mut app, KeyCode::Char('p'));
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Down);
    let cancel = Effect::Ask(Order::Unpin("rear".into()));
    assert_eq!(press(&mut app, KeyCode::Char('c')), Some(cancel));
}

#[test]
fn the_tuning_view_shows_the_conclusion_and_what_it_rests_on() {
    let mut app = app();
    press(&mut app, KeyCode::Char('3'));
    let early = text(&app, 120, 45);
    for needed in [
        "not enough data yet",
        "more to go",
        "Not done yet",
        "calibrat",
    ] {
        assert!(early.contains(needed), "{needed}:\n{early}");
    }
    press(&mut app, KeyCode::Char('m'));
    assert!(text(&app, 80, 24).contains("for 30 min"));
    let start = press(&mut app, KeyCode::Enter);
    assert_eq!(start, Some(Effect::Ask(Order::Calibrate)));

    let past = Duration::from_secs(2 * 3_600);
    let mut app = app_after(past, |pc| {
        pc.calibrate();
        pc.run_for(Duration::from_secs(5_000));
    });
    press(&mut app, KeyCode::Char('3'));
    for (width, height) in [(120, 60), (160, 50), (280, 80)] {
        let drawn = text(&app, width, height);
        for needed in [
            "turns",
            "past ceiling",
            "°C cooler",
            "self-tuner",
            "vram at most",
        ] {
            assert!(
                drawn.contains(needed),
                "{needed} at {width}x{height}:\n{drawn}"
            );
        }
    }
}

#[test]
fn the_health_view_lists_every_problem_and_scrolls_through_events() {
    let mut app = app();
    let health = Health::default();
    health.raise("a", Severity::Warning, "The disk is full", "Make room");
    health.raise("b", Severity::Warning, "A sensor hangs", "Replace it");
    for number in 0..100 {
        health.note(Severity::Notice, format!("event {number}."));
    }
    app.view.health = (*health.report()).clone();
    press(&mut app, KeyCode::Char('4'));
    for (width, height) in SIZES.into_iter().skip(4) {
        let drawn = text(&app, width, height);
        let needed = [
            "The disk is full",
            "Make room",
            "A sensor hangs",
            "Replace it",
            "event 99.",
        ];
        for needed in needed
            .into_iter()
            .chain(["every group has a tachometer", "tick 900"])
        {
            assert!(
                drawn.contains(needed),
                "{needed} at {width}x{height}:\n{drawn}"
            );
        }
    }
    press(&mut app, KeyCode::PageDown);
    let drawn = text(&app, 100, 30);
    assert!(
        !drawn.contains("event 99.") && drawn.contains("event 79."),
        "{drawn}"
    );
    for _ in 0..20 {
        press(&mut app, KeyCode::PageDown);
    }
    assert!(text(&app, 100, 30).contains("event 0."));
}

#[test]
fn the_config_view_marks_what_is_not_saved_and_keeps_a_rejected_draft() {
    let mut app = app();
    let now = Instant::now();
    let welcome = Welcome {
        protocol: PROTOCOL,
        version: "1".to_owned(),
        started_ms: 1,
        config_path: "/etc/smartfans/config.toml".into(),
    };
    app.apply(News::Connected(welcome), now);
    assert!(!app.wants_config(), "not on screen");
    press(&mut app, KeyCode::Char('5'));
    assert!(app.wants_config() && !app.wants_config(), "asks once");
    let texts = Texts {
        running: "floor = 80\nceiling = 255\n".to_owned(),
        file: Some("floor = 60\nceiling = 255\n".to_owned()),
    };
    app.loaded(Ok(texts.clone()), now);
    assert!(text(&app, 80, 24).contains("the same as /etc/smartfans/config.toml"));

    app.view.state.as_mut().expect("state").config_in_file = false;
    assert!(app.wants_config(), "it has changed");
    let drawn = text(&app, 80, 24);
    for needed in [
        "NOT SAVED",
        "1 + floor = 80",
        "2   ceiling = 255",
        "config not saved",
    ] {
        assert!(drawn.contains(needed), "{needed}:\n{drawn}");
    }

    let edit = press(&mut app, KeyCode::Char('e'));
    assert_eq!(edit, Some(Effect::Edit(texts.running.clone())));
    app.rejected("floor = 900".to_owned(), "floor is out of range", now);
    let later = now + Duration::from_secs(600);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    terminal.draw(|frame| app.draw(frame, later)).expect("draw");
    let drawn = terminal.backend().to_string();
    assert!(
        drawn.contains("floor is out of range"),
        "it waits to be read:\n{drawn}"
    );
    let again = press(&mut app, KeyCode::Char('e'));
    assert_eq!(again, Some(Effect::Edit("floor = 900".to_owned())));
    let save = press(&mut app, KeyCode::Char('w'));
    assert!(matches!(save, Some(Effect::Save(path, _)) if path.ends_with("config.toml")));
}
