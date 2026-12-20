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
cpu = { id = "k10temp:Tctl", average_secs = 0, target_c = 60.0, ceiling_c = 85.0, limit_c = 95.0 }

[[fan_group]]
id = "case"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
floor = 60
ceiling = 200
slew_normal = 50.0
slew_emergency = 100.0
dwell_secs = 1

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
        let rig = Self::start_with(CONFIG, |_| ());
        rig.wait_for_control();
        rig
    }

    /// Start the daemon with a given configuration on hardware altered by
    /// `prepare`, without waiting for anything.
    fn start_with(config: &str, prepare: impl FnOnce(&FakeChip)) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path().join("hwmon")).expect("tree");
        let cpu = tree.add_chip("k10temp").expect("chip");
        cpu.add_temp(1, Some("Tctl"), 50_000).expect("temp");
        let board = tree.add_nct6798().expect("chip");
        fs::write(dir.path().join("config.toml"), config).expect("config");
        prepare(&board);
        let daemon = spawn(dir.path());
        Self {
            dir,
            cpu,
            board,
            daemon,
        }
    }

    /// Kill the daemon outright, as the OOM killer would.
    fn kill(&mut self) {
        self.daemon.kill().expect("kill");
        self.daemon.wait().expect("reap");
    }

    /// Start another daemon on the same hardware.
    fn restart(&mut self) {
        self.daemon = spawn(self.dir.path());
    }

    /// `(pwm1_enable, pwm1)`, with zero for a missing file.
    fn fan(&self) -> (u8, u8) {
        let read = |file| {
            loop {
                let Ok(text) = fs::read_to_string(self.board.dir().join(file)) else {
                    return 0;
                };
                // Unlike sysfs, a plain file is briefly empty while written.
                if let Ok(value) = text.trim().parse() {
                    return value;
                }
                thread::yield_now();
            }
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

    /// Wait for the first control tick, after which start-up is over.
    fn wait_for_control(&self) {
        let deadline = Instant::now() + PATIENCE;
        while !self.status().contains("limit 95 °C") {
            assert!(Instant::now() < deadline, "the daemon never started");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until `smartfansctl status` mentions something.
    fn wait_for_status(&self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.status().contains(text) {
            assert!(
                Instant::now() < deadline,
                "no {text:?} in: {}",
                self.status()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// What `smartfansctl status` prints.
    fn status(&self) -> String {
        status(self.dir.path())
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

    /// Run `smartfansd failsafe`, as the unit's `ExecStopPost=` does.
    fn failsafe(&self) -> ExitStatus {
        smartfansd(self.dir.path())
            .arg("failsafe")
            .status()
            .expect("run failsafe")
    }

    /// Rewrite the configuration file and ask the daemon to load it.
    fn reload(&self, config: &str) -> ExitStatus {
        fs::write(self.dir.path().join("config.toml"), config).expect("config");
        Command::new(env!("CARGO_BIN_EXE_smartfansctl"))
            .arg("--socket")
            .arg(self.dir.path().join("sock"))
            .arg("reload")
            .status()
            .expect("run smartfansctl")
    }

    fn record(&self) -> PathBuf {
        self.dir.path().join("run/pwm_originals.json")
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        // It may have exited already, which is what some tests are about.
        drop(self.daemon.kill());
        drop(self.daemon.wait());
    }
}

fn spawn(dir: &Path) -> Child {
    smartfansd(dir)
        .arg("--socket")
        .arg(dir.join("sock"))
        .spawn()
        .expect("spawn smartfansd")
}

/// What `smartfansctl status` prints for the daemon in a directory.
fn status(dir: &Path) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_smartfansctl"))
        .arg("--socket")
        .arg(dir.join("sock"))
        .arg("status")
        .output()
        .expect("run smartfansctl");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The daemon's command line for a rig's directory.
fn smartfansd(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_smartfansd"));
    command
        .arg("--config")
        .arg(dir.join("config.toml"))
        .arg("--hwmon-root")
        .arg(dir.join("hwmon"))
        .arg("--run-dir")
        .arg(dir.join("run"))
        .arg("--state-dir")
        .arg(dir.join("state"))
        .stdin(Stdio::null());
    command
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
fn a_kill_and_restart_still_ends_with_the_firmware_in_control() {
    let mut rig = Rig::start();
    rig.kill();
    rig.board.add_pwm(1, 61, 1).expect("a recognisable duty");
    rig.restart();
    // Control resumes from full speed, not from wherever the fan was left.
    rig.wait_for("control to resume", |enable, duty| {
        enable == 1 && (150..=200).contains(&duty)
    });
    rig.signal("TERM");
    assert!(rig.wait_for_exit().success());
    assert_eq!(rig.fan().0, 5);
}

#[test]
fn a_restart_that_cannot_start_leaves_full_speed() {
    let mut rig = Rig::start();
    rig.kill();
    fs::write(rig.dir.path().join("config.toml"), "broken").expect("break the config");
    rig.restart();
    assert!(!rig.wait_for_exit().success());
    assert_eq!(rig.fan(), (1, 255));
}

#[test]
fn failing_halfway_through_start_up_leaves_full_speed() {
    let config = CONFIG.replace(
        r#"pwm = 1 }]"#,
        r#"pwm = 1 }, { hwmon = "nct6798", pwm = 2 }]"#,
    );
    let mut rig = Rig::start_with(&config, |board| {
        board.write_raw("pwm2_enable", "?").expect("break pwm2");
    });
    assert!(!rig.wait_for_exit().success());
    assert_eq!(rig.fan(), (1, 255));
}

#[test]
fn a_full_disk_does_not_cost_fan_control() {
    let config = CONFIG.replace(
        "[daemon]",
        "[telemetry]\ncsv_path = \"/dev/full\"\n[daemon]",
    );
    let rig = Rig::start_with(&config, |_| ());
    rig.wait_for_control();
    thread::sleep(Duration::from_secs(1));
    rig.cpu.add_temp(1, Some("Tctl"), 84_000).expect("warm up");
    rig.wait_for("the fan to follow", |enable, duty| {
        enable == 1 && duty > 150 && duty <= 200
    });
}

#[test]
fn the_failsafe_command_rescues_the_fans_after_a_kill() {
    let mut rig = Rig::start();
    rig.kill();
    assert!(rig.failsafe().success());
    assert_eq!(rig.fan(), (1, 255));
    assert!(rig.failsafe().success(), "running it twice is fine");

    // The next clean stop can still give the fans back to the firmware.
    rig.restart();
    rig.wait_for("control to resume", |_, duty| (60..=200).contains(&duty));
    rig.signal("TERM");
    assert!(rig.wait_for_exit().success());
    assert_eq!(rig.fan().0, 5);
}

#[test]
fn the_failsafe_command_leaves_the_firmware_alone_after_a_clean_stop() {
    let mut rig = Rig::start();
    rig.signal("TERM");
    rig.wait_for_exit();
    let before = rig.fan();
    assert!(rig.failsafe().success());
    assert_eq!(rig.fan(), before);
}

#[test]
fn a_corrupt_record_falls_back_to_the_configured_channels() {
    let mut rig = Rig::start();
    rig.kill();
    fs::write(rig.record(), "{").expect("corrupt");
    rig.board.add_pwm(1, 61, 1).expect("reset the duty");
    assert!(rig.failsafe().success());
    assert_eq!(rig.fan(), (1, 255));

    rig.board.add_pwm(1, 61, 1).expect("reset the duty");
    rig.restart();
    assert!(!rig.wait_for_exit().success());
    assert_eq!(rig.fan(), (1, 255));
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
fn a_reload_changes_the_hard_limit_too() {
    let rig = Rig::start();
    let stricter = CONFIG
        .replace("target_c = 60.0", "target_c = 20.0")
        .replace("ceiling_c = 85.0", "ceiling_c = 40.0")
        .replace("limit_c = 95.0", "limit_c = 45.0");
    assert!(rig.reload(&stricter).success());
    rig.wait_for_full_speed();

    // Going back to the lax limits does not undo the latch.
    assert!(rig.reload(CONFIG).success());
    thread::sleep(Duration::from_secs(1));
    assert_eq!(rig.fan(), (1, 255));
}

#[test]
fn heat_ends_a_calibration_and_gets_the_fans_back() {
    let rig = Rig::start();
    let calibrate = |group: &str| {
        Command::new(env!("CARGO_BIN_EXE_smartfansctl"))
            .arg("--socket")
            .arg(rig.dir.path().join("sock"))
            .args(["calibrate", group, "--hold-secs", "60"])
            .status()
            .expect("run smartfansctl")
            .success()
    };
    assert!(!calibrate("nothing"), "there is no such group");
    assert!(calibrate("case"));
    rig.wait_for_status("held for the calibration");
    assert!(!calibrate("case"), "one at a time");

    // Past the sensor's ceiling, the controller wants the group's ceiling.
    rig.cpu.add_temp(1, Some("Tctl"), 90_000).expect("heat");
    rig.wait_for("the ceiling", |enable, duty| (enable, duty) == (1, 200));
    assert!(!rig.status().contains("calibration"));
    assert!(!calibrate("case"), "not while it is hot");
}

#[test]
fn a_reload_the_hardware_cannot_satisfy_is_rejected() {
    let rig = Rig::start();
    for broken in [
        CONFIG.replace("k10temp:Tctl", "k10temp:Nope"),
        CONFIG.replace("nct6798", "nct0000"),
        "nonsense".to_owned(),
    ] {
        assert!(!rig.reload(&broken).success());
    }
    // The old configuration still drives the fan.
    rig.cpu.add_temp(1, Some("Tctl"), 84_000).expect("warm up");
    rig.wait_for("the fan to follow", |enable, duty| {
        enable == 1 && duty > 150 && duty <= 200
    });
}

#[test]
fn control_is_taken_back_from_the_firmware() {
    let rig = Rig::start();
    rig.board.add_pwm(1, 10, 5).expect("firmware takes over");
    rig.wait_for("control to return", |enable, duty| {
        enable == 1 && (60..=200).contains(&duty)
    });
}

#[test]
fn a_fan_the_firmware_will_not_give_up_ends_at_full_speed() {
    let rig = Rig::start();
    let deadline = Instant::now() + PATIENCE;
    while rig.fan() != (1, 255) {
        assert!(Instant::now() < deadline, "never gave up");
        if rig.fan().0 == 1 {
            rig.board.add_pwm(1, 10, 5).expect("firmware takes over");
        }
        thread::sleep(Duration::from_millis(150));
    }
    thread::sleep(Duration::from_secs(1));
    assert_eq!(rig.fan(), (1, 255));
}

#[test]
fn problems_are_reported_with_their_reason_until_they_are_over() {
    // A log that cannot be written is said to be so.
    let telemetry = "[telemetry]\ncsv_path = \"/dev/full\"\n[daemon]";
    let rig = Rig::start_with(&CONFIG.replace("[daemon]", telemetry), |_| ());
    rig.wait_for_status("Telemetry is not being logged");

    // A reload that is refused says why, and is forgiven once one succeeds.
    assert!(!rig.reload("nonsense").success());
    let status = rig.status();
    assert!(
        status.contains("The configuration file was rejected") && status.contains("nonsense"),
        "{status}",
    );
    assert!(rig.reload(CONFIG).success());
    let status = rig.status();
    assert!(!status.contains("Problems"), "{status}");

    // So is a file that has gone, which would only matter at the next start.
    fs::remove_file(rig.dir.path().join("config.toml")).expect("remove");
    rig.wait_for_status("is unreadable");

    // All of it can be read back later.
    let events = fs::read_to_string(rig.dir.path().join("state/events.jsonl")).expect("events");
    for expected in [
        "Starting smartfansd",
        "not being logged",
        "nonsense",
        "Over: ",
    ] {
        assert!(events.contains(expected), "{expected}: {events}");
    }
}

#[test]
fn an_unclean_stop_is_on_record() {
    let mut rig = Rig::start();
    rig.kill();
    rig.restart();
    rig.wait_for_status("ALL GOOD");
    let events = fs::read_to_string(rig.dir.path().join("state/events.jsonl")).expect("events");
    assert!(events.contains("did not stop cleanly"), "{events}");
}

#[test]
fn a_tachometer_that_disappears_is_reported() {
    let config = CONFIG.replace(
        "floor = 60",
        "tach_channel = { hwmon = \"nct6798\", fan = 1 }\nfloor = 60",
    );
    let rig = Rig::start_with(&config, |_| ());
    rig.wait_for_control();
    assert!(!rig.status().contains("tachometer"));
    fs::remove_file(rig.board.dir().join("fan1_input")).expect("unplug");
    rig.wait_for_status("the tachometer of fan group case");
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

#[test]
fn observe_mode_never_writes_to_the_hardware() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tree = FakeSysfs::create(dir.path().join("hwmon")).expect("tree");
    let cpu = tree.add_chip("k10temp").expect("chip");
    cpu.add_temp(1, Some("Tctl"), 50_000).expect("temp");
    let board = tree.add_nct6798().expect("chip");
    let snapshot = || {
        let files = fs::read_dir(board.dir()).expect("read dir");
        let mut files: Vec<_> = files
            .map(|file| {
                let path = file.expect("entry").path();
                let modified = path.metadata().expect("stat").modified().expect("mtime");
                (path, modified)
            })
            .collect();
        files.sort();
        files
    };
    let before = snapshot();

    // The second group's chip does not exist, which is fine when observing.
    let absent = CONFIG[CONFIG.find("[[fan_group]]").expect("group")..]
        .replace("\"case\"", "\"absent\"")
        .replace("nct6798", "nct0000");
    fs::write(dir.path().join("config.toml"), format!("{CONFIG}{absent}")).expect("config");
    let mut daemon = KillOnDrop(
        smartfansd(dir.path())
            .arg("--observe")
            .arg("--socket")
            .arg(dir.path().join("sock"))
            .spawn()
            .expect("spawn smartfansd"),
    );
    let wait_for_status = |wanted: &str| {
        let deadline = Instant::now() + PATIENCE;
        while !status(dir.path()).contains(wanted) {
            assert!(
                Instant::now() < deadline,
                "no {wanted:?} in {}",
                status(dir.path())
            );
            thread::sleep(Duration::from_millis(50));
        }
    };
    wait_for_status("ONLY OBSERVING");
    cpu.add_temp(1, Some("Tctl"), 96_000).expect("overheat");
    wait_for_status("would be at full speed until a restart");
    daemon.0.kill().expect("kill");
    daemon.0.wait().expect("reap");
    assert_eq!(snapshot(), before);
}

/// A daemon that does not outlive a failed test.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // It may have exited already.
        drop(self.0.kill());
        drop(self.0.wait());
    }
}
