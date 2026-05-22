//! Singleton enforcement via an exclusive advisory file lock.
//!
//! At startup the daemon takes an exclusive `flock(2)` on a lock file. A
//! second invocation finds the lock held and fails fast. The kernel releases
//! the lock automatically when the process exits, however it exits.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;

use super::DaemonError;

/// An held singleton lock. Dropping it (or exiting the process) releases the
/// lock.
pub struct SingletonLock {
    /// The open lock file; the `flock` is held for as long as it is open.
    _file: File,
}

/// Acquire the exclusive singleton lock at `path`.
///
/// # Errors
///
/// Returns [`DaemonError::AlreadyRunning`] if another instance holds the lock,
/// or [`DaemonError::Io`] if the lock file cannot be created.
pub fn acquire(path: &Path) -> Result<SingletonLock, DaemonError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;

    // SAFETY: `as_raw_fd` yields a valid fd owned by `file`; `LOCK_NB` makes
    // the call non-blocking so a held lock returns `EWOULDBLOCK` rather than
    // hanging.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == std::io::ErrorKind::WouldBlock {
            Err(DaemonError::AlreadyRunning)
        } else {
            Err(DaemonError::Io(err))
        };
    }
    Ok(SingletonLock { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquisition_is_rejected_while_the_first_is_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");

        let _first = acquire(&path).expect("first lock");
        assert!(matches!(acquire(&path), Err(DaemonError::AlreadyRunning)));
    }

    #[test]
    fn the_lock_is_reusable_after_release() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("lock");

        drop(acquire(&path).expect("first lock"));
        let _second = acquire(&path).expect("lock after release");
    }
}
