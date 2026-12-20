//! What is wrong, since when, and what to do about it.
//!
//! Anything that goes wrong is raised here under a key and cleared under the
//! same key. That one call writes the journal, saves the event, updates
//! `systemctl status` and reaches every client, so that no part of the daemon
//! can fail where nobody sees it.

mod recorder;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::actuator::ActuatorError;
use crate::types::unix_millis_now;

use recorder::Recorder;

/// Key of the problem raised while full speed is latched.
pub const FULL_SPEED: &str = "full-speed";
/// Events kept for clients.
const RECENT_EVENTS: usize = 200;

/// How much something matters, least first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Worth knowing. Nothing is wrong.
    Notice,
    /// Something does not work, but the fans still follow the heat.
    Warning,
    /// Fan control cannot be relied on.
    Critical,
}

/// Something that is wrong right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// Identifies it for as long as it lasts, e.g. `sensor-lost:k10temp:Tctl`.
    pub key: String,
    /// How much it matters.
    pub severity: Severity,
    /// What is wrong.
    pub message: String,
    /// What to do about it.
    pub remedy: String,
    /// Since when, in Unix-epoch milliseconds.
    pub since_ms: u64,
}

/// Something that happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Counts up, across restarts too while the log is kept.
    pub seq: u64,
    /// When, in Unix-epoch milliseconds.
    pub at_ms: u64,
    /// How much it matters.
    pub severity: Severity,
    /// What happened.
    pub message: String,
}

/// Everything known about the daemon's health.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    /// What is wrong now, most serious first, then oldest first.
    pub problems: Vec<Problem>,
    /// What happened lately, oldest first.
    pub events: VecDeque<Event>,
}

impl HealthReport {
    /// The most serious problem's severity, if there is a problem.
    #[must_use]
    pub fn worst(&self) -> Option<Severity> {
        self.problems.first().map(|problem| problem.severity)
    }

    /// Whether anything needs attention. Notices do not.
    #[must_use]
    pub fn is_good(&self) -> bool {
        self.worst() <= Some(Severity::Notice)
    }

    /// The problem that forced full speed until a restart, if one did.
    #[must_use]
    pub fn full_speed(&self) -> Option<&Problem> {
        self.problems.iter().find(|known| known.key == FULL_SPEED)
    }

    /// One line on how things are.
    #[must_use]
    pub fn summary(&self) -> String {
        let serious = self
            .problems
            .iter()
            .filter(|problem| problem.severity > Severity::Notice);
        match (serious.clone().next(), serious.count()) {
            (None, _) => "Everything works".to_owned(),
            (Some(worst), 1) => worst.message.clone(),
            (Some(worst), count) => format!("{} (and {} more)", worst.message, count - 1),
        }
    }
}

/// Where problems are raised. Cheap to clone; every clone is the same registry.
///
/// Nothing here waits for a disk, so the control loop and the safety monitor
/// can both use it.
#[derive(Debug, Clone)]
pub struct Health(Arc<Inner>);

/// What the clones share.
#[derive(Debug)]
struct Inner {
    /// The current report, and the next event's number.
    state: Mutex<(HealthReport, u64)>,
    /// Tells clients about changes.
    published: watch::Sender<Arc<HealthReport>>,
    /// Saves events and updates systemd, if this daemon should.
    recorder: Option<Recorder>,
}

impl Default for Health {
    fn default() -> Self {
        Self::with(HealthReport::default(), None)
    }
}

impl Health {
    /// A registry that continues the event log at `path` and keeps systemd's
    /// status line current. If that does not work, it says so and goes on.
    #[must_use]
    pub fn open(path: PathBuf) -> Self {
        let (events, trouble) = match recorder::load(&path, RECENT_EVENTS) {
            Ok(events) => (events, None),
            Err(error) => (VecDeque::new(), Some(error)),
        };
        let report = HealthReport {
            problems: Vec::new(),
            events,
        };
        let (recorder, jobs) = Recorder::new();
        let health = Self::with(report, Some(recorder));
        let spawned = recorder::spawn(path.clone(), jobs, Arc::downgrade(&health.0));
        if let Some(error) = trouble.or(spawned.err()) {
            health.raise_event_log(&path, &error);
        }
        health
    }

    /// A registry that starts from `report`.
    fn with(report: HealthReport, recorder: Option<Recorder>) -> Self {
        let next = report.events.back().map_or(0, |event| event.seq + 1);
        let published = watch::Sender::new(Arc::new(report.clone()));
        Self(Arc::new(Inner {
            state: Mutex::new((report, next)),
            published,
            recorder,
        }))
    }

    /// Say that something is wrong until it is [cleared](Self::clear). Raising
    /// it again only updates the details.
    pub fn raise(
        &self,
        key: impl Into<String>,
        severity: Severity,
        message: impl Into<String>,
        remedy: impl Into<String>,
    ) {
        let (key, message, remedy) = (key.into(), message.into(), remedy.into());
        let mut state = self.lock();
        let known = state.0.problems.iter_mut().find(|known| known.key == key);
        if let Some(known) = known {
            if known.message == message && known.severity == severity && known.remedy == remedy {
                return;
            }
            let escalated = severity > known.severity;
            known.severity = severity;
            known.message.clone_from(&message);
            known.remedy = remedy;
            if escalated {
                self.add_event(&mut state, severity, message);
            }
        } else {
            state.0.problems.push(Problem {
                key,
                severity,
                message: message.clone(),
                remedy,
                since_ms: unix_millis_now(),
            });
            self.add_event(&mut state, severity, message);
        }
        self.publish(&mut state);
    }

    /// Say that a problem is over. Does nothing if it was not raised.
    pub fn clear(&self, key: &str) {
        let mut state = self.lock();
        let Some(index) = state.0.problems.iter().position(|known| known.key == key) else {
            return;
        };
        let problem = state.0.problems.remove(index);
        let message = format!("Over: {}", problem.message);
        self.add_event(&mut state, Severity::Notice, message);
        self.publish(&mut state);
    }

    /// Clear every problem whose key starts with `prefix`, except `keep`.
    pub fn clear_others(&self, prefix: &str, keep: &[String]) {
        let stale: Vec<_> = self
            .lock()
            .0
            .problems
            .iter()
            .filter(|known| known.key.starts_with(prefix) && !keep.contains(&known.key))
            .map(|known| known.key.clone())
            .collect();
        for key in stale {
            self.clear(&key);
        }
    }

    /// Raise or clear a problem according to how something went.
    pub fn check<E: std::fmt::Display>(
        &self,
        key: &str,
        outcome: &Result<(), E>,
        what: &str,
        remedy: &str,
    ) {
        match outcome {
            Ok(()) => self.clear(key),
            Err(error) => self.raise(key, Severity::Warning, format!("{what}: {error}"), remedy),
        }
    }

    /// Report whether the fans could be forced to full speed. If not, they may
    /// be slow while nothing controls them, which is as bad as it gets.
    pub fn check_full_speed(&self, outcome: &Result<(), ActuatorError>) {
        match outcome {
            Ok(()) => self.clear("full-speed-failed"),
            Err(error) => self.raise(
                "full-speed-failed",
                Severity::Critical,
                format!("The fans could not be forced to full speed: {error}"),
                "Shut the machine down, or set the fans to full speed in the BIOS",
            ),
        }
    }

    /// Note something that happened and is not an ongoing problem.
    pub fn note(&self, severity: Severity, message: impl Into<String>) {
        let mut state = self.lock();
        self.add_event(&mut state, severity, message.into());
        self.publish(&mut state);
    }

    /// Wait briefly until the events so far are saved, before exiting.
    pub fn flush(&self) {
        if let Some(recorder) = &self.0.recorder {
            recorder.flush();
        }
    }

    /// The current report.
    #[must_use]
    pub fn report(&self) -> Arc<HealthReport> {
        self.0.published.borrow().clone()
    }

    /// Follow the report.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Arc<HealthReport>> {
        self.0.published.subscribe()
    }

    /// Lock the state, which is valid even if a holder panicked.
    fn lock(&self) -> MutexGuard<'_, (HealthReport, u64)> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Log, save and remember an event.
    fn add_event(&self, state: &mut (HealthReport, u64), severity: Severity, message: String) {
        // The reason belongs in the text: `journalctl` does not print fields.
        match severity {
            Severity::Notice => tracing::info!("{message}"),
            Severity::Warning => tracing::warn!("{message}"),
            Severity::Critical => tracing::error!("{message}"),
        }
        let (report, next) = state;
        let event = Event {
            seq: *next,
            at_ms: unix_millis_now(),
            severity,
            message,
        };
        *next += 1;
        if let Some(recorder) = &self.0.recorder {
            recorder.save(event.clone());
        }
        report.events.push_back(event);
        if report.events.len() > RECENT_EVENTS {
            report.events.pop_front();
        }
    }

    /// Show the state to everyone.
    fn publish(&self, state: &mut (HealthReport, u64)) {
        let report = &mut state.0;
        report
            .problems
            .sort_by_key(|problem| (std::cmp::Reverse(problem.severity), problem.since_ms));
        if let Some(recorder) = &self.0.recorder {
            recorder.show(report.summary());
        }
        self.0.published.send_replace(Arc::new(report.clone()));
    }

    /// Say that events are not being saved.
    fn raise_event_log(&self, path: &std::path::Path, error: &std::io::Error) {
        self.raise(
            recorder::PROBLEM,
            Severity::Warning,
            format!("Events are not being saved to {}: {error}", path.display()),
            "Check that the disk is not full and the directory is writable",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(health: &Health) -> Vec<String> {
        let report = health.report();
        report.events.iter().map(|e| e.message.clone()).collect()
    }

    #[test]
    fn a_problem_is_one_event_when_it_starts_and_one_when_it_ends() {
        let health = Health::default();
        for misses in 5..9 {
            let message = format!("cpu failed {misses} reads");
            health.raise("sensor:cpu", Severity::Warning, message, "Look");
        }
        let problems = health.report().problems.clone();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].message, "cpu failed 8 reads");
        assert!(!health.report().is_good());

        health.clear("sensor:cpu");
        health.clear("sensor:cpu");
        assert!(health.report().is_good());
        assert_eq!(
            messages(&health),
            ["cpu failed 5 reads", "Over: cpu failed 8 reads"],
        );
    }

    #[test]
    fn the_worst_problem_comes_first_and_notices_are_fine() {
        let health = Health::default();
        health.raise("a", Severity::Notice, "a notice", "");
        assert!(health.report().is_good());
        assert_eq!(health.report().summary(), "Everything works");
        health.raise("b", Severity::Warning, "a warning", "");
        health.raise("c", Severity::Critical, "a failure", "");
        assert_eq!(health.report().worst(), Some(Severity::Critical));
        assert_eq!(health.report().summary(), "a failure (and 1 more)");
    }

    #[test]
    fn events_survive_a_restart_and_keep_counting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state/events.jsonl");
        let first = Health::open(path.clone());
        first.note(Severity::Notice, "started");
        first.note(Severity::Warning, "trouble");
        first.flush();
        drop(first);
        let second = Health::open(path);
        second.note(Severity::Notice, "started again");
        assert_eq!(messages(&second), ["started", "trouble", "started again"]);
        let report = second.report();
        assert!(report.events.iter().map(|event| event.seq).eq(0..3));
    }

    #[test]
    fn an_event_log_that_cannot_be_written_is_itself_a_problem() {
        let health = Health::open("/proc/nowhere/events.jsonl".into());
        health.note(Severity::Notice, "started");
        health.flush();
        assert!(health.report().summary().contains("not being saved"));
        assert!(messages(&health).contains(&"started".to_owned()));
    }
}
