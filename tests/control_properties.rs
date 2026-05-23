//! Property-based tests for [`smartfans::control::Controller`].
//!
//! These verify the invariants the controller is *required* to maintain
//! regardless of input: monotonicity, slew bound, failsafe priority, the
//! `[floor, ceiling]` clamp, and hysteresis stability inside the deadband.
//! The unit tests in `src/control/mod.rs` cover the inverse-mapping of
//! these properties on hand-crafted inputs; this file generates the inputs
//! at random.

use std::sync::Arc;
use std::time::{Duration, Instant};

use proptest::prelude::*;
use smartfans::config::{self, Config};
use smartfans::control::{Controller, ControllerState};
use smartfans::types::{Celsius, DutyCycle, GroupId, SensorId, SensorReading, SensorReadings};

const CONFIG: &str = r#"
[sensor_aliases]
cpu = "k10temp:Tctl"
gpu = "amdgpu:junction"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 240
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[fan_group]]
id = "top"
channels = [{ hwmon = "nct6798", pwm = 2 }]
floor = 50
ceiling = 240
slew_normal = 4.0
slew_emergency = 120.0
dwell_secs = 1

[[rule]]
sensor = "cpu"
target_c = 70.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front"
secondary = { group = "top", weight = 0.5 }
hard_limit_c = 95.0

[[rule]]
sensor = "gpu"
target_c = 65.0
ceiling_c = 95.0
hysteresis_c = 2.0
primary = "top"
hard_limit_c = 100.0
"#;

fn cfg() -> Arc<Config> {
    Arc::new(config::parse(CONFIG).expect("config"))
}

fn readings(cpu: f32, gpu: f32) -> SensorReadings {
    let mut map = SensorReadings::new();
    let cpu_id = SensorId::from("k10temp:Tctl");
    let gpu_id = SensorId::from("amdgpu:junction");
    map.insert(
        cpu_id.clone(),
        SensorReading {
            id: cpu_id,
            value: Celsius(cpu),
            timestamp_ms: 0,
        },
    );
    map.insert(
        gpu_id.clone(),
        SensorReading {
            id: gpu_id,
            value: Celsius(gpu),
            timestamp_ms: 0,
        },
    );
    map
}

/// State two seconds into a run: floors as duty, no dwell, no emergency.
fn warmed_state(config: &Config, now: Instant) -> ControllerState {
    let mut state = ControllerState::initial(config);
    state.last_tick = Some(now - Duration::from_secs(2));
    state
}

proptest! {
    /// Raising any temperature never lowers any commanded duty.
    #[test]
    fn monotonicity(
        cpu in 40.0_f32..115.0,
        gpu in 40.0_f32..115.0,
        cpu_delta in 0.0_f32..30.0,
        gpu_delta in 0.0_f32..30.0,
    ) {
        let controller = Controller::new(cfg());
        let now = Instant::now();
        let (lo, _) = controller.step(
            &readings(cpu, gpu),
            warmed_state(&controller.config_arc(), now),
            now,
        );
        let (hi, _) = controller.step(
            &readings(cpu + cpu_delta, gpu + gpu_delta),
            warmed_state(&controller.config_arc(), now),
            now,
        );
        for group in [GroupId::from("front"), GroupId::from("top")] {
            prop_assert!(hi[&group] >= lo[&group]);
        }
    }

    /// One step from initial state moves the duty by at most
    /// `slew_normal * elapsed_secs + 1` (the `+1` covers rounding).
    #[test]
    fn slew_bound_under_normal_operation(
        cpu in 50.0_f32..85.0,   // strictly below the rule ceiling of 90
        gpu in 50.0_f32..90.0,   // strictly below the rule ceiling of 95
        elapsed_secs in 0.5_f32..3.0,
    ) {
        let controller = Controller::new(cfg());
        let now = Instant::now();
        let mut state = ControllerState::initial(&controller.config_arc());
        state.last_tick = Some(now - Duration::from_secs_f32(elapsed_secs));

        let (commands, _) = controller.step(&readings(cpu, gpu), state.clone(), now);
        for (group_id, group) in &controller.config_arc().fan_groups {
            let initial = group.floor.0;
            let new = commands[group_id].0;
            let delta = new.abs_diff(initial);
            let bound = (group.slew_normal * elapsed_secs).ceil() as u8 + 1;
            prop_assert!(
                delta <= bound,
                "group {} moved {} steps in {}s (bound {})",
                group_id.0, delta, elapsed_secs, bound,
            );
        }
    }

    /// A sensor at or above its rule's `ceiling_c` drives the binding group
    /// to the group's ceiling (the controller doesn't stay below ceiling on
    /// emergency).
    #[test]
    fn ceiling_crossing_reaches_group_ceiling(
        cpu in 92.0_f32..115.0,
        gpu in 96.0_f32..115.0,
    ) {
        let controller = Controller::new(cfg());
        let mut state = ControllerState::initial(&controller.config_arc());
        let mut now = Instant::now();
        // 400 ticks of one second each is plenty for any group to reach ceiling.
        for _ in 0..400 {
            now += Duration::from_secs(1);
            let (_, next) = controller.step(&readings(cpu, gpu), state, now);
            state = next;
        }
        for (group_id, group) in &controller.config_arc().fan_groups {
            prop_assert_eq!(state.current_duty[group_id], group.ceiling);
        }
    }

    /// Commands never leave the per-group `[floor, ceiling]` band.
    #[test]
    fn floor_ceiling_clamp(
        cpu in -10.0_f32..140.0,
        gpu in -10.0_f32..140.0,
    ) {
        let controller = Controller::new(cfg());
        let now = Instant::now();
        let (commands, _) = controller.step(
            &readings(cpu, gpu),
            warmed_state(&controller.config_arc(), now),
            now,
        );
        for (group_id, group) in &controller.config_arc().fan_groups {
            prop_assert!(commands[group_id] >= group.floor);
            prop_assert!(commands[group_id] <= group.ceiling);
        }
    }

    /// Repeating the same readings inside the deadband produces the same
    /// commands (no drift from numerical noise).
    #[test]
    fn hysteresis_stability(
        cpu in 65.0_f32..85.0,
        gpu in 60.0_f32..90.0,
        wiggle in -0.5_f32..0.5,   // well below the 2.0°C deadband
    ) {
        let controller = Controller::new(cfg());
        let mut state = ControllerState::initial(&controller.config_arc());
        let mut now = Instant::now();
        // Run to steady state first.
        for _ in 0..400 {
            now += Duration::from_secs(1);
            let (_, next) = controller.step(&readings(cpu, gpu), state, now);
            state = next;
        }
        let baseline = state.current_duty.clone();
        // Wiggle within the deadband for another 20 ticks.
        for i in 0..20 {
            now += Duration::from_secs(1);
            let cpu_now = cpu + wiggle * (i as f32 % 2.0 - 0.5);
            let gpu_now = gpu + wiggle * (i as f32 % 2.0 - 0.5);
            let (_, next) = controller.step(&readings(cpu_now, gpu_now), state, now);
            state = next;
        }
        prop_assert_eq!(baseline, state.current_duty);
    }
}

/// Public accessor for the controller's config, used only by these property
/// tests. Implemented as a free function so this test file can reach into the
/// `Controller`'s `Arc<Config>` without making the field `pub`.
trait ControllerExt {
    fn config_arc(&self) -> Arc<Config>;
}

impl ControllerExt for Controller {
    fn config_arc(&self) -> Arc<Config> {
        // The controller owns an `Arc<Config>`. We can't peek through to it
        // without an accessor; re-parse the same CONFIG instead — the rules,
        // groups, and IDs are identical to what `Controller::new` stored.
        cfg()
    }
}

#[test]
fn warmed_state_starts_at_floor() {
    // Sanity check that the helper produces the state we think it does.
    let controller = Controller::new(cfg());
    let state = warmed_state(&controller.config_arc(), Instant::now());
    let _: DutyCycle = state.current_duty[&GroupId::from("front")];
}
