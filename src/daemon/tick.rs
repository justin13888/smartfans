//! [`control_tick`] — one iteration of the control loop.
//!
//! The ordering matters: sensors are read, the controller computes commands,
//! a heartbeat is sent to the safety monitor *before* the duties are written
//! (so the monitor reflects this tick's intent), then the duties are written,
//! telemetry recorded, and the shared [`DaemonState`] snapshot updated.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::health::{HealthReport, Severity};
use crate::ipc::{DaemonState, SensorSnapshot};
use crate::safety::Heartbeat;
use crate::telemetry::TelemetryFrame;
use crate::types::{
    DutyCycle, FanCommands, GroupId, Rpm, SensorId, SensorReadings, unix_millis_now,
};

use super::ControlLoopError;
use super::characterize::{JobTickOutcome, Termination};
use super::loopctx::{ActiveOverride, LoopCtx};

/// Number of recent telemetry frames included in a [`DaemonState`] snapshot.
///
/// Chosen to cover five minutes at the default 1 Hz poll interval — long
/// enough for the TUI's `(dPWM, dT)` correlation view to find meaningful
/// transitions but short enough to stay live (changes within a minute of a
/// config tweak still show up).
const HISTORY_FRAMES: usize = 300;

/// How long a channel must behave before its trouble counts as over.
const CALM: Duration = Duration::from_secs(60);

/// Advance the control loop by one tick.
///
/// # Errors
///
/// Returns [`ControlLoopError`] if the sensors cannot be read, the safety
/// monitor is gone, or every actuator write fails.
pub async fn control_tick(ctx: &mut LoopCtx, now: Instant) -> Result<(), ControlLoopError> {
    let readings = ctx.sensor.read(now)?;
    update_miss_counts(&mut ctx.miss_counts, &ctx.config, &readings);

    // Drop overrides whose deadline has passed.
    ctx.overrides.retain(|_, over| now < over.expires_at);

    // The controller always runs — even under an override — so the snapshot
    // shows the computed duty and the binding rule stays live.
    let (mut commands, next_state) = ctx.controller.step(&readings, ctx.ctrl_state.clone(), now);
    ctx.ctrl_state = next_state;
    apply_overrides(&mut commands, &ctx.overrides, &ctx.config, &readings);

    // Characterization preempts the controller for its target groups (other
    // groups continue normal closed-loop control). The job tick may decide to
    // terminate; if so, the final CSV row is still written below with the
    // post-actuator-write tach readings.
    let job_outcome = advance_characterization(ctx, now, &readings, &mut commands);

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

    finish_characterization(ctx, job_outcome, &readings, &commands, &tachs);

    let frame = build_frame(&readings, &commands, &tachs);
    ctx.ring.push(frame.clone());

    let snapshot = build_daemon_state(ctx, &readings, &commands, &tachs, now);
    ctx.outputs.record(&frame, &snapshot, now);
    *ctx.state.write().await = snapshot;
    Ok(())
}

/// If a characterization job is active, advance it and apply its per-group
/// duty overrides to `commands`. Returns the outcome so the caller can write
/// the CSV row after tachs are sampled.
fn advance_characterization(
    ctx: &mut LoopCtx,
    now: Instant,
    readings: &SensorReadings,
    commands: &mut FanCommands,
) -> Option<JobTickOutcome> {
    let job = ctx.characterization.as_mut()?;
    let outcome = job.advance(now, readings);
    for (group, duty) in &outcome.overrides {
        commands.insert(group.clone(), *duty);
    }
    Some(outcome)
}

/// Write the characterization CSV row (now that tachs are available) and drop
/// the job if this tick was terminal.
fn finish_characterization(
    ctx: &mut LoopCtx,
    outcome: Option<JobTickOutcome>,
    readings: &SensorReadings,
    commands: &FanCommands,
    tachs: &HashMap<GroupId, Option<Rpm>>,
) {
    let Some(outcome) = outcome else { return };
    let Some(job) = ctx.characterization.as_mut() else {
        return;
    };
    if let Err(err) = job.write_csv_row(
        &outcome,
        commands,
        readings,
        &ctx.ctrl_state.smoothed,
        tachs,
    ) {
        ctx.health.raise(
            "characterization-csv",
            Severity::Warning,
            format!("The characterization is not being recorded: {err}"),
            "Check that the disk is not full",
        );
    }
    if let Some(termination) = outcome.terminal {
        let severity = match termination {
            Termination::SensorPanic { .. } => Severity::Warning,
            Termination::Done | Termination::Cancelled => Severity::Notice,
        };
        let reason = termination.reason();
        ctx.health
            .note(severity, format!("Characterization ended: {reason}"));
        ctx.health.clear("characterization-csv");
        ctx.characterization = None;
    }
}

/// Increment the miss count of every absent sensor; reset present ones.
fn update_miss_counts(
    miss: &mut HashMap<SensorId, u32>,
    config: &Config,
    readings: &SensorReadings,
) {
    // Several rules may share a sensor, which is still only one miss.
    let watched: HashSet<_> = config.rules.iter().map(|rule| &rule.sensor_id).collect();
    for id in watched {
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
        let too_hot = config.rules.iter().any(|rule| {
            let cooled_by_group = rule.primary == *group
                || rule.secondary.as_ref().is_some_and(|s| s.group == *group);
            cooled_by_group
                && readings
                    .get(&rule.sensor_id)
                    .is_none_or(|reading| reading.value.0 >= rule.ceiling_c.0)
        });
        if too_hot {
            continue;
        }
        if let Some(group_config) = config.fan_groups.get(group) {
            let duty = DutyCycle::from_fraction(over.fraction)
                .clamp(group_config.floor, group_config.ceiling);
            commands.insert(group.clone(), duty);
        }
    }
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

/// Assemble a telemetry frame for this tick.
fn build_frame(
    readings: &SensorReadings,
    commands: &FanCommands,
    tachs: &HashMap<GroupId, Option<Rpm>>,
) -> TelemetryFrame {
    TelemetryFrame {
        timestamp_ms: unix_millis_now(),
        sensors: readings
            .iter()
            .map(|(id, reading)| (id.0.clone(), reading.value.0))
            .collect(),
        commands: commands
            .iter()
            .map(|(group, duty)| (group.0.clone(), duty.as_fraction()))
            .collect(),
        tachs: tachs
            .iter()
            .map(|(group, tach)| (group.0.clone(), tach.map(|rpm| rpm.0)))
            .collect(),
    }
}

/// Assemble the shared daemon-state snapshot.
fn build_daemon_state(
    ctx: &LoopCtx,
    readings: &SensorReadings,
    commands: &FanCommands,
    tachs: &HashMap<GroupId, Option<Rpm>>,
    now: Instant,
) -> DaemonState {
    let binding = ctx.controller.binding_rules(readings, &ctx.ctrl_state);
    DaemonState {
        observing: ctx.actuator.observes_only(),
        timestamp_ms: unix_millis_now(),
        sensor_misses: ctx.miss_counts.clone(),
        last_reload: ctx.last_reload,
        sensors: readings
            .iter()
            .map(|(id, reading)| {
                (
                    id.clone(),
                    SensorSnapshot {
                        value: reading.value.0,
                        timestamp_ms: reading.timestamp_ms,
                    },
                )
            })
            .collect(),
        smoothed_sensors: ctx
            .ctrl_state
            .smoothed
            .iter()
            .map(|(id, temp)| (id.clone(), temp.0))
            .collect(),
        commands: commands
            .iter()
            .map(|(group, duty)| (group.clone(), duty.as_fraction()))
            .collect(),
        tachs: tachs
            .iter()
            .map(|(group, tach)| (group.clone(), tach.map(|rpm| rpm.0)))
            .collect(),
        binding_rules: binding
            .iter()
            .map(|(group, sensor)| (group.clone(), alias_for(&ctx.config, sensor)))
            .collect(),
        health: HealthReport::clone(&ctx.health.report()),
        safety_status: ctx.safety_verdict.borrow().status(),
        overrides: ctx
            .overrides
            .iter()
            .map(|(group, over)| {
                let left = over.expires_at.saturating_duration_since(now);
                (group.clone(), left.as_secs())
            })
            .collect(),
        history: ctx.ring.recent(HISTORY_FRAMES).cloned().collect(),
        characterization: ctx.characterization.as_ref().map(|job| job.snapshot(now)),
    }
}

/// Find the configured alias for a sensor id, falling back to the id itself.
fn alias_for(config: &Config, sensor_id: &SensorId) -> String {
    config
        .rules
        .iter()
        .find(|rule| &rule.sensor_id == sensor_id)
        .map_or_else(|| sensor_id.0.clone(), |rule| rule.sensor_alias.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::types::{Celsius, SensorReading};

    const CONFIG: &str = r#"
[sensors]
cpu = "k10temp:Tctl"
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30
[[rule]]
sensor = "cpu"
target_c = 75.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front"
"#;

    #[test]
    fn miss_counts_increment_then_reset() {
        let second_rule = &CONFIG[CONFIG.find("[[rule]]").expect("rule")..];
        let cfg = config::parse(&format!("{CONFIG}{second_rule}")).expect("config");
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

    #[test]
    fn alias_for_resolves_the_rule_alias() {
        let cfg = config::parse(CONFIG).expect("config");
        assert_eq!(alias_for(&cfg, &SensorId::from("k10temp:Tctl")), "cpu",);
        assert_eq!(alias_for(&cfg, &SensorId::from("unknown")), "unknown",);
    }

    mod loop_tests {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        use tokio::sync::RwLock;

        use crate::actuator::{Actuator, MockActuator, Patience, RealHwmonActuator};
        use crate::config;
        use crate::daemon::control_tick;
        use crate::daemon::loopctx::{ActiveOverride, LoopCtx};
        use crate::health::Health;
        use crate::ipc::DaemonState;
        use crate::safety::{self, Fault, SafetyConfig};
        use crate::sensor::{MockHwmonSource, SensorSource};
        use crate::testkit::{FakeSysfs, Nct6687};
        use crate::types::{Celsius, DutyCycle, GroupId, PwmChannel, SensorId};

        /// Build a loop context wired to a mock sensor and actuator.
        fn loop_ctx(
            readings: &[(&str, f32)],
        ) -> (
            LoopCtx,
            Arc<MockActuator>,
            Arc<RwLock<DaemonState>>,
            tempfile::TempDir,
        ) {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut tree = FakeSysfs::create(dir.path()).expect("tree");
            let chip = tree.add_chip("nct6798").expect("chip");
            chip.add_pwm(1, 0, 5).expect("pwm");
            chip.add_fan(1, 1_000).expect("fan");

            let config = Arc::new(config::parse(super::CONFIG).expect("config"));
            let sensor: Arc<dyn SensorSource> = Arc::new(MockHwmonSource::from_static(readings));
            let mock = Arc::new(MockActuator::empty());
            let actuator: Arc<dyn Actuator> = mock.clone();
            let state = Arc::new(RwLock::new(DaemonState::default()));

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
                Arc::clone(&state),
                Health::default(),
                watchdog,
                safety_verdict,
            )
            .expect("build loop context");
            (ctx, mock, state, dir)
        }

        #[tokio::test]
        async fn tick_writes_duty_and_publishes_state() {
            let (mut ctx, mock, state, _dir) = loop_ctx(&[("k10temp:Tctl", 85.0)]);

            let mut now = Instant::now();
            for _ in 0..20 {
                now += Duration::from_secs(1);
                control_tick(&mut ctx, now).await.expect("tick");
            }

            // A hot CPU drives the group above its floor of 60.
            assert!(
                mock.duty_log().values().any(|duty| *duty > DutyCycle(60)),
                "expected the group to ramp above its floor",
            );
            let snapshot = state.read().await;
            assert!(snapshot.commands.contains_key(&GroupId::from("front")));
            assert!(
                snapshot
                    .sensors
                    .contains_key(&crate::types::SensorId::from("k10temp:Tctl"))
            );
        }

        #[tokio::test]
        async fn an_override_pins_the_group_duty() {
            let (mut ctx, mock, _state, _dir) = loop_ctx(&[("k10temp:Tctl", 60.0)]);
            ctx.overrides.insert(
                GroupId::from("front"),
                ActiveOverride {
                    fraction: 0.8,
                    expires_at: Instant::now() + Duration::from_secs(60),
                },
            );

            control_tick(&mut ctx, Instant::now()).await.expect("tick");
            // 0.8 of full scale is 204, within the [60, 255] band.
            assert!(
                mock.duty_log().values().any(|duty| *duty == DutyCycle(204)),
                "expected the override duty to be written",
            );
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

            control_tick(&mut ctx, Instant::now()).await.expect("tick");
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
                control_tick(&mut ctx, now).await.expect("tick");
                duties.extend(mock.duty_log().values().map(|duty| duty.0));
            }
            assert_eq!(duties, [204, 204, 202, 200, 198]);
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
                Arc::default(),
                health.clone(),
                watchdog,
                verdict.clone(),
            )
            .expect("build loop context");
            for _ in 0..200 {
                control_tick(&mut ctx, Instant::now()).await.expect("tick");
                tokio::time::sleep(Duration::from_millis(10)).await;
                let latched = verdict.borrow().latched.clone();
                if let Some(fault) = latched {
                    // Further ticks must not undo it.
                    for _ in 0..5 {
                        control_tick(&mut ctx, Instant::now()).await.expect("tick");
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
