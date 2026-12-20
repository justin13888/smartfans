//! Control logic subsystem: decide fan duty cycles from sensor readings.
//!
//! [`Controller::step`] is a pure function — no I/O, no global state, all
//! timing passed in explicitly — so the whole control algorithm can be tested
//! deterministically and exhaustively.
//!
//! The algorithm, per rule: average and hysteresis-filter the sensor, evaluate the
//! response curve, scale the result into the fan group's `[floor, ceiling]`
//! band, and mix competing rules per group by taking the **maximum** demand.
//! Then per group: a [`Ramp`] moves the duty there at the slew rate and rests
//! for the dwell time once it arrives.

mod curve;
mod filter;
mod ramp;

pub use curve::{PiecewisePoint, ResponseCurve};
pub use filter::{AverageFilter, HysteresisFilter};
pub use ramp::{Pace, Ramp};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::types::{Celsius, DutyCycle, FanCommands, GroupId, SensorId, SensorReadings};

/// All state carried from one control tick to the next.
///
/// This is pure data: the control loop owns one instance and passes it into
/// [`Controller::step`], receiving the updated state in return.
#[derive(Debug, Clone)]
pub struct ControllerState {
    /// Running average per sensor.
    pub averaged: HashMap<SensorId, Celsius>,
    /// The average after hysteresis: what the curves act on.
    pub smoothed: HashMap<SensorId, Celsius>,
    /// Where each fan group's duty is and where it is going.
    pub ramps: HashMap<GroupId, Ramp>,
    /// Whether each group is currently in emergency (ceiling-crossed) mode.
    pub emergency: HashMap<GroupId, bool>,
    /// Timestamp of the previous tick (`None` before the first tick).
    pub last_tick: Option<Instant>,
}

impl ControllerState {
    /// The initial state: every group at its floor, no dwell lock, no
    /// emergency, no prior tick.
    #[must_use]
    pub fn initial(config: &Config) -> Self {
        Self {
            averaged: HashMap::new(),
            smoothed: HashMap::new(),
            ramps: config
                .fan_groups
                .iter()
                .map(|(id, group)| (id.clone(), Ramp::resting_at(group.floor)))
                .collect(),
            emergency: config
                .fan_groups
                .keys()
                .map(|id| (id.clone(), false))
                .collect(),
            last_tick: None,
        }
    }

    /// A group's current duty, if it is configured.
    #[must_use]
    pub fn duty(&self, group: &GroupId) -> Option<DutyCycle> {
        self.ramps.get(group).map(Ramp::duty)
    }

    /// Note that a group is really running at `duty`, because an override, a
    /// sweep or a fault decided so. Control resumes from there instead of
    /// jumping back to where it would have been.
    pub fn resume_from(&mut self, group: &GroupId, duty: DutyCycle) {
        if let Some(ramp) = self.ramps.get_mut(group)
            && ramp.duty() != duty
        {
            *ramp = Ramp::resting_at(duty);
        }
    }
}

/// The fan control engine.
///
/// Stateless: all mutable state lives in [`ControllerState`]. Re-create the
/// controller with the new config on a reload.
pub struct Controller {
    /// The validated configuration this controller drives from.
    config: Arc<Config>,
}

/// Per-group demand result, shared by [`Controller::step`] and
/// [`Controller::binding_rules`].
struct DemandResult {
    /// Group → (maximum demanded duty, the sensor that produced it).
    best: HashMap<GroupId, (DutyCycle, SensorId)>,
    /// Group → whether any rule places it in emergency mode.
    emergency: HashMap<GroupId, bool>,
    /// Updated running average per sensor.
    averaged: HashMap<SensorId, Celsius>,
    /// Updated smoothed temperature per sensor.
    smoothed: HashMap<SensorId, Celsius>,
}

impl Controller {
    /// Construct a controller for the given configuration.
    #[must_use]
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }

    /// Advance the controller by one tick.
    ///
    /// A pure function: it reads `readings` and `state`, computes
    /// [`FanCommands`], and returns them with the updated [`ControllerState`].
    /// `now` is passed in explicitly so tests can control time.
    #[must_use]
    pub fn step(
        &self,
        readings: &SensorReadings,
        state: ControllerState,
        now: Instant,
    ) -> (FanCommands, ControllerState) {
        let elapsed = state.last_tick.map_or(0.0, |last| {
            now.saturating_duration_since(last).as_secs_f32()
        });
        let demands = self.evaluate_demands(readings, &state, elapsed);

        let mut commands = FanCommands::new();
        let mut ramps = HashMap::new();
        for (group_id, group) in &self.config.fan_groups {
            let emergency = demands.emergency.get(group_id).copied().unwrap_or(false);
            let demand = demands
                .best
                .get(group_id)
                .map_or(group.floor, |(duty, _)| *duty);
            let mut ramp = state
                .ramps
                .get(group_id)
                .cloned()
                .unwrap_or_else(|| Ramp::resting_at(group.floor));
            let pace = Pace {
                normal: group.slew_normal,
                emergency: group.slew_emergency,
                dwell: Duration::from_secs(group.dwell_secs.into()),
            };
            ramp.advance(demand, &pace, elapsed, now, emergency);
            commands.insert(
                group_id.clone(),
                ramp.duty().clamp(group.floor, group.ceiling),
            );
            ramps.insert(group_id.clone(), ramp);
        }

        let new_state = ControllerState {
            averaged: demands.averaged,
            smoothed: demands.smoothed,
            ramps,
            emergency: demands.emergency,
            last_tick: Some(now),
        };
        (commands, new_state)
    }

    /// Identify the rule that is the binding (maximum-demand) constraint for
    /// each fan group. Used by the IPC state snapshot and the TUI debug tab.
    #[must_use]
    pub fn binding_rules(
        &self,
        readings: &SensorReadings,
        state: &ControllerState,
    ) -> HashMap<GroupId, SensorId> {
        self.evaluate_demands(readings, state, 0.0)
            .best
            .into_iter()
            .map(|(group, (_, sensor))| (group, sensor))
            .collect()
    }

    /// Compute, per group, the maximum demanded duty (and its sensor) and the
    /// emergency state, along with the updated smoothed temperatures.
    fn evaluate_demands(
        &self,
        readings: &SensorReadings,
        state: &ControllerState,
        elapsed: f32,
    ) -> DemandResult {
        let mut averaged: HashMap<SensorId, Celsius> = HashMap::new();
        let mut smoothed: HashMap<SensorId, Celsius> = HashMap::new();
        let mut best: HashMap<GroupId, (DutyCycle, SensorId)> = HashMap::new();
        let mut emergency: HashMap<GroupId, bool> = self
            .config
            .fan_groups
            .keys()
            .map(|id| (id.clone(), false))
            .collect();

        for rule in &self.config.rules {
            let raw = readings.get(&rule.sensor_id).map(|reading| reading.value);
            let average = match (raw, state.averaged.get(&rule.sensor_id)) {
                (Some(raw), Some(previous)) => {
                    let filter = AverageFilter {
                        window: rule.average,
                    };
                    filter.apply(raw, *previous, elapsed)
                }
                (Some(raw), None) => raw,
                (None, Some(previous)) => *previous,
                // A sensor never yet seen contributes nothing this tick.
                (None, None) => continue,
            };
            averaged.insert(rule.sensor_id.clone(), average);
            let steady = state
                .smoothed
                .get(&rule.sensor_id)
                .map_or(average, |previous| {
                    let filter = HysteresisFilter {
                        deadband: rule.hysteresis_c,
                    };
                    filter.apply(average, *previous)
                });
            smoothed.insert(rule.sensor_id.clone(), steady);
            // Past the ceiling, neither filter may hold the fans back.
            let hottest = raw.unwrap_or(average);
            let temp = if hottest.0 >= rule.ceiling_c.0 {
                hottest
            } else {
                steady
            };
            let fraction = rule.curve.evaluate(temp, rule.target_c, rule.ceiling_c);

            let targets = std::iter::once((&rule.primary, 1.0_f32)).chain(
                rule.secondary
                    .iter()
                    .map(|secondary| (&secondary.group, secondary.weight)),
            );
            for (group_id, weight) in targets {
                let Some(group) = self.config.fan_groups.get(group_id) else {
                    continue;
                };
                let demand = scale_demand(group.floor, group.ceiling, fraction, weight);
                let replace = best
                    .get(group_id)
                    .is_none_or(|(current, _)| demand > *current);
                if replace {
                    best.insert(group_id.clone(), (demand, rule.sensor_id.clone()));
                }

                // Emergency is per-group and latched: a group already in
                // emergency only leaves it once the sensor drops below
                // `ceiling - hysteresis/2`.
                let was_emergency = state.emergency.get(group_id).copied().unwrap_or(false);
                let threshold = if was_emergency {
                    rule.ceiling_c.0 - rule.hysteresis_c / 2.0
                } else {
                    rule.ceiling_c.0
                };
                if hottest.0 >= threshold {
                    emergency.insert(group_id.clone(), true);
                }
            }
        }

        DemandResult {
            best,
            emergency,
            averaged,
            smoothed,
        }
    }
}

/// Scale a raw `[0, 1]` curve fraction (after applying `weight`) into a fan
/// group's `[floor, ceiling]` duty band.
fn scale_demand(floor: DutyCycle, ceiling: DutyCycle, fraction: f32, weight: f32) -> DutyCycle {
    let span = f32::from(ceiling.0) - f32::from(floor.0);
    let effective = (weight * fraction).clamp(0.0, 1.0);
    DutyCycle(
        (f32::from(floor.0) + effective * span)
            .round()
            .clamp(0.0, 255.0) as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::types::SensorReading;
    use proptest::prelude::*;

    /// Two groups, three rules, with realistic (fast-emergency) slew rates.
    const CONFIG: &str = r#"
[sensors]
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

[[rule]]
sensor = "gpu"
target_c = 65.0
ceiling_c = 95.0
hysteresis_c = 2.0
primary = "top"
"#;

    fn config() -> Arc<Config> {
        Arc::new(config::parse(CONFIG).expect("test config"))
    }

    fn readings(values: &[(&str, f32)]) -> SensorReadings {
        values
            .iter()
            .map(|(id, value)| {
                let id = SensorId::from(*id);
                (
                    id.clone(),
                    SensorReading {
                        id,
                        value: Celsius(*value),
                        timestamp_ms: 0,
                    },
                )
            })
            .collect()
    }

    /// Run the controller to steady state under fixed readings.
    fn run_to_steady(
        controller: &Controller,
        readings: &SensorReadings,
        ticks: u32,
    ) -> FanCommands {
        let mut state = ControllerState::initial(&controller.config);
        let mut now = Instant::now();
        let mut commands = FanCommands::new();
        for _ in 0..ticks {
            now += Duration::from_secs(1);
            let (next_commands, next_state) = controller.step(readings, state, now);
            commands = next_commands;
            state = next_state;
        }
        commands
    }

    #[test]
    fn cool_system_settles_at_the_floor() {
        let controller = Controller::new(config());
        let commands = run_to_steady(
            &controller,
            &readings(&[("k10temp:Tctl", 50.0), ("amdgpu:junction", 45.0)]),
            400,
        );
        assert_eq!(commands[&GroupId::from("front")], DutyCycle(60));
        assert_eq!(commands[&GroupId::from("top")], DutyCycle(50));
    }

    #[test]
    fn hot_sensor_drives_its_primary_group_up() {
        let controller = Controller::new(config());
        let commands = run_to_steady(
            &controller,
            &readings(&[("k10temp:Tctl", 80.0), ("amdgpu:junction", 45.0)]),
            400,
        );
        // CPU at the midpoint of 70..90 → front ramps above its floor.
        assert!(commands[&GroupId::from("front")] > DutyCycle(60));
    }

    #[test]
    fn max_mixing_takes_the_higher_demand() {
        let controller = Controller::new(config());
        // Both rules drive "top": cpu as secondary (weight 0.5), gpu primary.
        let hot_gpu = run_to_steady(
            &controller,
            &readings(&[("k10temp:Tctl", 50.0), ("amdgpu:junction", 90.0)]),
            400,
        );
        let hot_cpu = run_to_steady(
            &controller,
            &readings(&[("k10temp:Tctl", 89.0), ("amdgpu:junction", 50.0)]),
            400,
        );
        // The GPU (primary, full weight) at 90 should out-demand the CPU
        // (secondary, half weight) on the "top" group.
        assert!(hot_gpu[&GroupId::from("top")] > hot_cpu[&GroupId::from("top")]);
    }

    #[test]
    fn sensor_above_ceiling_reaches_full_ceiling() {
        let controller = Controller::new(config());
        let commands = run_to_steady(
            &controller,
            &readings(&[("k10temp:Tctl", 120.0), ("amdgpu:junction", 45.0)]),
            400,
        );
        assert_eq!(commands[&GroupId::from("front")], DutyCycle(240));
    }

    #[test]
    fn first_tick_holds_the_floor() {
        let controller = Controller::new(config());
        let state = ControllerState::initial(&controller.config);
        let (commands, _) = controller.step(
            &readings(&[("k10temp:Tctl", 120.0), ("amdgpu:junction", 120.0)]),
            state,
            Instant::now(),
        );
        // No elapsed time on the first tick → the slew limiter cannot move.
        assert_eq!(commands[&GroupId::from("front")], DutyCycle(60));
    }

    /// Seconds for the shipped example's `front_intake` to get from one duty to
    /// another with the CPU held at a temperature.
    fn seconds_to_reach(temperature: f32, from: u8, to: u8) -> u64 {
        let config = config::parse(include_str!("../../dist/config.example.toml"));
        let controller = Controller::new(Arc::new(config.expect("example")));
        let front = GroupId::from("front_intake");
        let mut state = ControllerState::initial(&controller.config);
        state.resume_from(&front, DutyCycle(from));
        let start = Instant::now();
        for second in 0..7_200 {
            let now = start + Duration::from_secs(second);
            let (commands, next) =
                controller.step(&readings(&[("k10temp:Tctl", temperature)]), state, now);
            if commands[&front] == DutyCycle(to) {
                return second;
            }
            state = next;
        }
        panic!("{to} was never reached");
    }

    /// With a dwell after every step of a ramp, this took 49 minutes.
    #[test]
    fn the_shipped_settings_cross_the_whole_range_within_two_minutes() {
        assert!(seconds_to_reach(89.99, 60, 255) <= 120);
        assert!(seconds_to_reach(40.0, 255, 60) <= 120);
    }

    #[test]
    fn a_short_spike_is_ignored_but_not_past_the_ceiling() {
        let controller = Controller::new(config());
        let front = GroupId::from("front");
        let highest_duty = |spike: f32| {
            let mut state = ControllerState::initial(&controller.config);
            let start = Instant::now();
            let mut highest = 0;
            for second in 0..60 {
                let cpu = if (20..25).contains(&second) {
                    spike
                } else {
                    55.0
                };
                let now = start + Duration::from_secs(second);
                let (commands, next) =
                    controller.step(&readings(&[("k10temp:Tctl", cpu)]), state, now);
                highest = highest.max(commands[&front].0);
                state = next;
            }
            highest
        };
        assert_eq!(highest_duty(80.0), 60);
        // The ceiling is 90, and the fans get there at the emergency rate.
        assert_eq!(highest_duty(90.0), 240);
    }

    #[test]
    fn control_resumes_from_where_an_override_left_the_fan() {
        let controller = Controller::new(config());
        let front = GroupId::from("front");
        let now = Instant::now();
        let mut state = warmed_state(&controller.config, now);
        state.resume_from(&front, DutyCycle(200));
        let (commands, _) = controller.step(&readings(&[("k10temp:Tctl", 50.0)]), state, now);
        assert_eq!(
            commands[&front],
            DutyCycle(192),
            "two seconds at 4 a second"
        );
    }

    #[test]
    fn binding_rule_is_the_highest_demand_sensor() {
        let controller = Controller::new(config());
        let state = ControllerState::initial(&controller.config);
        let binding = controller.binding_rules(
            &readings(&[("k10temp:Tctl", 88.0), ("amdgpu:junction", 50.0)]),
            &state,
        );
        assert_eq!(
            binding[&GroupId::from("front")],
            SensorId::from("k10temp:Tctl")
        );
    }

    /// A state two seconds into a run: floors as duty, no dwell lock, no
    /// emergency — the regime in which the monotonicity invariant holds.
    fn warmed_state(config: &Config, now: Instant) -> ControllerState {
        let mut state = ControllerState::initial(config);
        state.last_tick = Some(now - Duration::from_secs(2));
        state
    }

    proptest! {
        #[test]
        fn raising_temperatures_never_lowers_a_command(
            cpu in 40.0_f32..115.0,
            gpu in 40.0_f32..115.0,
            cpu_delta in 0.0_f32..30.0,
            gpu_delta in 0.0_f32..30.0,
        ) {
            let controller = Controller::new(config());
            let now = Instant::now();
            let lower = readings(&[("k10temp:Tctl", cpu), ("amdgpu:junction", gpu)]);
            let higher = readings(&[
                ("k10temp:Tctl", cpu + cpu_delta),
                ("amdgpu:junction", gpu + gpu_delta),
            ]);
            let (commands_lo, _) =
                controller.step(&lower, warmed_state(&controller.config, now), now);
            let (commands_hi, _) =
                controller.step(&higher, warmed_state(&controller.config, now), now);
            for group in controller.config.fan_groups.keys() {
                prop_assert!(commands_hi[group] >= commands_lo[group]);
            }
        }

        #[test]
        fn commands_always_stay_within_the_group_band(
            cpu in -10.0_f32..140.0,
            gpu in -10.0_f32..140.0,
        ) {
            let controller = Controller::new(config());
            let now = Instant::now();
            let (commands, _) = controller.step(
                &readings(&[("k10temp:Tctl", cpu), ("amdgpu:junction", gpu)]),
                warmed_state(&controller.config, now),
                now,
            );
            for (id, group) in &controller.config.fan_groups {
                prop_assert!(commands[id] >= group.floor);
                prop_assert!(commands[id] <= group.ceiling);
            }
        }
    }
}
