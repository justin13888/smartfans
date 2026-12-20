//! [`control_tick`] — one iteration of the control loop.
//!
//! The ordering matters: sensors are read, the controller computes commands,
//! a heartbeat is sent to the safety monitor *before* the duties are written
//! (so the monitor reflects this tick's intent), then the duties are written,
//! telemetry recorded, and the result published to clients.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::config::{Config, Cooling, FanGroupConfig};
use crate::control::Ramp;
use crate::health::Severity;
use crate::ipc::{
    CoolingState, DaemonState, DecidedBy, GroupState, Motion, PinnedState, SensorState,
};
use crate::safety::Heartbeat;
use crate::types::{DutyCycle, FanCommands, GroupId, Rpm, SensorId, SensorReadings};

use super::ControlLoopError;
use super::calibrate::Ended;
use super::loopctx::{ActiveOverride, LoopCtx};

/// How long a channel must behave before its trouble counts as over.
const CALM: Duration = Duration::from_secs(60);

/// Advance the control loop by one tick.
///
/// # Errors
///
/// Returns [`ControlLoopError`] if the sensors cannot be read, the safety
/// monitor is gone, or every actuator write fails.
pub fn control_tick(ctx: &mut LoopCtx, now: Instant) -> Result<(), ControlLoopError> {
    let readings = ctx.sensor.read(now)?;
    update_miss_counts(&mut ctx.miss_counts, &ctx.config, &readings);

    // Drop overrides whose deadline has passed.
    ctx.overrides.retain(|_, over| now < over.expires_at);

    // The controller always runs — even under an override — so the snapshot
    // shows the computed duty and what it follows stays live.
    let (mut commands, next_state) = ctx.controller.step(&readings, ctx.ctrl_state.clone(), now);
    ctx.ctrl_state = next_state;
    apply_overrides(&mut commands, &ctx.overrides, &ctx.config, &readings);

    calibrate(ctx, now, &readings, &mut commands);

    // The actuator enforces this too; here it keeps the reported duties true.
    if ctx.safety_verdict.borrow().latched.is_some() {
        commands
            .values_mut()
            .for_each(|duty| *duty = DutyCycle::MAX);
    }

    // Whoever decided these duties, control carries on from them.
    for (group, duty) in &commands {
        ctx.ctrl_state.resume_from(group, *duty);
    }

    // Heartbeat before the writes: it reflects this tick's intent. The tachs
    // and bad writes are the previous tick's.
    let heartbeat = build_heartbeat(ctx, &readings, &commands, now);
    ctx.watchdog.ping(heartbeat)?;

    write_duties(ctx, &commands, now)?;

    let tachs = read_tachs(ctx);
    ctx.last_tachs.clone_from(&tachs);

    ctx.tick += 1;
    let state = describe(ctx, &readings, &commands, &tachs, now);
    ctx.outputs.record(&state, now);
    if let Some(report) = ctx.tuner.observe(&state) {
        ctx.feed.publish_tuning(report, ctx.tuner.day());
    }
    ctx.feed.publish(state);
    Ok(())
}

/// If a calibration is running, take in this tick's readings, and let it decide
/// the duties unless it is over.
fn calibrate(
    ctx: &mut LoopCtx,
    now: Instant,
    readings: &SensorReadings,
    commands: &mut FanCommands,
) {
    let Some(job) = &mut ctx.calibration else {
        return;
    };
    let (measured, ended) = if ctx.safety_verdict.borrow().latched.is_some() {
        let reason = "every fan has to be at full speed".to_owned();
        (None, Some(Ended::Aborted(reason)))
    } else {
        job.record(readings, &ctx.last_tachs, now)
    };
    if let Some(measured) = measured {
        ctx.tuner.calibrated(measured);
    }
    match ended {
        None => commands.extend(job.duties(now)),
        Some(ended) => {
            ctx.calibration = None;
            match ended {
                Ended::Done => ctx.health.note(Severity::Notice, "Calibration finished"),
                Ended::Aborted(reason) => ctx.health.note(
                    Severity::Warning,
                    format!("Calibration stopped, because {reason}"),
                ),
            }
        }
    }
}

/// Increment the miss count of every absent sensor; reset present ones.
fn update_miss_counts(
    miss: &mut HashMap<SensorId, u32>,
    config: &Config,
    readings: &SensorReadings,
) {
    for (_, sensor) in config.cooled_sensors() {
        let id = &sensor.spec.id;
        let count = miss.entry(id.clone()).or_insert(0);
        if readings.contains_key(id) {
            *count = 0;
        } else {
            *count += 1;
        }
    }
}

/// Replace commanded duties for any group with an active override, unless a
/// sensor it cools is past its ceiling or unreadable. The override resumes once
/// that passes.
fn apply_overrides(
    commands: &mut FanCommands,
    overrides: &HashMap<GroupId, ActiveOverride>,
    config: &Config,
    readings: &SensorReadings,
) {
    for (group, over) in overrides {
        if let Some(group_config) = config.fan_groups.get(group)
            && !too_hot_to_override(group_config, config, readings)
        {
            let duty = DutyCycle::from_fraction(over.fraction)
                .clamp(group_config.floor, group_config.ceiling);
            commands.insert(group.clone(), duty);
        }
    }
}

/// Whether a sensor that a group cools is past its ceiling or unreadable.
fn too_hot_to_override(group: &FanGroupConfig, config: &Config, readings: &SensorReadings) -> bool {
    let mut sensors = group
        .cools
        .iter()
        .filter_map(|c| config.sensors.get(&c.sensor));
    sensors.any(|sensor| {
        readings
            .get(&sensor.spec.id)
            .is_none_or(|reading| reading.value.0 >= sensor.thresholds().ceiling.0)
    })
}

/// Write every group's duty to every one of its channels, noting which writes
/// failed or had been undone. The safety monitor decides when that is too many.
fn write_duties(
    ctx: &mut LoopCtx,
    commands: &FanCommands,
    now: Instant,
) -> Result<(), ControlLoopError> {
    ctx.bad_writes.clear();
    let mut attempted = 0_usize;
    let mut failed = 0_usize;
    for (group, duty) in commands {
        let Some(resolved) = ctx.resolved.groups.get(group) else {
            continue;
        };
        for channel in &resolved.channels {
            attempted += 1;
            let key = format!("channel:{channel}");
            let trouble = match ctx.actuator.set_duty(channel, *duty) {
                Ok(None) => {
                    let calm = ctx
                        .last_bad_write
                        .get(channel)
                        .is_some_and(|last| now.saturating_duration_since(*last) > CALM);
                    if calm {
                        ctx.last_bad_write.remove(channel);
                        ctx.health.clear(&key);
                    }
                    continue;
                }
                Ok(Some(found)) => format!(
                    "{channel} was not as it was set (duty {}, pwm enable {}): something else \
                     drives it too, or it ignores us",
                    found.duty, found.enable,
                ),
                Err(error) => {
                    failed += 1;
                    format!("Could not set the duty of {channel}: {error}")
                }
            };
            let remedy = "Stop other fan tools, and see the guide for your board's driver";
            ctx.health.raise(key, Severity::Warning, trouble, remedy);
            ctx.last_bad_write.insert(channel.clone(), now);
            ctx.bad_writes.push(channel.clone());
        }
    }
    if attempted > 0 && failed == attempted {
        Err(ControlLoopError::ActuatorFailure)
    } else {
        Ok(())
    }
}

/// Read each group's tachometer, if it has one configured, counting failures
/// for the safety monitor.
fn read_tachs(ctx: &mut LoopCtx) -> HashMap<GroupId, Option<Rpm>> {
    let mut tachs = HashMap::new();
    for (group, resolved) in &ctx.resolved.groups {
        let speed = resolved.tach.as_ref().and_then(|channel| {
            let misses = ctx.tach_misses.entry(group.clone()).or_insert(0);
            match ctx.actuator.tach(channel) {
                Ok(rpm) => {
                    *misses = 0;
                    Some(rpm)
                }
                Err(error) => {
                    if *misses == 0 {
                        tracing::warn!("could not read the speed of fan group {group}: {error}");
                    }
                    *misses += 1;
                    None
                }
            }
        });
        tachs.insert(group.clone(), speed);
    }
    tachs
}

/// Assemble the heartbeat sent to the safety monitor.
fn build_heartbeat(
    ctx: &LoopCtx,
    readings: &SensorReadings,
    commands: &FanCommands,
    now: Instant,
) -> Heartbeat {
    Heartbeat {
        at: now,
        sensor_misses: ctx.miss_counts.clone(),
        tach_misses: ctx.tach_misses.clone(),
        tachs: ctx.last_tachs.clone(),
        duties: commands.clone(),
        bad_writes: ctx.bad_writes.clone(),
        sensor_values: readings
            .iter()
            .map(|(id, reading)| (id.clone(), reading.value))
            .collect(),
    }
}

/// Describe this tick for clients.
fn describe(
    ctx: &LoopCtx,
    readings: &SensorReadings,
    commands: &FanCommands,
    tachs: &HashMap<GroupId, Option<Rpm>>,
    now: Instant,
) -> DaemonState {
    let sensors = ctx.config.cooled_sensors().map(|(name, sensor)| {
        let id = &sensor.spec.id;
        let thresholds = sensor.thresholds();
        let reading = readings.get(id);
        SensorState {
            name: name.clone(),
            id: id.clone(),
            value: reading.map(|reading| reading.value.0),
            steady: ctx.ctrl_state.smoothed.get(id).map(|steady| steady.0),
            target: thresholds.target.0,
            ceiling: thresholds.ceiling.0,
            limit: thresholds.limit.0,
            misses: ctx.miss_counts.get(id).copied().unwrap_or(0),
            read_at_ms: reading.map(|reading| reading.timestamp_ms),
        }
    });
    let groups = ctx.config.fan_groups.iter().map(|(id, group)| {
        let duty = commands.get(id).copied().unwrap_or(group.floor);
        describe_group(ctx, readings, (id, group), duty, tachs, now)
    });
    DaemonState {
        tick: ctx.tick,
        at_ms: (ctx.clock)(now),
        interval_ms: ctx.config.daemon.poll_interval_ms,
        observing: ctx.actuator.observes_only(),
        sensors: sensors.collect(),
        groups: groups.collect(),
        calibration: ctx.calibration.as_ref().and_then(|job| job.describe(now)),
        config_in_file: ctx.config_in_file,
        last_reload: ctx.last_reload,
        csv_path: ctx.config.telemetry.csv_path.clone(),
    }
}

/// Describe one fan group for clients.
fn describe_group(
    ctx: &LoopCtx,
    readings: &SensorReadings,
    (id, group): (&GroupId, &FanGroupConfig),
    duty: DutyCycle,
    tachs: &HashMap<GroupId, Option<Rpm>>,
    now: Instant,
) -> GroupState {
    let demands = ctx
        .ctrl_state
        .demands
        .get(id)
        .map_or(&[][..], Vec::as_slice);
    let demand_of = |sensor: &str| demands.iter().find(|demand| demand.sensor == sensor);
    let mut cools: Vec<_> = group
        .cools
        .iter()
        .map(|Cooling { sensor, weight }| {
            let demand = demand_of(sensor);
            CoolingState {
                sensor: sensor.clone(),
                weight: *weight,
                demand: demand.map(|demand| demand.duty.as_fraction()),
                urgent: demand.is_some_and(|demand| demand.emergency),
            }
        })
        .collect();
    cools.sort_by(|a, b| b.demand.unwrap_or(0.0).total_cmp(&a.demand.unwrap_or(0.0)));

    let pinned = ctx.overrides.get(id).map(|pinned| PinnedState {
        duty: pinned.fraction,
        secs_left: pinned.expires_at.saturating_duration_since(now).as_secs(),
        suspended: too_hot_to_override(group, &ctx.config, readings),
    });
    let decided_by = if ctx.safety_verdict.borrow().latched.is_some() {
        DecidedBy::Fault
    } else if ctx.calibration.is_some() {
        DecidedBy::Calibration
    } else if pinned.as_ref().is_some_and(|pinned| !pinned.suspended) {
        DecidedBy::Pin
    } else {
        DecidedBy::Controller
    };
    // At its floor, a group follows nothing.
    let highest = demands
        .first()
        .filter(|demand| decided_by == DecidedBy::Controller && demand.duty > group.floor);
    let goal = match decided_by {
        DecidedBy::Controller => highest.map_or(group.floor, |demand| demand.duty),
        _ => duty,
    };
    let ramp = ctx.ctrl_state.ramps.get(id);
    let motion = match ramp.map(Ramp::direction) {
        _ if decided_by != DecidedBy::Controller => Motion::Resting,
        Some(Ordering::Greater) => Motion::Rising,
        Some(Ordering::Less) => Motion::Falling,
        _ => Motion::Resting,
    };
    let dwell = Duration::from_secs(group.dwell_secs.into());
    let rest = ramp.map_or(Duration::ZERO, |ramp| ramp.rest_left(dwell, now));
    let resolved = ctx.resolved.groups.get(id);
    GroupState {
        id: id.clone(),
        duty: duty.as_fraction(),
        goal: goal.as_fraction(),
        decided_by,
        follows: highest.map(|demand| demand.sensor.clone()),
        cools,
        motion,
        rest_secs: rest.as_secs_f32().ceil() as u32,
        floor: group.floor.as_fraction(),
        ceiling: group.ceiling.as_fraction(),
        rpm: tachs.get(id).copied().flatten().map(|rpm| rpm.0),
        has_tach: group.tach_channel.is_some(),
        simulated: resolved.is_none_or(|found| found.channels.is_empty()),
        pinned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::types::{Celsius, SensorReading};

    const CONFIG: &str = r#"
[sensors]
cpu = { id = "k10temp:Tctl", target_c = 75.0, ceiling_c = 90.0 }
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30
"#;

    #[test]
    fn miss_counts_increment_then_reset() {
        let second_group = r#"
[[fan_group]]
id = "rear"
channels = [{ hwmon = "nct6798", pwm = 2 }]
cools = ["cpu"]
"#;
        let cfg = config::parse(&format!("{CONFIG}{second_group}")).expect("config");
        let mut miss = HashMap::new();
        let id = SensorId::from("k10temp:Tctl");

        update_miss_counts(&mut miss, &cfg, &SensorReadings::new());
        update_miss_counts(&mut miss, &cfg, &SensorReadings::new());
        assert_eq!(miss[&id], 2);

        let mut present = SensorReadings::new();
        present.insert(
            id.clone(),
            SensorReading {
                id: id.clone(),
                value: Celsius(60.0),
                timestamp_ms: 0,
            },
        );
        update_miss_counts(&mut miss, &cfg, &present);
        assert_eq!(miss[&id], 0);
    }

    #[test]
    fn overrides_replace_commands_clamped_to_the_band() {
        let cfg = config::parse(CONFIG).expect("config");
        let mut commands = FanCommands::new();
        let mut overrides = HashMap::new();
        overrides.insert(
            GroupId::from("front"),
            ActiveOverride {
                fraction: 0.0,
                expires_at: Instant::now(),
            },
        );
        let at = |temp: f32| {
            let id = SensorId::from("k10temp:Tctl");
            let reading = SensorReading {
                id: id.clone(),
                value: Celsius(temp),
                timestamp_ms: 0,
            };
            SensorReadings::from([(id, reading)])
        };
        let mut pinned = |readings: &SensorReadings| {
            commands.insert(GroupId::from("front"), DutyCycle(100));
            apply_overrides(&mut commands, &overrides, &cfg, readings);
            commands[&GroupId::from("front")]
        };
        // 0.0 maps below the floor (60) and is clamped up to it.
        assert_eq!(pinned(&at(60.0)), DutyCycle(60));
        // Heat, or not knowing, outranks the override.
        assert_eq!(pinned(&at(90.0)), DutyCycle(100));
        assert_eq!(pinned(&SensorReadings::new()), DutyCycle(100));
    }

    mod loop_tests {
        use std::sync::{Arc, OnceLock};
        use std::time::{Duration, Instant};

        use crate::actuator::{Actuator, MockActuator, Patience, RealHwmonActuator};
        use crate::config;
        use crate::daemon::control_tick;
        use crate::daemon::loopctx::{ActiveOverride, LoopCtx};
        use crate::health::Health;
        use crate::ipc::{DecidedBy, Feed, Motion};
        use crate::safety::{self, Fault, SafetyConfig};
        use crate::sensor::{MockHwmonSource, SensorSource};
        use crate::testkit::{FakeSysfs, Nct6687};
        use crate::tuning::{Effect, GroupCalibration, SelfTuner};
        use crate::types::{Celsius, DutyCycle, GroupId, PwmChannel, SensorId};

        /// Build a loop context wired to a mock sensor and actuator.
        fn loop_ctx(
            readings: &[(&str, f32)],
        ) -> (LoopCtx, Arc<MockActuator>, Feed, tempfile::TempDir) {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut tree = FakeSysfs::create(dir.path()).expect("tree");
            let chip = tree.add_chip("nct6798").expect("chip");
            chip.add_pwm(1, 0, 5).expect("pwm");
            chip.add_fan(1, 1_000).expect("fan");

            let config = Arc::new(config::parse(super::CONFIG).expect("config"));
            let sensor: Arc<dyn SensorSource> = Arc::new(MockHwmonSource::from_static(readings));
            let mock = Arc::new(MockActuator::empty());
            let actuator: Arc<dyn Actuator> = mock.clone();
            let feed = Feed::new(Health::default(), "");

            let (watchdog, safety_verdict, _thread) = safety::spawn(
                SafetyConfig::default(),
                Arc::clone(&actuator),
                Health::default(),
                || (),
            )
            .expect("monitor");
            let ctx = LoopCtx::build(
                config,
                dir.path(),
                sensor,
                actuator,
                feed.clone(),
                watchdog,
                safety_verdict,
            )
            .expect("build loop context");
            (ctx, mock, feed, dir)
        }

        #[tokio::test]
        async fn tick_writes_duty_and_publishes_state() {
            let (mut ctx, mock, feed, _dir) = loop_ctx(&[("k10temp:Tctl", 85.0)]);

            let mut now = Instant::now();
            for _ in 0..20 {
                now += Duration::from_secs(1);
                control_tick(&mut ctx, now).expect("tick");
            }

            // A hot CPU drives the group above its floor of 60.
            assert!(
                mock.duty_log().values().any(|duty| *duty > DutyCycle(60)),
                "expected the group to ramp above its floor",
            );
            let state = feed.state();
            assert_eq!((state.tick, state.sensors[0].name.as_str()), (20, "cpu"));
            let front = &state.groups[0];
            assert_eq!(front.motion, Motion::Rising);
            assert_eq!(front.follows.as_deref(), Some("cpu"));
            assert!(front.goal > front.duty && front.duty > front.floor);
            assert!(
                front.reason().starts_with("rising to"),
                "{}",
                front.reason()
            );
        }

        #[tokio::test]
        async fn an_override_pins_the_group_duty() {
            let (mut ctx, mock, feed, _dir) = loop_ctx(&[("k10temp:Tctl", 60.0)]);
            ctx.overrides.insert(
                GroupId::from("front"),
                ActiveOverride {
                    fraction: 0.8,
                    expires_at: Instant::now() + Duration::from_secs(60),
                },
            );

            control_tick(&mut ctx, Instant::now()).expect("tick");
            // 0.8 of full scale is 204, within the [60, 255] band.
            assert!(
                mock.duty_log().values().any(|duty| *duty == DutyCycle(204)),
                "expected the override duty to be written",
            );
            assert_eq!(feed.state().groups[0].decided_by, DecidedBy::Pin);
        }

        #[tokio::test]
        async fn an_expired_override_is_dropped() {
            let (mut ctx, _mock, _state, _dir) = loop_ctx(&[("k10temp:Tctl", 60.0)]);
            ctx.overrides.insert(
                GroupId::from("front"),
                ActiveOverride {
                    fraction: 0.8,
                    expires_at: Instant::now() - Duration::from_secs(5),
                },
            );

            control_tick(&mut ctx, Instant::now()).expect("tick");
            assert!(ctx.overrides.is_empty(), "expired override should be gone");
        }

        #[tokio::test]
        async fn a_fan_slows_gently_after_an_override() {
            let (mut ctx, mock, _state, _dir) = loop_ctx(&[("k10temp:Tctl", 60.0)]);
            let start = Instant::now();
            let pinned = ActiveOverride {
                fraction: 0.8,
                expires_at: start + Duration::from_secs(2),
            };
            ctx.overrides.insert(GroupId::from("front"), pinned);
            let mut duties = Vec::new();
            for second in 0..5 {
                let now = start + Duration::from_secs(second);
                control_tick(&mut ctx, now).expect("tick");
                duties.extend(mock.duty_log().values().map(|duty| duty.0));
            }
            assert_eq!(duties, [204, 204, 202, 200, 198]);
        }

        /// The self-tuner wants something else than the curves here, and must not
        /// get it.
        #[tokio::test]
        async fn the_self_tuner_cannot_move_a_fan() {
            static START: OnceLock<Instant> = OnceLock::new();
            let start = *START.get_or_init(Instant::now);
            let mut runs = Vec::new();
            for calibrated in [false, true] {
                let (mut ctx, mock, feed, _dir) = loop_ctx(&[("k10temp:Tctl", 88.0)]);
                ctx.clock = |now| {
                    let start = START.get().copied().unwrap_or(now);
                    now.saturating_duration_since(start).as_millis() as u64
                };
                if calibrated {
                    ctx.tuner.calibrated(GroupCalibration {
                        id: GroupId::from("front"),
                        at_ms: 0,
                        low: 0.25,
                        high: 0.75,
                        low_rpm: None,
                        high_rpm: None,
                        effects: vec![Effect {
                            sensor: "cpu".to_owned(),
                            cooler: 10.0,
                            uncertainty: 0.5,
                            lag_secs: Some(30.0),
                        }],
                    });
                }
                let mut duties = Vec::new();
                for second in 0..600 {
                    let now = start + Duration::from_secs(second);
                    control_tick(&mut ctx, now).expect("tick");
                    duties.extend(mock.duty_log().values().copied());
                }
                let report = feed.tuning().borrow().0.clone();
                runs.push((duties, report.groups[0].self_tuner.clone()));
            }
            assert!(matches!(runs[0].1, SelfTuner::Waiting { .. }));
            let SelfTuner::Compared(found) = &runs[1].1 else {
                panic!("{:?}", runs[1].1);
            };
            assert!(
                (found.tuner.duty - found.curves.duty).abs() > 0.02,
                "{found:?}"
            );
            assert_eq!(runs[0].0, runs[1].0);
        }

        /// Run a loop against an `nct6687` until full speed latches, returning
        /// the chip, its channel, and why.
        async fn until_latched(
            cpu: f32,
            prepare: impl FnOnce(&Nct6687, &PwmChannel),
        ) -> (Arc<Nct6687>, PwmChannel, Fault, Health) {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut tree = FakeSysfs::create(dir.path()).expect("tree");
            let board = tree.add_chip("nct6687").expect("chip");
            let channel = PwmChannel::new(board.dir(), 1);
            let chip = Arc::new(Nct6687::new(Duration::from_millis(5)));
            chip.add_channel(channel.pwm_path(), 100);
            prepare(&chip, &channel);

            let patience = Patience {
                settle: Duration::from_millis(20),
                confirm: Duration::from_millis(100),
            };
            let record = dir.path().join("originals.json");
            let actuator: Arc<dyn Actuator> = Arc::new(
                RealHwmonActuator::with_registers(record, chip.clone(), patience)
                    .expect("actuator"),
            );
            let health = Health::default();
            let limits = SafetyConfig {
                hard_limits: [(SensorId::from("k10temp:Tctl"), Celsius(95.0))].into(),
                ..SafetyConfig::default()
            };
            let (watchdog, verdict, _thread) =
                safety::spawn(limits, Arc::clone(&actuator), health.clone(), || ())
                    .expect("monitor");
            let config = super::CONFIG
                .replace("nct6798", "nct6687")
                .replace("slew_normal = 2.0", "slew_normal = 200.0")
                .replace("slew_emergency = 50.0", "slew_emergency = 200.0");
            let mut ctx = LoopCtx::build(
                Arc::new(config::parse(&config).expect("config")),
                dir.path(),
                Arc::new(MockHwmonSource::from_static(&[("k10temp:Tctl", cpu)])),
                actuator,
                Feed::new(health.clone(), ""),
                watchdog,
                verdict.clone(),
            )
            .expect("build loop context");
            for _ in 0..200 {
                control_tick(&mut ctx, Instant::now()).expect("tick");
                tokio::time::sleep(Duration::from_millis(10)).await;
                let latched = verdict.borrow().latched.clone();
                if let Some(fault) = latched {
                    // Further ticks must not undo it.
                    for _ in 0..5 {
                        control_tick(&mut ctx, Instant::now()).expect("tick");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    return (chip, channel, fault, health);
                }
            }
            panic!("never latched");
        }

        #[tokio::test]
        async fn heat_ends_at_full_speed_on_a_chip_that_answers_late() {
            let (chip, channel, fault, health) = until_latched(96.0, |_, _| ()).await;
            assert!(matches!(fault, Fault::HardLimit { .. }), "{fault}");
            let (enable, duty, _) = chip.state(&channel.pwm_path());
            assert_eq!((enable, duty), (1, 255));
            let report = health.report();
            assert!(report.summary().contains("at full speed until a restart"));
            assert!(!report.problems.iter().any(|p| p.key == "full-speed-failed"));
        }

        #[tokio::test]
        async fn a_header_that_ignores_us_latches_full_speed() {
            let deaf = |chip: &Nct6687, channel: &PwmChannel| {
                chip.ignore_writes(&channel.pwm_path());
            };
            let (_, _, fault, health) = until_latched(89.0, deaf).await;
            assert!(matches!(fault, Fault::ControlLost { .. }), "{fault}");
            // Full speed is ignored as well, which must not look like success.
            let report = health.report();
            assert!(report.problems.iter().any(|p| p.key == "full-speed-failed"));
        }
    }
}
