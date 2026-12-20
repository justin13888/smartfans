//! Prometheus metrics, published as a file for node_exporter's textfile
//! collector so that the daemon needs no network access.

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

use std::fmt::{Display, Write as _};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use crate::health::{HealthReport, Severity};
use crate::ipc::DaemonState;

use super::TelemetryError;

/// Render the daemon's state in the Prometheus text format.
#[must_use]
pub fn render(state: &DaemonState, health: &HealthReport) -> String {
    let mut page = Page::default();
    page.metric("build_info", "Version of the running daemon.")
        .sample(&[("version", crate::VERSION)], 1);
    page.metric(
        "last_tick_timestamp_seconds",
        "When the control loop last ran. Old means the daemon is not working.",
    )
    .sample(&[], seconds(state.at_ms));
    page.metric(
        "observing",
        "Whether the daemon leaves the fans to the firmware.",
    )
    .sample(&[], u8::from(state.observing));
    let level = match health.worst() {
        _ if health.full_speed().is_some() => 2,
        Some(Severity::Warning | Severity::Critical) => 1,
        _ => 0,
    };
    page.metric(
        "safety_level",
        "0 is normal, 1 a warning, 2 full speed until restarted.",
    )
    .sample(&[], level);
    let count = |severity| {
        let problems = health.problems.iter();
        problems.filter(|known| known.severity == severity).count()
    };
    page.metric("problems", "Things that are wrong now, by severity.")
        .sample(&[("severity", "notice")], count(Severity::Notice))
        .sample(&[("severity", "warning")], count(Severity::Warning))
        .sample(&[("severity", "critical")], count(Severity::Critical));
    if let Some(reload) = state.last_reload {
        page.metric(
            "config_last_reload_successful",
            "Whether the last reload was accepted.",
        )
        .sample(&[], u8::from(reload.accepted));
        page.metric(
            "config_last_reload_timestamp_seconds",
            "When a reload was last attempted.",
        )
        .sample(&[], seconds(reload.timestamp_ms));
    }

    let sensors = || state.sensors.iter();
    page.metric("sensor_temperature_celsius", "Last reading of a sensor.")
        .samples(
            "sensor",
            sensors().filter_map(|s| Some((&s.id.0, s.value?))),
        );
    page.metric(
        "sensor_limit_celsius",
        "Temperature that forces full speed until a restart.",
    )
    .samples("sensor", sensors().map(|s| (&s.id.0, s.limit)));
    page.metric(
        "sensor_last_read_timestamp_seconds",
        "When a sensor was last read.",
    )
    .samples(
        "sensor",
        sensors().filter_map(|s| Some((&s.id.0, seconds(s.read_at_ms?)))),
    );
    page.metric(
        "sensor_misses",
        "Consecutive failed reads of a sensor. Too many force full speed.",
    )
    .samples("sensor", sensors().map(|s| (&s.id.0, s.misses)));

    let groups = || state.groups.iter();
    page.metric(
        "group_duty_ratio",
        "Commanded duty of a fan group, from 0 to 1.",
    )
    .samples("group", groups().map(|g| (&g.id.0, g.duty)));
    page.metric(
        "group_fan_rpm",
        "Speed of a fan group, where it has a tachometer.",
    )
    .samples("group", groups().filter_map(|g| Some((&g.id.0, g.rpm?))));
    page.metric(
        "group_override_active",
        "Whether someone has pinned a fan group's duty.",
    )
    .samples(
        "group",
        groups().map(|g| (&g.id.0, u8::from(g.pinned.is_some()))),
    );
    page.0
}

/// Replace the file at `path`, so that a reader sees all of it or none.
///
/// # Errors
///
/// Returns [`TelemetryError::Io`] if the directory is not writable.
pub fn publish(path: &Path, metrics: &str) -> Result<(), TelemetryError> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(".tmp");
    let partial = PathBuf::from(partial);
    fs::write(&partial, metrics)
        // The unit's umask would hide it from node_exporter.
        .and_then(|()| fs::set_permissions(&partial, Permissions::from_mode(0o644)))
        .and_then(|()| fs::rename(&partial, path))
        .map_err(|source| TelemetryError::Io {
            path: path.to_path_buf(),
            source,
        })
}

/// Text being assembled.
#[derive(Default)]
struct Page(String);

/// One metric, ready to take samples.
struct Metric<'a> {
    /// Where to write them.
    page: &'a mut Page,
    /// Full name.
    name: String,
}

impl Page {
    /// Start a gauge.
    fn metric(&mut self, name: &str, help: &str) -> Metric<'_> {
        let name = format!("smartfans_{name}");
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} gauge");
        Metric { page: self, name }
    }
}

impl Metric<'_> {
    /// Add one sample.
    fn sample(&mut self, labels: &[(&str, &str)], value: impl Display) -> &mut Self {
        let labels: Vec<String> = labels
            .iter()
            .map(|(key, value)| format!("{key}=\"{}\"", escape(value)))
            .collect();
        let labels = if labels.is_empty() {
            String::new()
        } else {
            format!("{{{}}}", labels.join(","))
        };
        let _ = writeln!(self.page.0, "{}{labels} {value}", self.name);
        self
    }

    /// Add a sample for each thing, told apart by one label.
    fn samples<'a, V: Display>(
        &mut self,
        label: &str,
        samples: impl IntoIterator<Item = (&'a String, V)>,
    ) {
        for (id, value) in samples {
            self.sample(&[(label, id.as_str())], value);
        }
    }
}

/// Milliseconds as Prometheus's seconds.
fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1_000, ms % 1_000)
}

/// Escape a label value.
fn escape(value: &str) -> String {
    value
        .replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('\n', r"\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Health;
    use crate::testkit::sample_state;

    #[test]
    fn renders_the_expected_page() {
        let golden = include_str!("../../tests/fixtures/metrics.prom");
        let health = Health::default();
        health.raise("fault:stalled", Severity::Warning, "stalled", "look");
        let page = render(&sample_state(), &health.report()).replace(crate::VERSION, "VERSION");
        assert_eq!(page, golden, "{page}");
    }

    #[test]
    fn publishing_replaces_the_file_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("smartfans.prom");
        publish(&path, "old").expect("publish");
        publish(&path, "new").expect("publish");
        assert_eq!(fs::read_to_string(&path).expect("read"), "new");
        let mode = fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 1);
        assert!(publish(&dir.path().join("missing/x.prom"), "").is_err());
    }
}
