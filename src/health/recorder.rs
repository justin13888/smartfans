//! Saves events and updates systemd from a thread of its own.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Weak;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::Duration;

use super::{Event, Health, Inner};

/// Key of the problem raised when events cannot be saved.
pub(super) const PROBLEM: &str = "event-log";
/// Jobs that may wait for a slow disk.
const QUEUE: usize = 256;
/// How long an exit may be held up to save events.
const FLUSH_PATIENCE: Duration = Duration::from_secs(1);
/// Size past which the log is cut down to its recent half.
const MAX_BYTES: u64 = 1024 * 1024;

/// Something to do away from the caller's thread.
pub(super) enum Job {
    /// Append an event to the log.
    Save(Event),
    /// Show this on systemd's status line.
    Show(String),
    /// Answer once everything before this is done.
    Flush(SyncSender<()>),
}

/// The callers' end.
#[derive(Debug)]
pub(super) struct Recorder(SyncSender<Job>);

impl Recorder {
    /// A recorder, and the work that [`spawn`] is to do.
    pub fn new() -> (Self, Receiver<Job>) {
        let (sender, receiver) = sync_channel(QUEUE);
        (Self(sender), receiver)
    }

    /// Save an event soon.
    pub fn save(&self, event: Event) {
        self.send(Job::Save(event));
    }

    /// Update the status line soon.
    pub fn show(&self, status: String) {
        self.send(Job::Show(status));
    }

    /// Wait for the work so far, but not for long.
    pub fn flush(&self) {
        let (done, wait) = sync_channel(1);
        self.send(Job::Flush(done));
        if wait.recv_timeout(FLUSH_PATIENCE).is_err() {
            tracing::error!("the last events may not have been saved");
        }
    }

    /// Hand over a job without waiting.
    fn send(&self, job: Job) {
        match self.0.try_send(job) {
            Ok(()) => {}
            // Not raised as a problem: that would need this very queue.
            Err(TrySendError::Full(_)) => {
                tracing::error!("the disk is too slow to save events; one was dropped");
            }
            Err(TrySendError::Disconnected(_)) => {
                tracing::error!("events are no longer being saved");
            }
        }
    }
}

/// Read the last `keep` events. A log that does not exist has none.
pub(super) fn load(path: &Path, keep: usize) -> io::Result<VecDeque<Event>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(error) => return Err(error),
    };
    let mut events = VecDeque::new();
    for line in BufReader::new(file).lines() {
        // A power cut can leave half a line.
        if let Ok(event) = serde_json::from_str(&line?) {
            events.push_back(event);
            if events.len() > keep {
                events.pop_front();
            }
        }
    }
    Ok(events)
}

/// Start the thread. It ends when the registry is gone.
pub(super) fn spawn(path: PathBuf, jobs: Receiver<Job>, health: Weak<Inner>) -> io::Result<()> {
    let run = move || {
        for job in jobs {
            match job {
                // Whoever asked may have stopped waiting.
                Job::Flush(done) => drop(done.try_send(())),
                Job::Show(status) => crate::daemon::sysnotify::status(&status),
                Job::Save(event) => {
                    let outcome = append(&path, &event);
                    let Some(health) = health.upgrade().map(Health) else {
                        continue;
                    };
                    match outcome {
                        Ok(()) => health.clear(PROBLEM),
                        Err(error) => health.raise_event_log(&path, &error),
                    }
                }
            }
        }
    };
    std::thread::Builder::new()
        .name("health".to_owned())
        .spawn(run)
        .map(drop)
}

/// Append one event, first shortening a log that has grown too long.
fn append(path: &Path, event: &Event) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::metadata(path).is_ok_and(|file| file.len() > MAX_BYTES) {
        let text = fs::read_to_string(path)?;
        let half = text.len() / 2;
        let recent = text
            .char_indices()
            .find(|(at, c)| *at >= half && *c == '\n')
            .map_or("", |(at, _)| &text[at + 1..]);
        let shorter = path.with_extension("tmp");
        fs::write(&shorter, recent)?;
        fs::rename(&shorter, path)?;
    }
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Severity;

    #[test]
    fn a_long_log_is_shortened_and_half_lines_are_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("events.jsonl");
        let event = |seq| Event {
            seq,
            at_ms: 0,
            severity: Severity::Notice,
            message: "x".repeat(1_000),
        };
        for seq in 0..1_100 {
            append(&path, &event(seq)).expect("append");
        }
        assert!(fs::metadata(&path).expect("metadata").len() < MAX_BYTES);
        fs::write(
            &path,
            [fs::read(&path).expect("read"), b"{\"seq\":".into()].concat(),
        )
        .expect("cut short");
        let events = load(&path, 3).expect("load");
        assert!(events.iter().map(|event| event.seq).eq(1_097..1_100));
    }
}
