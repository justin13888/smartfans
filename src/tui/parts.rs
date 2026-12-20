//! [`parts`] — everything that has to work, one by one.

use std::time::{Duration, Instant};

use crate::client::{Level, View};
use crate::health::{FULL_SPEED, Problem, Severity};
use crate::ipc::GroupState;

/// Something that has to work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part {
    /// What it is called.
    pub name: &'static str,
    /// How it is doing. `None` if nobody can know.
    pub level: Option<Level>,
    /// The same in a few words.
    pub text: String,
}

/// Check everything.
pub(super) fn parts(view: &View, now: Instant) -> Vec<Part> {
    let names = ["loop", "sensors", "fans", "safety", "config", "logging"];
    let Some(state) = view.state.as_ref().filter(|_| view.lost.is_none()) else {
        return names
            .map(|name| Part {
                name,
                level: None,
                text: "unknown".to_owned(),
            })
            .into();
    };
    let problems = &view.health.problems;
    // Every problem belongs to exactly one part, and to the loop if nobody else
    // claims it, so that none is left out.
    let owner = |problem: &Problem| {
        let key = problem.key.as_str();
        let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| key.starts_with(prefix));
        if starts(&[FULL_SPEED, "fault:hard-limit"]) {
            "safety"
        } else if starts(&["fault:sensor-lost"]) {
            "sensors"
        } else if starts(&["fault:control", "fault:tach", "fault:unres", "fault:stall"])
            || starts(&["channel:", "absent-channels"])
        {
            "fans"
        } else if starts(&["config-"]) {
            "config"
        } else if starts(&["telemetry-", "tuning-log", "health-log"]) {
            "logging"
        } else {
            "loop"
        }
    };
    let working = |name: &'static str| -> String {
        match name {
            "loop" => format!(
                "every {}",
                seconds(Duration::from_millis(state.interval_ms))
            ),
            "sensors" => {
                let read = state.sensors.iter().filter(|s| s.value.is_some()).count();
                format!("{read}/{}", state.sensors.len())
            }
            "fans" => {
                let groups = state.groups.iter();
                let real = groups.clone().filter(|group| !group.simulated).count();
                let turning = groups.filter(|g| !g.simulated && !g.is_stopped()).count();
                match real {
                    0 => "simulated".to_owned(),
                    _ => format!("{turning}/{}", state.groups.len()),
                }
            }
            "safety" if state.observing => "would act".to_owned(),
            "safety" => "armed".to_owned(),
            "config" if state.config_in_file => "= file".to_owned(),
            "config" => "not saved".to_owned(),
            _ => "ok".to_owned(),
        }
    };
    names
        .map(|name| {
            let worst = problems
                .iter()
                .filter(|problem| owner(problem) == name)
                .map(|problem| level_of(problem.severity))
                .max();
            let own = match name {
                "loop" if !view.is_live(now) => Level::Critical,
                "sensors" if state.sensors.iter().any(|sensor| sensor.value.is_none()) => {
                    Level::Warning
                }
                "fans" if state.groups.iter().any(GroupState::is_stopped) => Level::Warning,
                "fans" | "safety" if state.observing => Level::Notice,
                "config" if !state.config_in_file => Level::Notice,
                _ => Level::Good,
            };
            let text = if name == "loop" && !view.is_live(now) {
                format!("silent for {}", seconds(view.age(now)))
            } else {
                working(name)
            };
            Part {
                name,
                level: Some(worst.map_or(own, |worst| worst.max(own))),
                text,
            }
        })
        .into()
}

/// How much attention a problem needs.
pub(super) fn level_of(severity: Severity) -> Level {
    match severity {
        Severity::Notice => Level::Notice,
        Severity::Warning => Level::Warning,
        Severity::Critical => Level::Critical,
    }
}

/// A duration in a few characters.
pub(super) fn seconds(duration: Duration) -> String {
    let secs = duration.as_secs_f32();
    match secs {
        ..10.0 => format!("{secs:.1} s"),
        ..120.0 => format!("{secs:.0} s"),
        ..7_200.0 => format!("{:.0} min", secs / 60.0),
        ..172_800.0 => format!("{:.0} h", secs / 3_600.0),
        _ => format!("{:.0} days", secs / 86_400.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::News;
    use crate::health::Health;
    use crate::ipc::Update;
    use crate::testkit::sample_state;
    use crate::types::unix_millis_now;

    /// A view of a daemon on which everything works.
    fn good() -> View {
        let mut state = sample_state();
        state.at_ms = unix_millis_now();
        state.groups[1].pinned = None;
        state.sensors[1].value = Some(40.0);
        let state = Box::new(state);
        let mut view = View::default();
        let tick = News::Update(Box::new(Update::Tick { state }));
        view.apply(tick, Instant::now());
        view
    }

    /// The worst part.
    fn worst(view: &View) -> Option<Level> {
        let parts = parts(view, Instant::now());
        parts.iter().map(|part| part.level).max().flatten()
    }

    #[test]
    fn the_parts_agree_with_the_verdict() {
        let mut view = good();
        assert_eq!(worst(&view), Some(Level::Good));
        assert_eq!(view.verdict(Instant::now()).level, Level::Good);
        for key in ["fault:stalled:x", "config-rejected", "nobody knows this"] {
            let health = Health::default();
            health.raise(key, Severity::Critical, "broken", "fix it");
            view.health = (*health.report()).clone();
            assert_eq!(worst(&view), Some(Level::Critical), "{key}");
        }
        view.lost = Some(("gone".to_owned(), Instant::now()));
        assert_eq!(worst(&view), None, "nobody can know");
    }
}
