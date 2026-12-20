//! Saves finished minutes, on a thread of its own because disks can hang.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

use crate::health::{Health, Severity};

use super::{DAY, GroupCalibration, Minute};

/// Minutes that may wait for a slow disk.
const QUEUE: usize = 16;
/// Name of the file with calibrations.
const CALIBRATIONS: &str = "calibration.json";
/// Key of the problem raised here.
const PROBLEM: &str = "tuning-log";
/// Calibrations by group.
type Calibrations = BTreeMap<String, GroupCalibration>;
/// What to do about it.
const REMEDY: &str = "Check that the disk is not full and /var/lib/smartfans is writable";

/// Something to save.
enum Job {
    /// Another line for the log of minutes.
    Minute(String),
    /// The new content of the file with calibrations.
    Calibrations(String),
}

/// Where minutes are saved, one line of JSON each, and calibrations next to it.
#[derive(Debug)]
pub(super) struct Log {
    /// The thread's inbox.
    sender: SyncSender<Job>,
    /// Where failures are reported.
    health: Health,
}

impl Log {
    /// Open the log and return what it holds.
    pub(super) fn open(path: PathBuf, health: Health) -> (Self, VecDeque<Minute>, Calibrations) {
        let unreadable = |error: io::Error| {
            let text = format!("What tuning measured earlier cannot be read: {error}");
            health.raise(PROBLEM, Severity::Warning, text, REMEDY);
        };
        let minutes = load(&path).unwrap_or_else(|error| {
            unreadable(error);
            VecDeque::new()
        });
        let calibrations = load_calibrations(&path).unwrap_or_else(|error| {
            unreadable(error);
            Calibrations::new()
        });
        let (sender, inbox) = sync_channel(QUEUE);
        let reporter = health.clone();
        let spawned = std::thread::Builder::new()
            .name("tuning-log".to_owned())
            .spawn(move || write(&path, &inbox, &reporter));
        if let Err(error) = spawned {
            let text = format!("Tuning signals are not being saved: {error}");
            health.raise(PROBLEM, Severity::Warning, text, REMEDY);
        }
        (Self { sender, health }, minutes, calibrations)
    }

    /// Save a minute. Never waits.
    pub(super) fn save(&mut self, minute: &Minute) {
        self.send(serde_json::to_string(minute).map(Job::Minute));
    }

    /// Save every calibration. Never waits.
    pub(super) fn save_calibrations(&mut self, calibrations: &Calibrations) {
        self.send(serde_json::to_string(calibrations).map(Job::Calibrations));
    }

    /// Hand something to the thread.
    fn send(&self, job: serde_json::Result<Job>) {
        let queued = job.map_err(|error| error.to_string()).and_then(|job| {
            let sent = self.sender.try_send(job);
            sent.map_err(|_| "the disk does not keep up".to_owned())
        });
        if let Err(error) = queued {
            let text = format!("Tuning signals are not being saved: {error}");
            self.health.raise(PROBLEM, Severity::Warning, text, REMEDY);
        }
    }
}

/// Read the last day of minutes. A line cut short by a crash is skipped.
fn load(path: &Path) -> io::Result<VecDeque<Minute>> {
    let text = match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        text => text?,
    };
    let lines: Vec<_> = text.lines().collect();
    let recent = &lines[lines.len().saturating_sub(DAY)..];
    let minutes = recent
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok());
    Ok(minutes.collect())
}

/// Read the calibrations that belong to the log at `path`.
fn load_calibrations(path: &Path) -> io::Result<Calibrations> {
    match fs::read_to_string(path.with_file_name(CALIBRATIONS)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Calibrations::new()),
        text => Ok(serde_json::from_str(&text?)?),
    }
}

/// Save things until the tuner is gone.
fn write(path: &Path, inbox: &Receiver<Job>, health: &Health) {
    // This also ends a line that a crash cut short. If there is no log yet, or
    // it cannot be read, the first write decides how it goes.
    let mut lines = trim(path).unwrap_or(0);
    for job in inbox {
        let saved = match job {
            Job::Minute(line) => append(path, &line).and_then(|()| {
                lines += 1;
                if lines > 2 * DAY {
                    lines = trim(path)?;
                }
                Ok(())
            }),
            Job::Calibrations(text) => replace(&path.with_file_name(CALIBRATIONS), &text),
        };
        health.check(
            PROBLEM,
            &saved,
            "Tuning signals are not being saved",
            REMEDY,
        );
    }
}

/// Append one line.
fn append(path: &Path, line: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(format!("{line}\n").as_bytes())
}

/// Drop all but the last day, returning how many lines are left.
fn trim(path: &Path) -> io::Result<usize> {
    let text = fs::read_to_string(path)?;
    let lines: Vec<_> = text.lines().collect();
    let recent = &lines[lines.len().saturating_sub(DAY)..];
    if !recent.is_empty() {
        replace(path, &(recent.join("\n") + "\n"))?;
    }
    Ok(recent.len())
}

/// Replace a file, so that a crash leaves the old one or the new one.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    let partial = path.with_extension("tmp");
    fs::write(&partial, text)?;
    fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Wait for the writer to get somewhere.
    fn eventually(what: &str, reached: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reached() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn minutes_survive_a_restart_and_a_torn_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state/tuning.jsonl");
        let (mut log, before, _) = Log::open(path.clone(), Health::default());
        assert!(before.is_empty());
        for at_ms in [1, 2] {
            log.save(&Minute {
                at_ms,
                ..Minute::default()
            });
        }
        eventually("two lines", || {
            load(&path).is_ok_and(|found| found.len() == 2)
        });
        append(&path, "{\"at_ms\":3,\"gro").expect("tear");
        let (_log, after, _) = Log::open(path, Health::default());
        assert_eq!(after.iter().map(|m| m.at_ms).collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn it_does_not_grow_for_ever() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tuning.jsonl");
        fs::write(&path, "{}\n".repeat(DAY * 3)).expect("write");
        assert_eq!(trim(&path).expect("trim"), DAY);
        assert_eq!(
            fs::read_to_string(&path).expect("read").lines().count(),
            DAY
        );
    }

    #[test]
    fn a_disk_that_cannot_be_written_is_reported() {
        let health = Health::default();
        let (mut log, _, _) = Log::open(PathBuf::from("/proc/nope/tuning.jsonl"), health.clone());
        log.save(&Minute::default());
        eventually("a problem", || !health.report().problems.is_empty());
    }
}
