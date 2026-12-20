//! A client's end of the socket.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::UnixStream;

use super::transport::{Transport, UnixTransport};
use super::{DaemonState, IpcError, PROTOCOL, Request, Response, SILENCE, Update, Welcome};
use crate::health::HealthReport;
use crate::tuning::TuningReport;
use crate::types::GroupId;

/// How long to wait for an answer. Some drivers take seconds for a reload.
const PATIENCE: Duration = Duration::from_secs(30);

/// A connection for sending requests.
pub struct IpcClient<T: Transport> {
    /// The underlying transport.
    transport: T,
    /// What the daemon said about itself.
    welcome: Welcome,
}

impl IpcClient<UnixTransport> {
    /// Connect to the daemon socket at `path` as the program `name`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::SocketNotFound`] if the socket does not exist, and
    /// [`IpcError::DaemonError`] if the daemon is of another version.
    pub async fn connect(path: &Path, name: &str) -> Result<Self, IpcError> {
        let stream = UnixStream::connect(path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                IpcError::SocketNotFound {
                    path: path.to_path_buf(),
                }
            } else {
                IpcError::Io(err)
            }
        })?;
        Self::hello(UnixTransport::new(stream), name).await
    }
}

impl<T: Transport> IpcClient<T> {
    /// Introduce the program `name` on a new connection.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::DaemonError`] if the daemon turns it away.
    pub async fn hello(mut transport: T, name: &str) -> Result<Self, IpcError> {
        let hello = Request::Hello {
            protocol: PROTOCOL,
            client: format!("{name} {}", crate::VERSION),
        };
        send(&mut transport, &hello).await?;
        match tokio::time::timeout(SILENCE, receive(&mut transport)).await {
            Ok(Ok(Response::Welcome(welcome))) => Ok(Self { transport, welcome }),
            Ok(Ok(other)) => Err(unexpected(other)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(IpcError::Silent),
        }
    }

    /// Which daemon this is.
    #[must_use]
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// Give up the typed interface.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.transport
    }

    /// Use this connection to follow everything that happens, starting with the
    /// last `history_secs` seconds.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the connection breaks.
    pub async fn subscribe(mut self, history_secs: u32) -> Result<Subscription<T>, IpcError> {
        send(&mut self.transport, &Request::Subscribe { history_secs }).await?;
        Ok(Subscription(self.transport))
    }

    /// Ask for the state of the last tick, and what is wrong now.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the connection breaks.
    pub async fn get_state(&mut self) -> Result<(DaemonState, HealthReport), IpcError> {
        match self.request(Request::GetState).await? {
            Response::State { state, health } => Ok((*state, health)),
            other => Err(unexpected(other)),
        }
    }

    /// Ask how well the settings do.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the connection breaks.
    pub async fn get_tuning(&mut self) -> Result<TuningReport, IpcError> {
        match self.request(Request::GetTuning).await? {
            Response::Tuning { tuning } => Ok(tuning),
            other => Err(unexpected(other)),
        }
    }

    /// Ask for the active configuration as TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the connection breaks.
    pub async fn get_config(&mut self) -> Result<String, IpcError> {
        match self.request(Request::GetConfig).await? {
            Response::Config { toml } => Ok(toml),
            other => Err(unexpected(other)),
        }
    }

    /// Replace the active configuration, without changing the file.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::DaemonError`] if the daemon rejects it.
    pub async fn set_config(&mut self, toml: String) -> Result<(), IpcError> {
        self.command(Request::SetConfig { toml }).await
    }

    /// Reload the configuration file.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::DaemonError`] if the daemon rejects it.
    pub async fn reload(&mut self) -> Result<(), IpcError> {
        self.command(Request::Reload).await
    }

    /// Pin a fan group to a duty, or stop doing so with `duty_fraction = None`.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::DaemonError`] if there is no such group.
    pub async fn set_override(
        &mut self,
        group: GroupId,
        duty_fraction: Option<f32>,
        timeout_secs: Option<u64>,
    ) -> Result<(), IpcError> {
        self.command(Request::Override {
            group,
            duty_fraction,
            timeout_secs,
        })
        .await
    }

    /// Start a characterization. Returns the CSV path and how many seconds it
    /// takes.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::DaemonError`] if the daemon rejects the job.
    pub async fn start_characterization(
        &mut self,
        groups: Vec<GroupId>,
        duty_steps: Vec<f32>,
        hold_secs: u32,
        abort_on_sensor_c: Option<f32>,
    ) -> Result<(PathBuf, u64), IpcError> {
        let request = Request::StartCharacterization {
            groups,
            duty_steps,
            hold_secs,
            abort_on_sensor_c,
        };
        match self.request(request).await? {
            Response::CharacterizationStarted {
                csv_path,
                total_secs,
            } => Ok((csv_path, total_secs)),
            other => Err(unexpected(other)),
        }
    }

    /// Cancel the characterization in progress, if any.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError`] if the connection breaks.
    pub async fn cancel_characterization(&mut self) -> Result<(), IpcError> {
        self.command(Request::CancelCharacterization).await
    }

    /// Send a request that has no interesting answer.
    async fn command(&mut self, request: Request) -> Result<(), IpcError> {
        match self.request(request).await? {
            Response::Ok => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// Send a request and wait for its answer.
    async fn request(&mut self, request: Request) -> Result<Response, IpcError> {
        send(&mut self.transport, &request).await?;
        let answer = tokio::time::timeout(PATIENCE, receive(&mut self.transport));
        answer.await.map_err(|_| IpcError::Silent)?
    }
}

/// A connection on which the daemon sends every [`Update`].
pub struct Subscription<T: Transport>(T);

impl<T: Transport> Subscription<T> {
    /// Wait for the next update.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::Silent`] if the daemon has stopped sending, and
    /// another [`IpcError`] if the connection breaks.
    pub async fn next(&mut self) -> Result<Update, IpcError> {
        let update = tokio::time::timeout(SILENCE, self.0.recv_frame());
        let update = update.await.map_err(|_| IpcError::Silent)??;
        Ok(serde_json::from_slice(&update)?)
    }
}

/// Send a request.
async fn send<T: Transport>(transport: &mut T, request: &Request) -> Result<(), IpcError> {
    let sent = transport.send_frame(&serde_json::to_vec(request)?).await;
    match sent {
        // It hung up first, and may have said why.
        Err(IpcError::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        sent => sent,
    }
}

/// Receive an answer.
async fn receive<T: Transport>(transport: &mut T) -> Result<Response, IpcError> {
    Ok(serde_json::from_slice(&transport.recv_frame().await?)?)
}

/// Turn an answer that is not the one hoped for into an error.
fn unexpected(response: Response) -> IpcError {
    match response {
        Response::Error { message } => IpcError::DaemonError { message },
        other => IpcError::DaemonError {
            message: format!("unexpected answer from the daemon: {other:?}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::InMemoryTransport;

    #[tokio::test]
    async fn connect_reports_a_missing_socket() {
        let result = IpcClient::connect(Path::new("/nonexistent/smartfans.sock"), "test").await;
        assert!(matches!(result, Err(IpcError::SocketNotFound { .. })));
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_that_hangs_is_noticed() {
        let (client, mut daemon) = InMemoryTransport::pair();
        assert!(matches!(
            IpcClient::hello(client, "test").await,
            Err(IpcError::Silent),
        ));
        assert!(daemon.recv_frame().await.is_ok());

        let (mut updates, _daemon) = {
            let (client, daemon) = InMemoryTransport::pair();
            (Subscription(client), daemon)
        };
        assert!(matches!(updates.next().await, Err(IpcError::Silent)));
    }

    #[tokio::test]
    async fn updates_of_a_newer_daemon_are_tolerated() {
        let (client, mut daemon) = InMemoryTransport::pair();
        let news = br#"{"type":"weather","outlook":"fine"}"#;
        daemon.send_frame(news).await.expect("send");
        let mut updates = Subscription(client);
        assert_eq!(updates.next().await.expect("update"), Update::Unknown);
    }
}
