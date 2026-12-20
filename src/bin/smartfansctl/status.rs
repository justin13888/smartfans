//! `smartfansctl status`.

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

use std::fmt::Write as _;
use std::process::ExitCode;

use smartfans::client::{Level, Verdict};
use smartfans::health::HealthReport;
use smartfans::ipc::DaemonState;

/// Exit code for a verdict, so that scripts need not read the text. 1 and 2 mean
/// that the question could not be asked.
pub fn exit_code(verdict: &Verdict) -> ExitCode {
    ExitCode::from(match verdict.level {
        Level::Good | Level::Notice => 0,
        Level::Warning => 3,
        Level::Critical => 4,
    })
}

/// Render the human-readable `status` output.
pub fn render(state: &DaemonState, health: &HealthReport, verdict: &Verdict) -> String {
    let mut out = format!("{}: {}\n\n", verdict.headline, verdict.detail);
    let names = state.sensors.iter().map(|sensor| sensor.name.len());
    let names = names.chain(state.groups.iter().map(|group| group.id.0.len()));
    let width = names.max().unwrap_or(0);

    let _ = writeln!(out, "Temperatures");
    for sensor in &state.sensors {
        let value = sensor
            .value
            .map_or_else(|| "failed".to_owned(), |value| format!("{value:.1} °C"));
        let cooled_by = state.cooled_by(&sensor.name);
        let cooled_by: Vec<_> = cooled_by.iter().map(|group| group.id.0.as_str()).collect();
        let _ = writeln!(
            out,
            "  {:<width$}  {value:>8}  limit {:.0} °C, cooled by {}",
            sensor.name,
            sensor.limit,
            cooled_by.join(", "),
        );
    }
    let _ = writeln!(out, "\nFans");
    for group in &state.groups {
        let speed = match group.rpm {
            Some(rpm) => format!("{rpm} RPM"),
            None if group.has_tach => "no RPM".to_owned(),
            None => String::new(),
        };
        let _ = writeln!(
            out,
            "  {:<width$}  {:>6.0} %  {speed:>8}  {}",
            group.id.0,
            group.duty * 100.0,
            group.reason(),
        );
    }
    if !health.problems.is_empty() {
        let _ = writeln!(out, "\nWhat is wrong, and what to do");
    }
    for problem in &health.problems {
        let _ = writeln!(out, "  {}\n    {}", problem.message, problem.remedy);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartfans::client::judge;
    use smartfans::health::{Health, Severity};
    use smartfans::testkit::sample_state;

    #[test]
    fn status_shows_every_sensor_and_why_each_fan_runs() {
        let health = Health::default();
        health.raise("k", Severity::Warning, "A disk failed", "Replace it");
        let (state, health) = (sample_state(), health.report());
        let verdict = judge(&state, &health, std::time::Duration::ZERO);
        assert_eq!(
            render(&state, &health, &verdict),
            "\
PROBLEM: A disk failed

Temperatures
  cpu     81.5 °C  limit 95 °C, cooled by front, rear
  disk     failed  limit 83 °C, cooled by front

Fans
  front      50 %   900 RPM  rising to 63 % for cpu
  rear       25 %            pinned for 10 more min

What is wrong, and what to do
  A disk failed
    Replace it
"
        );
    }
}
