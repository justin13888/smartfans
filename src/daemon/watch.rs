//! Noticing edits to the configuration file.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{RwLock, mpsc, oneshot};

use crate::health::{Health, Severity};
use crate::ipc::{Command, ReloadSource};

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
pub(super) async fn watch(
    path: PathBuf,
    active: Arc<RwLock<String>>,
    commands: mpsc::Sender<Command>,
    health: Health,
) {
    // The file may have changed since start-up read it, so treat it as unseen.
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
            Ok(text) if text != *active.read().await => {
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

    #[tokio::test(start_paused = true)]
    async fn an_edit_by_rename_is_noticed_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").expect("write");
        let (sender, mut commands) = mpsc::channel(4);
        let active = Arc::new(RwLock::new("old".to_owned()));
        tokio::spawn(watch(path.clone(), active, sender, Health::default()));
        tokio::time::sleep(POLL * 4).await;
        assert!(commands.try_recv().is_err(), "nothing has changed yet");

        let edited = dir.path().join("config.toml.new");
        std::fs::write(&edited, "new").expect("write");
        std::fs::rename(&edited, &path).expect("rename");
        tokio::time::sleep(POLL * 4).await;
        assert!(matches!(commands.try_recv(), Ok(Command::Reload { .. })));
        assert!(commands.try_recv().is_err(), "and only once");
    }
}
