//! Microbenchmark: one [`Controller::step`] invocation under a realistic load.
//!
//! Run with `just bench` or `cargo bench --bench control_tick`. Implicit
//! requirement: the tick stays well under 1 ms — the daemon polls at 1 Hz, so
//! anything in the millisecond range is functionally free.

// Criterion's macros emit items without doc comments; the rest of the file is
// fully documented, so silencing the lint here is correct.
#![allow(missing_docs)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use criterion::{Criterion, criterion_group, criterion_main};
use smartfans::config::{self, Config};
use smartfans::control::{Controller, ControllerState};
use smartfans::types::{Celsius, SensorId, SensorReading, SensorReadings};

const CONFIG: &str = r#"
[sensors]
cpu = "k10temp:Tctl"
gpu = "amdgpu:junction"
nvme = "nvme:Composite"
ccd1 = "k10temp:Tccd1"
ccd2 = "k10temp:Tccd2"
vrm = "nct6798:VRM"

[[fan_group]]
id = "front_intake"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 240
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[fan_group]]
id = "top_exhaust"
channels = [{ hwmon = "nct6798", pwm = 2 }]
floor = 50
ceiling = 240
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[fan_group]]
id = "rear_exhaust"
channels = [{ hwmon = "nct6798", pwm = 3 }]
floor = 60
ceiling = 240
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[fan_group]]
id = "bottom_intake"
channels = [{ hwmon = "nct6798", pwm = 4 }]
floor = 50
ceiling = 220
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[fan_group]]
id = "side_intake"
channels = [{ hwmon = "nct6798", pwm = 5 }]
floor = 50
ceiling = 220
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[fan_group]]
id = "vrm_aux"
channels = [{ hwmon = "nct6798", pwm = 6 }]
floor = 40
ceiling = 200
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[rule]]
sensor = "cpu"
target_c = 70.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front_intake"
secondary = { group = "top_exhaust", weight = 0.5 }

[[rule]]
sensor = "gpu"
target_c = 65.0
ceiling_c = 95.0
hysteresis_c = 2.0
primary = "rear_exhaust"
secondary = { group = "side_intake", weight = 0.4 }

[[rule]]
sensor = "nvme"
target_c = 60.0
ceiling_c = 75.0
hysteresis_c = 1.5
primary = "bottom_intake"

[[rule]]
sensor = "ccd1"
target_c = 70.0
ceiling_c = 92.0
hysteresis_c = 2.0
primary = "front_intake"

[[rule]]
sensor = "ccd2"
target_c = 70.0
ceiling_c = 92.0
hysteresis_c = 2.0
primary = "top_exhaust"

[[rule]]
sensor = "vrm"
target_c = 65.0
ceiling_c = 85.0
hysteresis_c = 2.0
primary = "vrm_aux"
"#;

fn make_readings() -> SensorReadings {
    let ids_and_temps = [
        ("k10temp:Tctl", 78.0),
        ("amdgpu:junction", 72.0),
        ("nvme:Composite", 62.0),
        ("k10temp:Tccd1", 76.0),
        ("k10temp:Tccd2", 77.0),
        ("nct6798:VRM", 68.0),
    ];
    let mut map = SensorReadings::new();
    for (id, temp) in ids_and_temps {
        let id = SensorId::from(id);
        map.insert(
            id.clone(),
            SensorReading {
                id,
                value: Celsius(temp),
                timestamp_ms: 0,
            },
        );
    }
    map
}

fn warmed_state(config: &Config, now: Instant) -> ControllerState {
    let mut state = ControllerState::initial(config);
    state.last_tick = Some(now - Duration::from_secs(2));
    state
}

fn bench_step(c: &mut Criterion) {
    let config = Arc::new(config::parse(CONFIG).expect("config"));
    let controller = Controller::new(Arc::clone(&config));
    let readings = make_readings();
    let now = Instant::now();
    let state = warmed_state(&config, now);

    c.bench_function("control_tick step (6 sensors, 6 groups, 6 rules)", |b| {
        b.iter(|| {
            std::hint::black_box(controller.step(&readings, state.clone(), now));
        });
    });
}

criterion_group!(benches, bench_step);
criterion_main!(benches);
