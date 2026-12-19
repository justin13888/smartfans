//! Break a running `smartfansd` and check where the fans end up.
//!
//! Every test runs the real binary against a fake hwmon tree.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

use smartfans::testkit::{FakeChip, FakeSysfs};

/// Longer than any deadline the configuration below allows.
const PATIENCE: Duration = Duration::from_secs(20);

const CONFIG: &str = r#"
[daemon]
poll_interval_ms = 100
hardware_wait_secs = 1

[safety]
max_sensor_misses = 3

[sensors]
cpu = "k10temp:Tctl"

[[fan_group]]
id = "case"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 200
slew_normal = 50.0
slew_emergency = 100.0
dwell_secs = 1

[[rule]]
sensor = "cpu"
target_c = 60.0
ceiling_c = 85.0
hard_limit_c = 95.0
hysteresis_c = 2.0
primary = "case"
"#;

/// A daemon running on fake hardware.
struct Rig {
    dir: tempfile::TempDir,
    cpu: FakeChip,
    board: FakeChip,
    daemon: Child,
}

impl Rig {
    /// Start the daemon at 50 °C and wait until it drives the fan.
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path().join("hwmon")).expect("tree");
        let cpu = tree.add_chip("k10temp").expect("chip");
        cpu.add_temp(1, Some("Tctl"), 50_000).expect("temp");
        let board = tree.add_chip("nct6798").expect("chip");
        board.add_pwm(1, 100, 5).expect("pwm");
        board.add_fan(1, 900).expect("fan");
        fs::write(dir.path().join("config.toml"), CONFIG).expect("config");
        let daemon = spawn(dir.path());
        let rig = Self {
            dir,
            cpu,
            board,
            daemon,
        };
        rig.wait_for("control to start", |enable, _| enable == 1);
        rig
    }

    /// `(pwm1_enable, pwm1)`, or zeros where unreadable mid-write.
    fn fan(&self) -> (u8, u8) {
        let read = |file| {
            fs::read_to_string(self.board.dir().join(file))
                .ok()
                .and_then(|text| text.trim().parse().ok())
                .unwrap_or(0)
        };
        (read("pwm1_enable"), read("pwm1"))
    }

    fn wait_for(&self, what: &str, reached: impl Fn(u8, u8) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let (enable, duty) = self.fan();
            if reached(enable, duty) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: enable={enable} duty={duty}",
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_full_speed(&self) {
        self.wait_for("full speed", |enable, duty| (enable, duty) == (1, 255));
    }

    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args([format!("-{name}"), self.daemon.id().to_string()])
            .status()
            .expect("kill");
        assert!(status.success());
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.daemon.try_wait().expect("wait") {
                return status;
            }
            assert!(Instant::now() < deadline, "the daemon did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn record(&self) -> PathBuf {
        self.dir.path().join("run/pwm_originals.json")
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

fn spawn(dir: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_smartfansd"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .arg("--hwmon-root")
        .arg(dir.join("hwmon"))
        .arg("--run-dir")
        .arg(dir.join("run"))
        .arg("--socket")
        .arg(dir.join("sock"))
        .stdin(Stdio::null())
        .spawn()
        .expect("spawn smartfansd")
}

#[test]
fn a_clean_stop_hands_the_fans_back_to_the_firmware() {
    let mut rig = Rig::start();
    rig.signal("TERM");
    assert!(rig.wait_for_exit().success());
    assert_eq!(rig.fan().0, 5);
    assert!(!rig.record().exists());
}

#[test]
fn passing_the_hard_limit_latches_full_speed() {
    let rig = Rig::start();
    rig.cpu.add_temp(1, Some("Tctl"), 96_000).expect("overheat");
    rig.wait_for_full_speed();
    rig.cpu
        .add_temp(1, Some("Tctl"), 40_000)
        .expect("cool down");
    thread::sleep(Duration::from_secs(1));
    assert_eq!(
        rig.fan(),
        (1, 255),
        "cooling down must not release the latch"
    );
}

#[test]
fn losing_a_sensor_latches_full_speed() {
    let rig = Rig::start();
    fs::remove_file(rig.cpu.dir().join("temp1_input")).expect("unplug");
    rig.wait_for_full_speed();
}

#[test]
fn a_fan_that_cannot_be_driven_ends_at_full_speed_and_a_failed_exit() {
    let mut rig = Rig::start();
    fs::remove_file(rig.board.dir().join("pwm1")).expect("break the duty register");
    assert!(!rig.wait_for_exit().success());
    // 0 is "no control, full speed" in the hwmon ABI.
    assert_eq!(rig.fan().0, 0);
}
