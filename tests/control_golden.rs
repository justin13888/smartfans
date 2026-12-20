//! Golden replay test: a recorded thermal scenario through the controller.
//!
//! `tests/golden/sensors.csv` is replayed through the pure controller and the
//! resulting command sequence is compared against the checked-in
//! `tests/golden/commands.csv`. When the controller algorithm changes
//! deliberately, regenerate the golden file:
//!
//! ```text
//! GOLDEN_UPDATE=1 cargo test --test control_golden
//! ```
//!
//! and review the diff as part of the change.

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smartfans::config;
use smartfans::control::{Controller, ControllerState};
use smartfans::sensor::{ReplayHwmonSource, SensorSource};

/// The controller configuration the golden file was recorded against.
const CONFIG: &str = r#"
[sensors]
cpu = "k10temp:Tctl"
gpu = "amdgpu:junction"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 240
slew_normal = 3.0
slew_emergency = 60.0
dwell_secs = 5

[[fan_group]]
id = "top"
channels = [{ hwmon = "nct6798", pwm = 2 }]
floor = 50
ceiling = 240
slew_normal = 3.0
slew_emergency = 60.0
dwell_secs = 5

[[rule]]
sensor = "cpu"
target_c = 70.0
ceiling_c = 92.0
curve = { type = "linear" }
hysteresis_c = 2.0
primary = "front"
secondary = { group = "top", weight = 0.5 }

[[rule]]
sensor = "gpu"
target_c = 65.0
ceiling_c = 95.0
curve = { type = "quadratic" }
hysteresis_c = 2.0
primary = "top"
"#;

/// Absolute path to the golden-data directory.
fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

/// Replay the recorded sensor trace through the controller and render the
/// command sequence as CSV text.
fn render_command_trace() -> String {
    let config = Arc::new(config::parse(CONFIG).expect("golden config"));
    let source =
        ReplayHwmonSource::from_csv(&golden_dir().join("sensors.csv")).expect("read sensors.csv");
    let controller = Controller::new(Arc::clone(&config));
    let mut state = ControllerState::initial(&config);
    let mut now = Instant::now();

    let mut output = String::from("tick,group,duty\n");
    for tick in 0..source.frame_count() {
        now += Duration::from_secs(1);
        let readings = source.read(Instant::now()).expect("replay read");
        let (commands, next_state) = controller.step(&readings, state, now);
        state = next_state;

        let mut groups: Vec<_> = commands.iter().collect();
        groups.sort_by(|a, b| a.0.cmp(b.0));
        for (group, duty) in groups {
            let _ = writeln!(output, "{tick},{},{}", group.0, duty.0);
        }
    }
    output
}

#[test]
fn controller_output_matches_the_golden_file() {
    let trace = render_command_trace();
    let golden = golden_dir().join("commands.csv");

    if std::env::var("GOLDEN_UPDATE").is_ok() {
        std::fs::write(&golden, &trace).expect("write golden commands.csv");
        return;
    }

    let expected = std::fs::read_to_string(&golden).unwrap_or_else(|err| {
        panic!(
            "reading {}: {err} — run `GOLDEN_UPDATE=1 cargo test --test \
             control_golden` to create it",
            golden.display(),
        )
    });
    assert_eq!(
        trace, expected,
        "controller output drifted from the golden file; review the change \
         and regenerate with GOLDEN_UPDATE=1",
    );
}
