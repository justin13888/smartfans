//! What the TUI asks the daemon to do.

use std::path::Path;

use crate::ipc::{IpcClient, IpcError};
use crate::types::GroupId;

use super::views::config::Texts;

/// How long a pin set here lasts, in seconds.
const PIN_SECS: u64 = 3_600;
/// How long fans run at full speed to be found, in seconds.
const IDENTIFY_SECS: u64 = 10;

/// A request, sent on a connection of its own.
#[derive(Debug, Clone, PartialEq)]
pub enum Order {
    /// Hold a fan group at a duty, from 0 to 1.
    Pin(GroupId, f32),
    /// Let the temperatures decide again.
    Unpin(GroupId),
    /// Run a fan group at full speed for a moment, to see which it is.
    Identify(GroupId),
    /// Measure how much each fan group cools each sensor.
    Calibrate,
    /// Stop measuring.
    CancelCalibration,
    /// Use the configuration in the file.
    Reload,
}

/// Carry out an order. Returns what to tell the user.
pub(super) async fn carry_out(socket: &Path, order: Order) -> Result<String, String> {
    send(socket, order).await.map_err(|error| match error {
        IpcError::DaemonError { message } => message,
        other => other.to_string(),
    })
}

/// Send an order to the daemon.
async fn send(socket: &Path, order: Order) -> Result<String, IpcError> {
    let mut daemon = IpcClient::connect(socket, "smartfans-tui").await?;
    match order {
        Order::Pin(group, duty) => {
            let text = format!("{group} stays at {:.0} % for an hour", duty * 100.0);
            daemon
                .set_override(group, Some(duty), Some(PIN_SECS))
                .await?;
            Ok(text)
        }
        Order::Unpin(group) => {
            let text = format!("{group} follows the temperatures again");
            daemon.set_override(group, None, None).await?;
            Ok(text)
        }
        Order::Identify(group) => {
            let text = format!("{group} runs at full speed for {IDENTIFY_SECS} s");
            daemon
                .set_override(group, Some(1.0), Some(IDENTIFY_SECS))
                .await?;
            Ok(text)
        }
        Order::Calibrate => {
            let secs = daemon.calibrate(Vec::new(), None).await?;
            Ok(format!("Measuring for {} min", secs.div_ceil(60)))
        }
        Order::CancelCalibration => {
            daemon.cancel_calibration().await?;
            Ok("The fans follow the temperatures".to_owned())
        }
        Order::Reload => {
            daemon.reload().await?;
            Ok("The configuration in the file is in use".to_owned())
        }
    }
}

/// Ask for the configuration in use, and read the file it belongs to.
pub(super) async fn load_config(socket: &Path) -> Result<Texts, String> {
    let load = async {
        let mut daemon = IpcClient::connect(socket, "smartfans-tui").await?;
        let path = daemon.welcome().config_path.clone();
        let running = daemon.get_config().await?;
        // Only root may read it in some setups. Then nothing is marked.
        let file = std::fs::read_to_string(path).ok();
        Ok::<_, IpcError>(Texts { running, file })
    };
    load.await.map_err(|error| error.to_string())
}

/// Use a configuration until the next restart.
pub(super) async fn try_config(socket: &Path, text: String) -> Result<(), String> {
    let apply = async {
        let mut daemon = IpcClient::connect(socket, "smartfans-tui").await?;
        daemon.set_config(text).await
    };
    apply.await.map_err(|error| match error {
        IpcError::DaemonError { message } => message,
        other => other.to_string(),
    })
}
