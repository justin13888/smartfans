//! Integration test: the daemon control loop driven by mock hardware.

use std::sync::Arc;
use std::time::{Duration, Instant};

use smartfans::actuator::{Actuator, MockActuator};
use smartfans::config;
use smartfans::daemon::{LoopCtx, control_tick};
use smartfans::ipc::DaemonState;
use smartfans::safety::{SafetyConfig, SafetyMonitor, SystemClock};
use smartfans::sensor::{MockHwmonSource, SensorSource};
use smartfans::testkit::FakeSysfs;
use smartfans::types::GroupId;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

const CONFIG_ONE_GROUP: &str = r#"
[sensor_aliases]
cpu = "k10temp:Tctl"
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 255
slew_normal = 6.0
slew_emergency = 80.0
dwell_secs = 1
[[rule]]
sensor = "cpu"
target_c = 70.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front"
"#;

const CONFIG_TWO_GROUPS: &str = r#"
[sensor_aliases]
cpu = "k10temp:Tctl"
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 255
slew_normal = 6.0
slew_emergency = 80.0
dwell_secs = 1
[[fan_group]]
id = "rear"
channels = [{ hwmon = "nct6798", pwm = 2 }]
floor = 50
ceiling = 255
slew_normal = 6.0
slew_emergency = 80.0
dwell_secs = 1
[[rule]]
sensor = "cpu"
target_c = 70.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front"
secondary = { group = "rear", weight = 0.5 }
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
) -> (LoopCtx, Arc<MockActuator>, Arc<RwLock<DaemonState>>) {
    let config = Arc::new(config::parse(config_toml).expect("config"));
    let sensor: Arc<dyn SensorSource> =
        Arc::new(MockHwmonSource::from_static(&[("k10temp:Tctl", cpu_temp)]));
    let mock = Arc::new(MockActuator::empty());
    let actuator: Arc<dyn Actuator> = mock.clone();
    let state = Arc::new(RwLock::new(DaemonState::default()));

    let (_monitor, watchdog, safety_status) = SafetyMonitor::new(
        SafetyConfig::default(),
        Arc::clone(&actuator),
        SystemClock,
        32,
        CancellationToken::new(),
    );
    let ctx = LoopCtx::build(
        config,
        hwmon_root,
        sensor,
        actuator,
        Arc::clone(&state),
        watchdog,
        safety_status,
    )
    .expect("build loop context");
    (ctx, mock, state)
}

#[tokio::test]
async fn a_hot_sensor_ramps_the_group_and_fills_the_snapshot() {
    let dir = fake_tree();
    let (mut ctx, mock, state) = build_ctx(CONFIG_ONE_GROUP, dir.path(), 85.0);

    let mut now = Instant::now();
    for _ in 0..30 {
        now += Duration::from_secs(1);
        control_tick(&mut ctx, now).await.expect("control tick");
    }

    // The 85°C CPU (target 70, ceiling 90) drives the fan above its floor.
    assert!(
        mock.duty_log().values().any(|duty| duty.0 > 60),
        "the group should ramp above its floor",
    );

    let snapshot = state.read().await;
    assert!(snapshot.commands.contains_key(&GroupId::from("front")));
    assert!(
        !snapshot.history.is_empty(),
        "telemetry history is recorded"
    );
}

#[tokio::test]
async fn reloading_adds_a_group_and_keeps_running() {
    let dir = fake_tree();
    let (mut ctx, _mock, state) = build_ctx(CONFIG_ONE_GROUP, dir.path(), 80.0);

    let mut now = Instant::now();
    for _ in 0..5 {
        now += Duration::from_secs(1);
        control_tick(&mut ctx, now).await.expect("tick");
    }

    // Reload into a two-group config.
    let new_config = Arc::new(config::parse(CONFIG_TWO_GROUPS).expect("two-group config"));
    ctx.rebuild_for_config(new_config, dir.path())
        .expect("rebuild for the reloaded config");

    for _ in 0..5 {
        now += Duration::from_secs(1);
        control_tick(&mut ctx, now)
            .await
            .expect("tick after reload");
    }

    let snapshot = state.read().await;
    assert!(snapshot.commands.contains_key(&GroupId::from("front")));
    assert!(
        snapshot.commands.contains_key(&GroupId::from("rear")),
        "the reloaded group should now be controlled",
    );
}
