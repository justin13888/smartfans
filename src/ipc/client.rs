//! IPC client: a typed wrapper over a [`Transport`] for talking to the daemon.

use std::path::{Path, PathBuf};

use tokio::net::UnixStream;

use super::transport::{Transport, UnixTransport};
use super::{DaemonState, IpcError, Request, Response};
use crate::types::GroupId;

/// A client for the daemon's IPC socket.
///
/// Generic over [`Transport`] so tests can drive it with an in-memory
/// transport instead of a real socket.
pub struct IpcClient<T: Transport> {
    /// The underlying transport.
    transport: T,
}

impl IpcClient<UnixTransport> {
    /// Connect to the daemon socket at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::SocketNotFound`] if the socket does not exist, or
    /// [`IpcError::Io`] for any other connection failure.
    pub async fn connect(path: &Path) -> Result<Self, IpcError> {
        let stream = UnixStream::connect(path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                IpcError::SocketNotFound {
                    path: path.to_path_buf(),
                }
            } else {
                IpcError::Io(err)
            }
        })?;
        Ok(Self {
            transport: UnixTransport::new(stream),
        })
    }
}

impl<T: Transport> IpcClient<T> {
    /// Wrap an existing transport.
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Fetch the full daemon state snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] on a transport failure or a daemon-side error.
    pub async fn get_state(&mut self) -> Result<DaemonState, IpcError> {
        match self.request(Request::GetState).await? {
            Response::State(state) => Ok(*state),
            other => Err(interpret_failure(other)),
        }
    }

    /// Fetch the active configuration as TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] on a transport failure or a daemon-side error.
    pub async fn get_config(&mut self) -> Result<String, IpcError> {
        match self.request(Request::GetConfig).await? {
            Response::Config { toml } => Ok(toml),
            other => Err(interpret_failure(other)),
        }
    }

    /// Push a new configuration; the daemon validates it before applying.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::DaemonError`] if the daemon rejects the config.
    pub async fn set_config(&mut self, toml: String) -> Result<(), IpcError> {
        expect_ok(self.request(Request::SetConfig { toml }).await?)
    }

    /// Ask the daemon to reload its configuration from disk.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] on a transport failure or a daemon-side error.
    pub async fn reload(&mut self) -> Result<(), IpcError> {
        expect_ok(self.request(Request::Reload).await?)
    }

    /// Set or cancel a duty override on a fan group.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] on a transport failure or a daemon-side error.
    pub async fn set_override(
        &mut self,
        group: GroupId,
        duty_fraction: Option<f32>,
        timeout_secs: Option<u64>,
    ) -> Result<(), IpcError> {
        expect_ok(
            self.request(Request::Override {
                group,
                duty_fraction,
                timeout_secs,
            })
            .await?,
        )
    }

    /// Start a characterization sweep on the listed fan groups.
    ///
    /// Returns the resolved CSV path and the estimated total job duration on
    /// success. The daemon validates every step against each group's
    /// `[floor, ceiling]` and rejects the request if any step is out of band
    /// or a job is already running.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::DaemonError`] if validation fails or a job is
    /// already running.
    pub async fn start_characterization(
        &mut self,
        groups: Vec<GroupId>,
        duty_steps: Vec<f32>,
        hold_secs: u32,
        csv_path: Option<PathBuf>,
        abort_on_sensor_c: Option<f32>,
    ) -> Result<(PathBuf, u64), IpcError> {
        match self
            .request(Request::StartCharacterization {
                groups,
                duty_steps,
                hold_secs,
                csv_path,
                abort_on_sensor_c,
            })
            .await?
        {
            Response::CharacterizationStarted {
                csv_path,
                total_secs,
            } => Ok((csv_path, total_secs)),
            other => Err(interpret_failure(other)),
        }
    }

    /// Cancel any in-progress characterization job.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] on a transport failure.
    pub async fn cancel_characterization(&mut self) -> Result<(), IpcError> {
        expect_ok(self.request(Request::CancelCharacterization).await?)
    }

    /// Fetch the status of the current characterization job (if any).
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] on a transport failure.
    pub async fn get_characterization_status(
        &mut self,
    ) -> Result<CharacterizationStatusReport, IpcError> {
        match self.request(Request::GetCharacterizationStatus).await? {
            Response::CharacterizationStatus {
                running,
                current_step,
                current_duty_fraction,
                seconds_remaining_in_step,
                csv_path,
            } => Ok(CharacterizationStatusReport {
                running,
                current_step,
                current_duty_fraction,
                seconds_remaining_in_step,
                csv_path,
            }),
            other => Err(interpret_failure(other)),
        }
    }

    /// Send one request and receive its response.
    async fn request(&mut self, request: Request) -> Result<Response, IpcError> {
        let payload = serde_json::to_vec(&request)?;
        self.transport.send_frame(&payload).await?;
        let frame = self.transport.recv_frame().await?;
        Ok(serde_json::from_slice(&frame)?)
    }
}

/// Convert a non-`Ok` command response into an [`IpcError`].
fn expect_ok(response: Response) -> Result<(), IpcError> {
    match response {
        Response::Ok => Ok(()),
        other => Err(interpret_failure(other)),
    }
}

/// Map an unexpected or error response to an [`IpcError`].
fn interpret_failure(response: Response) -> IpcError {
    match response {
        Response::Error { message } => IpcError::DaemonError { message },
        other => IpcError::DaemonError {
            message: format!("unexpected daemon response: {other:?}"),
        },
    }
}

/// Plain-data view of a characterization status response, returned by
/// [`IpcClient::get_characterization_status`].
#[derive(Debug, Clone, PartialEq)]
pub struct CharacterizationStatusReport {
    /// `true` when a job is in progress.
    pub running: bool,
    /// Zero-based index of the current step.
    pub current_step: Option<usize>,
    /// Target duty fraction at the current step.
    pub current_duty_fraction: Option<f32>,
    /// Seconds remaining in the current step.
    pub seconds_remaining_in_step: Option<u32>,
    /// CSV path of the current job (when one is running).
    pub csv_path: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::InMemoryTransport;
    use crate::testkit::FakeDaemon;

    #[tokio::test]
    async fn get_state_round_trips_through_the_transport() {
        let (client_side, server_side) = InMemoryTransport::pair();
        let mut state = DaemonState::default();
        state.commands.insert(GroupId::from("front"), 0.42);
        tokio::spawn(FakeDaemon::new(state.clone()).serve(server_side));

        let mut client = IpcClient::new(client_side);
        assert_eq!(client.get_state().await.expect("get_state"), state);
    }

    #[tokio::test]
    async fn get_config_returns_the_served_toml() {
        let (client_side, server_side) = InMemoryTransport::pair();
        tokio::spawn(
            FakeDaemon::new(DaemonState::default())
                .with_config("# config".to_owned())
                .serve(server_side),
        );
        let mut client = IpcClient::new(client_side);
        assert_eq!(client.get_config().await.expect("get_config"), "# config");
    }

    #[tokio::test]
    async fn reload_succeeds_against_the_fake_daemon() {
        let (client_side, server_side) = InMemoryTransport::pair();
        tokio::spawn(FakeDaemon::new(DaemonState::default()).serve(server_side));
        let mut client = IpcClient::new(client_side);
        client.reload().await.expect("reload");
    }

    #[tokio::test]
    async fn daemon_error_is_surfaced() {
        let (client_side, server_side) = InMemoryTransport::pair();
        tokio::spawn(
            FakeDaemon::new(DaemonState::default())
                .with_set_config_error("bad config".to_owned())
                .serve(server_side),
        );
        let mut client = IpcClient::new(client_side);
        let err = client
            .set_config("whatever".to_owned())
            .await
            .expect_err("should fail");
        assert!(matches!(err, IpcError::DaemonError { .. }));
    }

    #[tokio::test]
    async fn connect_reports_a_missing_socket() {
        let result = IpcClient::connect(Path::new("/nonexistent/smartfans.sock")).await;
        assert!(matches!(result, Err(IpcError::SocketNotFound { .. })));
    }
}
