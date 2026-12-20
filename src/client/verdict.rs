//! [`judge`] — the only place that decides whether everything works.

use std::time::Duration;

use crate::health::{HealthReport, Severity};
use crate::ipc::DaemonState;

/// How much attention something needs, least first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Everything works.
    Good,
    /// Everything works, but not as one may expect.
    Notice,
    /// Something does not work.
    Warning,
    /// The fans may not follow the heat.
    Critical,
}

/// How things are, for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// How much attention it needs.
    pub level: Level,
    /// The answer in a few words.
    pub headline: String,
    /// What it is about.
    pub detail: String,
    /// What to do, if anything.
    pub remedy: Option<String>,
    /// How many other problems there are.
    pub more: usize,
}

impl Verdict {
    /// A verdict about one thing.
    fn new(level: Level, headline: &str, detail: String, remedy: &str) -> Self {
        Self {
            level,
            headline: headline.to_owned(),
            detail,
            remedy: (!remedy.is_empty()).then(|| remedy.to_owned()),
            more: 0,
        }
    }

    /// There was no answer yet.
    pub(super) fn connecting() -> Self {
        let detail = "Waiting for smartfansd".to_owned();
        Self::new(Level::Warning, "CONNECTING", detail, "")
    }

    /// There is no connection.
    pub(super) fn lost(reason: &str, since: Duration) -> Self {
        Self::new(
            Level::Critical,
            "NOT CONNECTED",
            format!("{reason} (for {} s)", since.as_secs()),
            "See what happened: systemctl status smartfansd",
        )
    }
}

/// Age at which a state no longer says what is happening.
pub(super) fn stale_after(state: &DaemonState) -> Duration {
    Duration::from_millis(state.interval_ms * 3) + Duration::from_secs(1)
}

/// Judge a state of a given age.
///
/// Everything that can be wrong is checked before anything is called good, so
/// that what nobody thought of does not pass for success.
#[must_use]
pub fn judge(state: &DaemonState, health: &HealthReport, age: Duration) -> Verdict {
    let serious: Vec<_> = health
        .problems
        .iter()
        .filter(|problem| problem.severity > Severity::Notice)
        .collect();
    if let Some(worst) = health.full_speed().or(serious.first().copied()) {
        let (level, headline) = match worst.severity {
            _ if health.full_speed().is_some() && state.observing => {
                (Level::Critical, "WOULD BE AT FULL SPEED")
            }
            _ if health.full_speed().is_some() => (Level::Critical, "FULL SPEED"),
            Severity::Critical => (Level::Critical, "FAILING"),
            _ => (Level::Warning, "PROBLEM"),
        };
        let mut verdict = Verdict::new(level, headline, worst.message.clone(), &worst.remedy);
        verdict.more = serious.len() - 1;
        return verdict;
    }
    if state.tick == 0 {
        let detail = "smartfansd has not read the sensors yet".to_owned();
        return Verdict::new(Level::Warning, "STARTING", detail, "");
    }
    if age >= stale_after(state) {
        return Verdict::new(
            Level::Critical,
            "STUCK",
            format!("The fans were last adjusted {} s ago", age.as_secs()),
            "A driver probably hangs: look for errors in journalctl -k",
        );
    }
    if let Some(sensor) = state.sensors.iter().find(|sensor| sensor.value.is_none()) {
        return Verdict::new(
            Level::Warning,
            "PROBLEM",
            format!(
                "{} cannot be read ({} times so far)",
                sensor.name, sensor.misses
            ),
            "If it keeps failing, every fan goes to full speed",
        );
    }
    if let Some(group) = state.groups.iter().find(|group| group.is_stopped()) {
        let speed = group.rpm.map_or("has no readable speed", |_| "reads 0 RPM");
        return Verdict::new(
            Level::Warning,
            "PROBLEM",
            format!("{} {speed} at {:.0} %", group.id, group.duty * 100.0),
            "Check the fan and its cable",
        );
    }
    if state.sensors.is_empty() || state.groups.is_empty() {
        let detail = "Nothing is being controlled".to_owned();
        return Verdict::new(Level::Warning, "PROBLEM", detail, "Check the configuration");
    }

    let groups = match state.groups.len() {
        1 => "1 fan group".to_owned(),
        count => format!("{count} fan groups"),
    };
    let closest = state
        .sensors
        .iter()
        .filter_map(|sensor| Some((sensor.headroom()?, &sensor.name)))
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let closest = closest.map_or_else(String::new, |(headroom, name)| {
        format!(" · closest to its limit: {name} ({headroom:.0} °C)")
    });
    if state.observing {
        let detail = format!("The firmware runs the fans; {groups} simulated{closest}");
        return Verdict::new(Level::Notice, "ONLY OBSERVING", detail, "");
    }
    let detail = format!("{groups} under control{closest}");
    // Notices are the daemon's to raise; here they only temper the good news.
    match health.problems.first() {
        Some(notice) => Verdict {
            more: health.problems.len() - 1,
            ..Verdict::new(
                Level::Notice,
                "WORKING",
                notice.message.clone(),
                &notice.remedy,
            )
        },
        None => match state.groups.iter().find(|group| group.pinned.is_some()) {
            Some(pinned) => {
                let detail = format!("{} is {}", pinned.id, pinned.reason());
                Verdict::new(Level::Notice, "WORKING", detail, "")
            }
            None => Verdict::new(Level::Good, "ALL GOOD", detail, ""),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::{FULL_SPEED, Health};
    use crate::testkit::sample_state;

    /// A state with nothing to complain about.
    fn good() -> DaemonState {
        let mut state = sample_state();
        state.groups[1].pinned = None;
        state.sensors[1].value = Some(40.0);
        state
    }

    fn level(state: &DaemonState, age_secs: u64) -> Level {
        let age = Duration::from_secs(age_secs);
        judge(state, &HealthReport::default(), age).level
    }

    #[test]
    fn only_a_fresh_and_complete_state_is_good() {
        let verdict = judge(&good(), &HealthReport::default(), Duration::ZERO);
        assert_eq!(verdict.level, Level::Good);
        let expected = "2 fan groups under control · closest to its limit: cpu (14 °C)";
        assert_eq!(verdict.detail, expected);

        assert_eq!(level(&good(), 4), Level::Critical, "stale");
        assert_eq!(level(&DaemonState::default(), 0), Level::Warning, "no tick");
        let mut state = good();
        state.sensors[0].value = None;
        assert_eq!(level(&state, 0), Level::Warning, "blind");
        let mut state = good();
        state.groups[0].rpm = Some(0);
        assert_eq!(level(&state, 0), Level::Warning, "a fan stands still");
        state.groups[0].rpm = None;
        assert_eq!(level(&state, 0), Level::Warning, "a fan nobody can see");
        let mut state = good();
        state.groups.clear();
        assert_eq!(level(&state, 0), Level::Warning, "no fans");
        let mut state = good();
        state.observing = true;
        assert_eq!(level(&state, 0), Level::Notice);
        assert_eq!(level(&sample_state(), 0), Level::Warning);
    }

    #[test]
    fn full_speed_comes_before_everything_else() {
        let health = Health::default();
        health.raise("z", Severity::Critical, "a sensor is lost", "");
        health.raise(FULL_SPEED, Severity::Critical, "too hot", "restart");
        let verdict = judge(&good(), &health.report(), Duration::from_secs(99));
        assert_eq!(verdict.headline, "FULL SPEED");
        assert_eq!((verdict.detail.as_str(), verdict.more), ("too hot", 1));
        assert_eq!(verdict.remedy.as_deref(), Some("restart"));
    }
}
