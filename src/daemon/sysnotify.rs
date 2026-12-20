//! systemd readiness and watchdog notifications.
//!
//! Every call is best-effort: when the daemon is not running under systemd
//! (`$NOTIFY_SOCKET` is unset) the underlying call is a harmless no-op.

use sd_notify::NotifyState;

/// Tell systemd the daemon has finished starting up.
pub fn ready() {
    if let Err(err) = sd_notify::notify(&[NotifyState::Ready]) {
        tracing::debug!(error = %err, "sd_notify READY failed");
    }
}

/// Send a systemd watchdog keep-alive ping.
pub fn watchdog_ping() {
    if let Err(err) = sd_notify::notify(&[NotifyState::Watchdog]) {
        tracing::debug!(error = %err, "sd_notify WATCHDOG failed");
    }
}

/// Show one line in `systemctl status`.
pub fn status(text: &str) {
    if let Err(err) = sd_notify::notify(&[NotifyState::Status(text)]) {
        tracing::debug!(error = %err, "sd_notify STATUS failed");
    }
}

/// Tell systemd the daemon is shutting down.
pub fn stopping() {
    if let Err(err) = sd_notify::notify(&[NotifyState::Stopping]) {
        tracing::debug!(error = %err, "sd_notify STOPPING failed");
    }
}
