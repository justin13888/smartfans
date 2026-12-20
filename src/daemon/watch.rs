//! Noticing edits to the configuration file.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::health::Severity;
use crate::ipc::{Command, Feed, ReloadSource};

/// How often to look. A change must also hold still for this long, so that a
/// half-written file is not loaded.
const POLL: Duration = Duration::from_secs(2);

/// Key of the problem raised here.
const PROBLEM: &str = "config-unreadable";

/// Enough to notice an edit in place, a rename over the file, or a symlink
/// pointed elsewhere, which an inotify watch on the file would miss.
type Fingerprint = Option<(u64, i64, i64, u64)>;

/// Request a reload whenever the file's content differs from the active
/// configuration after a change. Runs until the daemon stops listening.
pub(crate) async fn watch(path: PathBuf, feed: Feed, commands: mpsc::Sender<Command>) {
    // The file may have changed since start-up read it, so treat it as unseen.
    let health = feed.health().clone();
    let mut settled = None;
    let mut previous = None;
    while !commands.is_closed() {
        tokio::time::sleep(POLL).await;
        let current = fingerprint(&path);
        let stable = current == previous;
        previous = current;
        // A missing file has no fingerprint, which is not the same as unseen.
        if !stable || settled == Some(current) {
            continue;
        }
        settled = Some(current);
        // Saving without changes, or a file that was removed, is not a reload.
        match std::fs::read_to_string(&path) {
            // Saving what was only in use so far makes no difference to the fans,
            // but it is no longer lost at the next restart.
            Ok(text) if *text != *feed.config() || only_in_use(&feed) => {
                let (reply, _) = oneshot::channel();
                let source = ReloadSource::FromDisk;
                health.clear(PROBLEM);
                if commands
                    .send(Command::Reload { source, reply })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Ok(_) => health.clear(PROBLEM),
            Err(error) => health.raise(
                PROBLEM,
                Severity::Warning,
                format!(
                    "The configuration file {} is unreadable, so the next start would fail: {error}",
                    path.display()
                ),
                "Restore the file. Until then, the configuration in use stays",
            ),
        }
    }
}

/// Whether the configuration in use came from a client.
fn only_in_use(feed: &Feed) -> bool {
    let state = feed.state();
    state.tick > 0 && !state.config_in_file
}

/// Identify the file's current version.
fn fingerprint(path: &Path) -> Fingerprint {
    let metadata = std::fs::metadata(path).ok()?;
    Some((
        metadata.ino(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.len(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Health;

    #[tokio::test(start_paused = true)]
    async fn an_edit_by_rename_is_noticed_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").expect("write");
        let (sender, mut commands) = mpsc::channel(4);
        let feed = Feed::new(Health::default(), "old", &path);
        tokio::spawn(watch(path.clone(), feed, sender));
        tokio::time::sleep(POLL * 4).await;
        assert!(commands.try_recv().is_err(), "nothing has changed yet");

        let edited = dir.path().join("config.toml.new");
        std::fs::write(&edited, "new").expect("write");
        std::fs::rename(&edited, &path).expect("rename");
        tokio::time::sleep(POLL * 4).await;
        assert!(matches!(commands.try_recv(), Ok(Command::Reload { .. })));
        assert!(commands.try_recv().is_err(), "and only once");
    }

    #[tokio::test(start_paused = true)]
    async fn saving_the_configuration_in_use_is_noticed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").expect("write");
        let (sender, mut commands) = mpsc::channel(4);
        let feed = Feed::new(Health::default(), "old", &path);
        tokio::spawn(watch(path.clone(), feed.clone(), sender));
        tokio::time::sleep(POLL * 4).await;

        // A client changed it, and then saved that.
        feed.set_config("new");
        let mut state = crate::testkit::sample_state();
        state.config_in_file = false;
        feed.publish(state);
        tokio::time::sleep(POLL * 4).await;
        assert!(commands.try_recv().is_err(), "the file has not changed");
        std::fs::write(&path, "new").expect("write");
        tokio::time::sleep(POLL * 4).await;
        assert!(matches!(commands.try_recv(), Ok(Command::Reload { .. })));
    }
}
