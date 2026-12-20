//! Unix signal handling: `SIGTERM`/`SIGINT` trigger shutdown, `SIGHUP`
//! triggers a configuration reload.

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::ipc::{Command, ReloadSource};

/// Spawn a task that translates Unix signals into daemon control events.
///
/// `SIGTERM` and `SIGINT` cancel `shutdown`; `SIGHUP` sends a from-disk
/// [`Command::Reload`].
///
/// # Errors
///
/// Returns an I/O error if a signal handler cannot be registered. Must be
/// called from within a Tokio runtime.
pub fn install(
    shutdown: CancellationToken,
    commands: mpsc::Sender<Command>,
) -> std::io::Result<()> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sighup = signal(SignalKind::hangup())?;

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = sigterm.recv() => {
                    tracing::info!("received SIGTERM — shutting down");
                    shutdown.cancel();
                    break;
                }
                _ = sigint.recv() => {
                    tracing::info!("received SIGINT — shutting down");
                    shutdown.cancel();
                    break;
                }
                _ = sighup.recv() => {
                    tracing::info!("received SIGHUP — reloading configuration");
                    let (reply, _) = oneshot::channel();
                    let source = ReloadSource::FromDisk;
                    // Nobody listens any more once the daemon is stopping.
                    drop(commands.send(Command::Reload { source, reply }).await);
                }
            }
        }
    });
    Ok(())
}
