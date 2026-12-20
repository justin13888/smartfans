//! Integration test: the daemon control loop driven by mock hardware.

use std::sync::Arc;
use std::time::{Duration, Instant};

use smartfans::actuator::{Actuator, MockActuator};
use smartfans::config;
use smartfans::daemon::{LoopCtx, control_tick};
use smartfans::health::Health;
use smartfans::ipc::Feed;
use smartfans::safety::{self, SafetyConfig};
use smartfans::sensor::{MockHwmonSource, SensorSource};
use smartfans::testkit::FakeSysfs;
use smartfans::types::GroupId;

const CONFIG_ONE_GROUP: &str = r#"
[sensors]
cpu = { id = "k10temp:Tctl", target_c = 70.0, ceiling_c = 90.0 }
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
floor = 60
ceiling = 255
slew_normal = 6.0
slew_emergency = 80.0
dwell_secs = 1
"#;

const CONFIG_TWO_GROUPS: &str = r#"
[sensors]
cpu = { id = "k10temp:Tctl", target_c = 70.0, ceiling_c = 90.0 }
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
floor = 60
ceiling = 255
slew_normal = 6.0
slew_emergency = 80.0
dwell_secs = 1
[[fan_group]]
id = "rear"
channels = [{ hwmon = "nct6798", pwm = 2 }]
cools = [{ sensor = "cpu", weight = 0.5 }]
floor = 50
ceiling = 255
slew_normal = 6.0
slew_emergency = 80.0
dwell_secs = 1
"#;

/// Build a fake `nct6798` chip with two PWM channels and two fans.
fn fake_tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tree = FakeSysfs::create(dir.path()).expect("tree");
    let chip = tree.add_chip("nct6798").expect("chip");
    chip.add_pwm(1, 0, 5).expect("pwm1");
    chip.add_pwm(2, 0, 5).expect("pwm2");
    chip.add_fan(1, 1_000).expect("fan1");
    chip.add_fan(2, 900).expect("fan2");
    dir
}

/// Build a loop context for `config_toml` against the fake tree.
fn build_ctx(
    config_toml: &str,
    hwmon_root: &std::path::Path,
    cpu_temp: f32,
) -> (LoopCtx, Arc<MockActuator>, Feed) {
    let config = Arc::new(config::parse(config_toml).expect("config"));
    let sensor: Arc<dyn SensorSource> =
        Arc::new(MockHwmonSource::from_static(&[("k10temp:Tctl", cpu_temp)]));
    let mock = Arc::new(MockActuator::empty());
    let actuator: Arc<dyn Actuator> = mock.clone();
    let feed = Feed::new(Health::default(), "", std::path::Path::new("config.toml"));

    let (watchdog, safety_verdict, _thread) = safety::spawn(
        SafetyConfig::default(),
        Arc::clone(&actuator),
        Health::default(),
        || (),
    )
    .expect("monitor");
    let ctx = LoopCtx::build(
        config,
        hwmon_root,
        sensor,
        actuator,
        feed.clone(),
        watchdog,
        safety_verdict,
    )
    .expect("build loop context");
    (ctx, mock, feed)
}

#[test]
fn a_hot_sensor_ramps_the_group_and_fills_the_snapshot() {
    let dir = fake_tree();
    let (mut ctx, mock, feed) = build_ctx(CONFIG_ONE_GROUP, dir.path(), 85.0);

    let mut now = Instant::now();
    for _ in 0..30 {
        now += Duration::from_secs(1);
        control_tick(&mut ctx, now).expect("control tick");
    }

    // The 85°C CPU (target 70, ceiling 90) drives the fan above its floor.
    assert!(
        mock.duty_log().values().any(|duty| duty.0 > 60),
        "the group should ramp above its floor",
    );

    assert_eq!(feed.state().groups[0].id, GroupId::from("front"));
    assert!(!feed.history(60).times_ms.is_empty());
}

#[test]
fn reloading_adds_a_group_and_keeps_running() {
    let dir = fake_tree();
    let (mut ctx, _mock, feed) = build_ctx(CONFIG_ONE_GROUP, dir.path(), 80.0);

    let mut now = Instant::now();
    for _ in 0..5 {
        now += Duration::from_secs(1);
        control_tick(&mut ctx, now).expect("tick");
    }

    // Reload into a two-group config.
    let new_config = Arc::new(config::parse(CONFIG_TWO_GROUPS).expect("two-group config"));
    ctx.rebuild_for_config(new_config, dir.path())
        .expect("rebuild for the reloaded config");

    for _ in 0..5 {
        now += Duration::from_secs(1);
        control_tick(&mut ctx, now).expect("tick after reload");
    }

    let state = feed.state();
    let groups: Vec<_> = state.groups.iter().map(|group| &*group.id.0).collect();
    assert_eq!(groups, ["front", "rear"]);
}
