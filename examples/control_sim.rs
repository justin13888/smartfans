//! Example: run the pure controller against a scripted thermal scenario.
//!
//! ```text
//! cargo run --example control_sim
//! ```
//!
//! Prints, per tick, the raw CPU temperature, the hysteresis-smoothed value
//! the controller acts on, and the commanded duty — demonstrating how slew
//! limiting turns an abrupt thermal spike into a gentle, quiet fan ramp.

use std::sync::Arc;
use std::time::{Duration, Instant};

use smartfans::config;
use smartfans::control::{Controller, ControllerState};
use smartfans::sensor::{MockHwmonSource, SensorSource};
use smartfans::types::{GroupId, SensorId};

const CONFIG: &str = r#"
[sensors]
cpu = "k10temp:Tctl"

[[fan_group]]
id = "case"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 80
ceiling = 240
slew_normal = 12.0
slew_emergency = 120.0
dwell_secs = 1

[[rule]]
sensor = "cpu"
target_c = 70.0
ceiling_c = 90.0
curve = { type = "linear" }
hysteresis_c = 3.0
primary = "case"
"#;

fn main() -> eyre::Result<()> {
    let cfg = Arc::new(config::parse(CONFIG)?);
    let controller = Controller::new(Arc::clone(&cfg));

    // A scripted CPU run: idle, a load ramp, a spike past the ceiling, then a
    // cooldown back to idle.
    let cpu_run = [
        55.0, 55.0, 60.0, 68.0, 76.0, 84.0, 92.0, 96.0, 90.0, 82.0, 74.0, 66.0, 58.0, 55.0, 55.0,
    ];
    let source = MockHwmonSource::from_sequences(&[("k10temp:Tctl", cpu_run.to_vec())]);

    let cpu = SensorId::from("k10temp:Tctl");
    let case = GroupId::from("case");
    let mut state = ControllerState::initial(&cfg);
    let mut now = Instant::now();

    println!("tick   raw    smoothed   command   duty%   emergency");
    println!("----   -----  --------   -------   -----   ---------");
    for tick in 0..cpu_run.len() {
        now += Duration::from_secs(1);
        let readings = source.read(Instant::now())?;
        let raw = readings[&cpu].value.0;
        let (commands, next) = controller.step(&readings, state, now);

        let smoothed = next.smoothed.get(&cpu).map_or(raw, |c| c.0);
        let duty = commands[&case];
        let emergency = next.emergency.get(&case).copied().unwrap_or(false);
        println!(
            "{tick:>4}   {raw:>5.1}  {smoothed:>7.1}   {:>7}   {:>5.1}   {}",
            duty.0,
            duty.as_fraction() * 100.0,
            if emergency { "EMERGENCY" } else { "-" },
        );
        state = next;
    }
    Ok(())
}
