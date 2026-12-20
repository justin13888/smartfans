//! Integration test: `smartfansctl` driving a live `smartfansd`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use smartfans::testkit::FakeSysfs;

/// A configuration matching the chips that [`FakeSysfs::typical`] creates.
const CONFIG: &str = r#"
[sensors]
cpu = { id = "k10temp:Tctl", target_c = 75.0, ceiling_c = 90.0, limit_c = 95.0 }

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
cools = ["cpu"]
tach_channel = { hwmon = "nct6798", fan = 1 }
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30

"#;

/// A running `smartfansd`, killed when this guard is dropped.
struct Daemon {
    child: Child,
    socket: PathBuf,
    dir: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // It may have exited already.
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

/// Start a daemon against a fake hwmon tree and wait for its first tick.
fn start_daemon() -> Daemon {
    let dir = tempfile::tempdir().expect("tempdir");
    let hwmon = dir.path().join("hwmon");
    FakeSysfs::typical(&hwmon).expect("fake hwmon tree");

    let config_path = dir.path().join("config.toml");
    std::fs::write(&config_path, CONFIG).expect("write config");
    let run_dir = dir.path().join("run");
    let socket = run_dir.join("sock");

    let child = Command::new(env!("CARGO_BIN_EXE_smartfansd"))
        .arg("--config")
        .arg(&config_path)
        .arg("--hwmon-root")
        .arg(&hwmon)
        .arg("--run-dir")
        .arg(&run_dir)
        .arg("--state-dir")
        .arg(dir.path().join("state"))
        .arg("--socket")
        .arg(&socket)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn smartfansd");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "smartfansd never created its socket",
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    while !ctl(&socket)
        .args(["--json", "status"])
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("k10temp"))
    {
        assert!(Instant::now() < deadline, "smartfansd never ran a tick");
        std::thread::sleep(Duration::from_millis(50));
    }
    Daemon { child, socket, dir }
}

/// A `smartfansctl` command pointed at `socket`.
fn ctl(socket: &Path) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::new(env!("CARGO_BIN_EXE_smartfansctl"));
    command.arg("--socket").arg(socket);
    command
}

#[test]
fn status_reports_a_running_daemon() {
    let daemon = start_daemon();
    ctl(&daemon.socket)
        .arg("status")
        .assert()
        .success()
        .stdout(predicates::str::contains("cooled by front"));
}

#[test]
fn json_status_is_valid_json() {
    let daemon = start_daemon();
    let output = ctl(&daemon.socket)
        .args(["--json", "status"])
        .output()
        .expect("run smartfansctl");
    assert!(output.status.success());
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("valid JSON output");
    assert!(parsed["health"]["problems"].is_array());
}

#[test]
fn the_exit_code_says_whether_everything_works() {
    let daemon = start_daemon();
    ctl(&daemon.socket).arg("status").assert().code(0);
    // The sensor disappears.
    let hwmon = daemon.dir.path().join("hwmon");
    for chip in std::fs::read_dir(hwmon).expect("tree") {
        let input = chip.expect("entry").path().join("temp1_input");
        if input.exists() {
            std::fs::remove_file(input).expect("remove");
        }
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut codes = Vec::new();
    while codes.last() != Some(&Some(4)) {
        assert!(Instant::now() < deadline, "{codes:?}");
        std::thread::sleep(Duration::from_millis(200));
        let output = ctl(&daemon.socket).arg("status").output().expect("run");
        codes.push(output.status.code());
    }
    ctl(Path::new("/nonexistent"))
        .arg("status")
        .assert()
        .code(1);
}

/// Run `smartfansctl notify` for a while with this in place of `busctl`, which
/// is called with the arguments as they would go to the desktop.
fn notify(daemon: &Daemon, busctl: &str, seconds: &str) -> std::process::Output {
    let bin = daemon.dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let script = bin.join("busctl");
    std::fs::write(&script, format!("#!/bin/sh\n{busctl}\n")).expect("script");
    let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&script, executable).expect("chmod");
    let path = std::env::var("PATH").expect("PATH");
    Command::new("timeout")
        .args([seconds, env!("CARGO_BIN_EXE_smartfansctl"), "--socket"])
        .arg(&daemon.socket)
        .arg("notify")
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .expect("run smartfansctl")
}

#[test]
fn notify_fails_clearly_without_a_desktop() {
    let daemon = start_daemon();
    let output = notify(&daemon, "echo 'no such service' >&2; exit 1", "10");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    for part in ["no notification service", "no such service", "disable"] {
        assert!(error.contains(part), "{error}");
    }
}

#[test]
fn notify_shows_a_problem() {
    let daemon = start_daemon();
    let log = daemon.dir.path().join("calls");
    // A file that cannot be parsed is a problem, and not one for the fans.
    std::fs::write(daemon.dir.path().join("config.toml"), "nonsense").expect("write");
    let busctl = format!("echo \"$*\" >> {}; echo 'u 7'", log.display());
    notify(&daemon, &busctl, "8");
    let calls = std::fs::read_to_string(log).expect("calls");
    assert!(calls.contains("GetServerInformation"), "{calls}");
    assert!(calls.contains("configuration file was rejected"), "{calls}");
}

#[test]
fn config_get_returns_the_active_config() {
    let daemon = start_daemon();
    ctl(&daemon.socket)
        .args(["config", "get"])
        .assert()
        .success()
        .stdout(predicates::str::contains("fan_group"));
}

#[test]
fn reload_succeeds() {
    let daemon = start_daemon();
    ctl(&daemon.socket).arg("reload").assert().success();
}

#[test]
fn override_a_known_group_succeeds() {
    let daemon = start_daemon();
    ctl(&daemon.socket)
        .args(["override", "front", "55"])
        .assert()
        .success();
}

#[test]
fn override_an_unknown_group_fails() {
    let daemon = start_daemon();
    ctl(&daemon.socket)
        .args(["override", "ghost", "55"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("not found"));
}

#[test]
fn status_without_a_daemon_fails_clearly() {
    ctl(Path::new("/nonexistent/smartfans.sock"))
        .arg("status")
        .assert()
        .failure()
        .stderr(predicates::str::contains("daemon is not running"));
}

/// `smartfansd check-config` on a file.
fn check_config(config: &Path) -> assert_cmd::Command {
    let mut command = assert_cmd::Command::new(env!("CARGO_BIN_EXE_smartfansd"));
    command.arg("check-config").arg("--config").arg(config);
    command
}

#[test]
fn check_config_agrees_with_every_fixture() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config");
    let files = |kind| {
        std::fs::read_dir(fixtures.join(kind))
            .expect("fixtures")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "toml"))
    };
    for path in files("valid") {
        check_config(&path).assert().success();
    }
    for path in files("invalid") {
        let expected = std::fs::read_to_string(path.with_extension("expected_error"));
        check_config(&path)
            .assert()
            .code(1)
            .stderr(predicates::str::contains(
                expected.unwrap_or_default().trim().to_owned(),
            ));
    }
}

#[test]
fn check_config_compares_with_the_hardware() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hwmon = dir.path().join("hwmon");
    FakeSysfs::typical(&hwmon).expect("tree");
    let config = dir.path().join("config.toml");

    std::fs::write(&config, CONFIG).expect("write");
    check_config(&config)
        .args(["--hardware", "--hwmon-root"])
        .arg(&hwmon)
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "fans rise from 75°C, full at 90°C, limit 95°C",
        ));

    // This chip reports no critical temperature, so somebody has to say.
    std::fs::write(&config, CONFIG.replace(", limit_c = 95.0", "")).expect("write");
    check_config(&config)
        .args(["--hardware", "--hwmon-root"])
        .arg(&hwmon)
        .assert()
        .code(1)
        .stdout(predicates::str::contains("so set limit_c"));

    let wrong = CONFIG
        .replace("k10temp:Tctl", "k10temp:Nope")
        .replace("pwm = 1", "pwm = 9");
    std::fs::write(&config, wrong).expect("write");
    check_config(&config)
        .args(["--hardware", "--hwmon-root"])
        .arg(&hwmon)
        .assert()
        .code(1)
        .stdout(predicates::str::contains("no k10temp:Nope here"))
        .stdout(predicates::str::contains("nct6798 has no pwm9"));
}
