//! End-to-end test: the `smartfansd` daemon's lifecycle against a fake tree.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use smartfans::sensor::{RealHwmonSource, SensorSource, SensorSpec};
use smartfans::testkit::FakeSysfs;

/// A one-group configuration matching the fake tree built below.
const CONFIG: &str = r#"
[sensors]
cpu = "k10temp:Tctl"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
tach_channel = { hwmon = "nct6798", fan = 1 }
floor = 60
ceiling = 255
slew_normal = 4.0
slew_emergency = 60.0
dwell_secs = 5

[[rule]]
sensor = "cpu"
target_c = 75.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front"
"#;

/// Read a sysfs-style file and return its trimmed contents.
fn read_trim(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("reading {}: {err}", path.display()))
        .trim()
        .to_owned()
}

/// Poll `path` until its trimmed contents equal `expected`, or panic.
fn wait_for_contents(path: &Path, expected: &str, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if path.exists() && read_trim(path) == expected {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn daemon_takes_control_then_restores_on_sigterm() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hwmon = dir.path().join("hwmon");
    let mut tree = FakeSysfs::create(&hwmon).expect("hwmon tree");

    let sio = tree.add_chip("nct6798").expect("nct6798");
    sio.add_pwm(1, 100, 5).expect("pwm");
    sio.add_fan(1, 1_100).expect("fan");
    let enable = sio.dir().join("pwm1_enable");

    let cpu = tree.add_chip("k10temp").expect("k10temp");
    cpu.add_temp(1, Some("Tctl"), 60_000).expect("temp");

    let config = dir.path().join("config.toml");
    std::fs::write(&config, CONFIG).expect("write config");
    let run_dir = dir.path().join("run");
    let socket = run_dir.join("sock");

    let mut child = Command::new(env!("CARGO_BIN_EXE_smartfansd"))
        .arg("--config")
        .arg(&config)
        .arg("--hwmon-root")
        .arg(&hwmon)
        .arg("--run-dir")
        .arg(&run_dir)
        .arg("--socket")
        .arg(&socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn smartfansd");

    // The daemon switches the channel to manual control (enable = 1).
    wait_for_contents(&enable, "1", "the daemon to take control");

    // Request a graceful shutdown.
    // SAFETY: `child.id()` is a valid PID for a process we own; `kill` with
    // SIGTERM merely posts a signal and cannot violate memory safety.
    let killed = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(killed, 0, "failed to signal the daemon");

    let status = child.wait().expect("wait for the daemon");
    assert!(
        status.success(),
        "the daemon should exit cleanly on SIGTERM"
    );

    // The original control mode (5) was restored on shutdown.
    assert_eq!(
        read_trim(&enable),
        "5",
        "the daemon should restore the original control mode",
    );
}

/// Read-only smoke test against the host's real hwmon tree. Ignored by
/// default; run with `cargo test --test e2e -- --ignored` on real hardware.
#[test]
#[ignore = "requires a real hwmon tree"]
fn real_hwmon_discovery_smoke() {
    let source = RealHwmonSource::new("/sys/class/hwmon");
    let sensors = source.discover().expect("discover sensors");
    let specs: Vec<_> = sensors
        .iter()
        .map(|sensor| SensorSpec::every_tick(sensor.id.as_str()))
        .collect();
    source.watch(&specs);
    let readings = source.read(Instant::now()).expect("read sensors");
    assert!(
        !readings.is_empty(),
        "expected at least one readable sensor"
    );
}
