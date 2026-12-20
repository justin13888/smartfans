//! Every message of protocol 1 as it was first released.
//!
//! If this fails, clients and daemons of different versions no longer understand
//! each other. Raise [`PROTOCOL`], or make the change additive: a new field
//! needs `#[serde(default)]`. After an additive change, run with `BLESS=1` to
//! record the new messages. The old ones must still parse first.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use smartfans::health::{Health, HealthReport, Severity};
use smartfans::ipc::{CalibrationState, PROTOCOL, Request, Response, Update, Welcome};
use smartfans::telemetry::History;
use smartfans::testkit::sample_state;
use smartfans::tuning::{
    Advice, Comparison, Effect, Finding, GroupCalibration, GroupSignals, GroupTuning, HighestPair,
    SelfTuner, SensorSignals, SensorTuning, TuningReport,
};
use smartfans::types::GroupId;

/// A report with one problem, at fixed times.
fn health() -> HealthReport {
    let health = Health::default();
    health.raise("sensor-lost:x", Severity::Warning, "No reading", "Look");
    let mut report = HealthReport::clone(&health.report());
    report.problems[0].since_ms = 1_700_000_000_000;
    report.events[0].at_ms = 1_700_000_000_000;
    report
}

/// One group and one sensor.
fn tuning() -> TuningReport {
    let group = GroupSignals {
        minutes: 60.0,
        changes: 59.0,
        movements: 16.0,
        reversals: 6.0,
        duty: 0.25,
        at_floor: 0.5,
        at_ceiling: 0.0,
        follows: vec![("cpu".to_owned(), 0.5)],
    };
    let sensor = SensorSignals {
        minutes: 60.0,
        average: 55.0,
        highest: 82.0,
        past_target: 0.25,
        past_ceiling: 0.0,
    };
    TuningReport {
        groups: vec![GroupTuning {
            id: GroupId::from("front"),
            advice: Advice {
                finding: Finding::CouldBeQuieter,
                reason: "cpu stays cool".to_owned(),
                change: Some("Raise target_c of cpu to 75".to_owned()),
            },
            hour: group.clone(),
            day: group,
            calibration: Some(GroupCalibration {
                id: GroupId::from("front"),
                at_ms: 1_700_000_000_000,
                low: 0.25,
                high: 0.75,
                low_rpm: Some(600),
                high_rpm: Some(1_400),
                effects: vec![Effect {
                    sensor: "cpu".to_owned(),
                    cooler: 6.5,
                    uncertainty: 0.5,
                    lag_secs: Some(40.0),
                }],
            }),
            notes: vec!["front also cools disk".to_owned()],
            self_tuner: SelfTuner::Compared(Box::new(Comparison {
                curves: GroupSignals::default(),
                tuner: GroupSignals::default(),
                highest: vec![HighestPair {
                    sensor: "cpu".to_owned(),
                    curves: 84.0,
                    tuner: 82.5,
                }],
                gain_scale: 0.5,
                hour: vec![(0.5, 0.375)],
            })),
        }],
        sensors: vec![SensorTuning {
            name: "cpu".to_owned(),
            hour: sensor.clone(),
            day: sensor,
        }],
    }
}

fn requests() -> Vec<(&'static str, Request)> {
    let front = || GroupId::from("front");
    vec![
        (
            "hello",
            Request::Hello {
                protocol: PROTOCOL,
                client: "smartfansctl 1.0".to_owned(),
            },
        ),
        ("get_state", Request::GetState),
        (
            "subscribe",
            Request::Subscribe {
                history_secs: 3_600,
            },
        ),
        ("get_tuning", Request::GetTuning),
        ("get_config", Request::GetConfig),
        (
            "set_config",
            Request::SetConfig {
                toml: "[sensors]".to_owned(),
            },
        ),
        ("reload", Request::Reload),
        (
            "override",
            Request::Override {
                group: front(),
                duty_fraction: Some(0.5),
                timeout_secs: Some(60),
            },
        ),
        (
            "calibrate",
            Request::Calibrate {
                groups: vec![front()],
                hold_secs: None,
            },
        ),
        ("cancel_calibration", Request::CancelCalibration),
    ]
}

fn responses() -> Vec<(&'static str, Response)> {
    vec![
        (
            "welcome",
            Response::Welcome(Welcome {
                protocol: PROTOCOL,
                version: "1.0".to_owned(),
                started_ms: 1_700_000_000_000,
                config_path: PathBuf::from("/etc/smartfans/config.toml"),
            }),
        ),
        (
            "state",
            Response::State {
                state: Box::new(sample_state()),
                health: health(),
            },
        ),
        ("tuning", Response::Tuning { tuning: tuning() }),
        (
            "config",
            Response::Config {
                toml: "[sensors]".to_owned(),
            },
        ),
        ("ok", Response::Ok),
        (
            "error",
            Response::Error {
                message: "no such group".to_owned(),
            },
        ),
        (
            "calibration_started",
            Response::CalibrationStarted { total_secs: 1_800 },
        ),
    ]
}

fn updates() -> Vec<(&'static str, Update)> {
    let mut calibrating = sample_state();
    let mut history = History::default();
    history.push(&calibrating.frame());
    calibrating.calibration = Some(CalibrationState {
        group: GroupId::from("front"),
        high: true,
        step: 2,
        steps: 6,
        secs_left: 1_400,
    });
    vec![
        (
            "snapshot",
            Update::Snapshot {
                state: Box::new(sample_state()),
                health: health(),
                history: history.clone(),
                day: Box::new(history),
                tuning: Box::new(tuning()),
            },
        ),
        (
            "tick",
            Update::Tick {
                state: Box::new(calibrating),
            },
        ),
        ("health", Update::Health { health: health() }),
        ("tuning", Update::Tuning { tuning: tuning() }),
        ("alive", Update::Alive),
    ]
}

/// Compare messages with the recorded ones, both ways.
fn check<T>(kind: &str, messages: Vec<(&str, T)>)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/fixtures/ipc/v{PROTOCOL}-{kind}.json"));
    let current: BTreeMap<&str, Value> = messages
        .iter()
        .map(|(name, message)| (*name, serde_json::to_value(message).expect("serialize")))
        .collect();
    if let Ok(text) = std::fs::read_to_string(&path) {
        let recorded: BTreeMap<String, Value> = serde_json::from_str(&text).expect("recorded");
        for (name, message) in &messages {
            let Some(old) = recorded.get(*name) else {
                continue;
            };
            let parsed: T = serde_json::from_value(old.clone())
                .unwrap_or_else(|error| panic!("an old {kind} {name} no longer parses: {error}"));
            assert_eq!(&parsed, message, "{kind} {name} changed its meaning");
        }
    }
    if std::env::var_os("BLESS").is_some() {
        let text = serde_json::to_string_pretty(&current).expect("serialize") + "\n";
        std::fs::write(&path, text).expect("record");
    }
    let recorded: BTreeMap<String, Value> =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("a recording")).expect("JSON");
    for (name, message) in current {
        assert_eq!(recorded.get(name), Some(&message), "{kind} {name} changed");
    }
}

#[test]
fn requests_are_as_released() {
    check("requests", requests());
}

#[test]
fn responses_are_as_released() {
    check("responses", responses());
}

#[test]
fn updates_are_as_released() {
    check("updates", updates());
}

#[test]
fn fields_a_newer_version_adds_are_ignored() {
    let mut tick = serde_json::to_value(&updates()[1].1).expect("serialize");
    tick["mood"] = "good".into();
    tick["state"]["groups"][0]["colour"] = "red".into();
    assert_eq!(
        serde_json::from_value::<Update>(tick).expect("parses"),
        updates()[1].1,
    );
}
