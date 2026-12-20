//! IPC server: listens on the Unix socket and dispatches requests.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::health::{Health, HealthReport, Severity};

use super::transport::{Transport, UnixTransport};
use super::{
    CharacterizationStartParams, Command, DaemonState, IpcError, ReloadSource, Reply, Request,
    Response,
};

/// Clients served at once. A daemon has one or two.
const MAX_CONNECTIONS: usize = 16;
/// Largest request accepted, which leaves ample room for a configuration.
const MAX_REQUEST_SIZE: usize = 256 * 1024;
/// How long a client may stay silent, or leave a response unread.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long to wait before trying to open the socket again.
const RETRY: Duration = Duration::from_secs(10);
/// Key of the problem raised while clients cannot connect.
const SOCKET_PROBLEM: &str = "ipc-socket";

/// Listens on a Unix-domain socket and dispatches requests to [`handle_request`].
pub struct IpcServer {
    /// Filesystem path of the listening socket.
    socket_path: PathBuf,
    /// Shared daemon state, written by the control loop each tick.
    state: Arc<RwLock<DaemonState>>,
    /// The active configuration's source TOML, for [`Request::GetConfig`].
    config_toml: Arc<RwLock<String>>,
    /// The control loop's inbox.
    commands: mpsc::Sender<Command>,
    /// Where trouble with the socket is reported.
    health: Health,
}

impl IpcServer {
    /// Construct an IPC server (does not bind the socket yet).
    #[must_use]
    pub fn new(
        socket_path: PathBuf,
        state: Arc<RwLock<DaemonState>>,
        config_toml: Arc<RwLock<String>>,
        commands: mpsc::Sender<Command>,
        health: Health,
    ) -> Self {
        Self {
            socket_path,
            state,
            config_toml,
            commands,
            health,
        }
    }

    /// Serve clients until `shutdown` fires. If the socket cannot be opened,
    /// say so and keep trying.
    pub async fn run(self, shutdown: CancellationToken) {
        while let Err(error) = self.serve(&shutdown).await {
            self.health.raise(
                SOCKET_PROBLEM,
                Severity::Warning,
                format!(
                    "Clients cannot connect to {}: {error}",
                    self.socket_path.display()
                ),
                "Check ipc_socket_path in the configuration. It is retried",
            );
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(RETRY) => {}
            }
        }
    }

    /// Bind the socket and accept connections until `cancellation_token` fires.
    ///
    /// Each accepted connection is served on its own Tokio task.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::Io`] if the socket cannot be bound.
    async fn serve(&self, cancellation_token: &CancellationToken) -> Result<(), IpcError> {
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A stale socket file from a previous run would block the bind.
        remove_socket(&self.socket_path)?;
        let listener = UnixListener::bind(&self.socket_path)?;
        let permitted = set_socket_permissions(&self.socket_path);
        self.health.check(
            SOCKET_PROBLEM,
            &permitted,
            "Only root can use the socket, as its permissions could not be set",
            "Check that the smartfans group exists",
        );
        tracing::info!(
            socket = %self.socket_path.display(),
            "ipc server listening",
        );

        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            tokio::select! {
                () = cancellation_token.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _addr)) => {
                        // Over the limit, hang up at once.
                        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                            let text = format!("Turned a client away: {MAX_CONNECTIONS} are connected");
                            self.health.note(Severity::Warning, text);
                            continue;
                        };
                        let state = Arc::clone(&self.state);
                        let config_toml = Arc::clone(&self.config_toml);
                        let commands = self.commands.clone();
                        let health = self.health.clone();
                        tokio::spawn(async move {
                            let _slot = slot;
                            if let Err(err) =
                                serve_connection(stream, state, config_toml, commands, health).await
                            {
                                tracing::warn!("a client's connection failed: {err}");
                            }
                        });
                    }
                    Err(err) => {
                        let text = format!("Could not accept a client: {err}");
                        self.health.note(Severity::Warning, text);
                        // Out of descriptors, most likely; do not spin on it.
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                },
            }
        }

        remove_socket(&self.socket_path)?;
        Ok(())
    }
}

/// Answer one request.
///
/// Its only side effects go through the shared state and the control loop, so
/// it can be tested without a socket.
pub async fn handle_request(
    request: Request,
    state: &RwLock<DaemonState>,
    config_toml: &RwLock<String>,
    commands: &mpsc::Sender<Command>,
    health: &Health,
) -> Response {
    match request {
        Request::GetState => {
            let mut state = state.read().await.clone();
            // Not the last tick's: the control loop may be what is stuck.
            state.health = HealthReport::clone(&health.report());
            Response::State(Box::new(state))
        }

        Request::GetConfig => Response::Config {
            toml: config_toml.read().await.clone(),
        },

        Request::SetConfig { toml } => {
            let source = ReloadSource::Inline(toml);
            acknowledge(ask(commands, |reply| Command::Reload { source, reply }).await)
        }

        Request::Reload => {
            let source = ReloadSource::FromDisk;
            acknowledge(ask(commands, |reply| Command::Reload { source, reply }).await)
        }

        Request::Override {
            group,
            duty_fraction,
            timeout_secs,
        } => acknowledge(
            ask(commands, |reply| Command::Override {
                group,
                duty_fraction,
                timeout_secs,
                reply,
            })
            .await,
        ),

        Request::StartCharacterization {
            groups,
            duty_steps,
            hold_secs,
            abort_on_sensor_c,
        } => {
            let params = CharacterizationStartParams {
                groups,
                duty_steps,
                hold_secs,
                abort_on_sensor_c,
            };
            let started = ask(commands, |reply| Command::StartCharacterization {
                params,
                reply,
            });
            match started.await {
                Ok(result) => Response::CharacterizationStarted {
                    csv_path: result.csv_path,
                    total_secs: result.total_secs,
                },
                Err(message) => Response::Error { message },
            }
        }

        Request::CancelCharacterization => {
            let sent = commands.send(Command::CancelCharacterization).await;
            acknowledge(sent.map_err(|_| SHUTTING_DOWN.to_owned()))
        }

        Request::GetCharacterizationStatus => {
            let snap = state.read().await.characterization.clone();
            Response::CharacterizationStatus {
                running: snap.is_some(),
                current_step: snap.as_ref().map(|s| s.current_step),
                current_duty_fraction: snap.as_ref().map(|s| s.current_duty_fraction),
                seconds_remaining_in_step: snap.as_ref().map(|s| s.seconds_remaining_in_step),
                csv_path: snap.as_ref().map(|s| s.csv_path.clone()),
            }
        }
    }
}

/// The error when the control loop no longer answers.
const SHUTTING_DOWN: &str = "daemon is shutting down";

/// Send the control loop a command and wait for its answer.
async fn ask<T>(
    commands: &mpsc::Sender<Command>,
    command: impl FnOnce(Reply<T>) -> Command,
) -> Result<T, String> {
    let (reply, answer) = oneshot::channel();
    let gone = || SHUTTING_DOWN.to_owned();
    commands.send(command(reply)).await.map_err(|_| gone())?;
    answer.await.map_err(|_| gone())?
}

/// Turn an outcome with nothing to report into a response.
fn acknowledge(outcome: Result<(), String>) -> Response {
    match outcome {
        Ok(()) => Response::Ok,
        Err(message) => Response::Error { message },
    }
}

/// Serve one client connection: read requests until the peer disconnects.
async fn serve_connection(
    stream: UnixStream,
    state: Arc<RwLock<DaemonState>>,
    config_toml: Arc<RwLock<String>>,
    commands: mpsc::Sender<Command>,
    health: Health,
) -> Result<(), IpcError> {
    let mut transport = UnixTransport::with_limit(stream, MAX_REQUEST_SIZE);
    loop {
        let received = tokio::time::timeout(IDLE_TIMEOUT, transport.recv_frame());
        let Ok(received) = received.await else {
            return Ok(());
        };
        let frame = match received {
            Ok(frame) => frame,
            Err(IpcError::ConnectionClosed) => return Ok(()),
            Err(err) => return Err(err),
        };

        let response = match serde_json::from_slice::<Request>(&frame) {
            Ok(request) => handle_request(request, &state, &config_toml, &commands, &health).await,
            Err(err) => Response::Error {
                message: format!("malformed request: {err}"),
            },
        };
        let response = serde_json::to_vec(&response)?;
        let sent = tokio::time::timeout(IDLE_TIMEOUT, transport.send_frame(&response));
        match sent.await {
            Ok(sent) => sent?,
            Err(_) => return Ok(()),
        }
    }
}

/// Remove a socket, if there is one.
fn remove_socket(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Apply the IPC socket's permissions: mode `0660`, group-owned by `smartfans`
/// when that group exists.
fn set_socket_permissions(path: &Path) -> std::io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    let owner = std::fs::metadata(path)?.gid();
    match lookup_group_gid("smartfans") {
        // As under the unit, whose sandbox forbids chown.
        Some(gid) if owner == gid => Ok(()),
        Some(gid) => chown_to_gid(path, gid),
        None => {
            tracing::debug!("group 'smartfans' not found; leaving ipc socket group unchanged");
            Ok(())
        }
    }
}

/// Look up a group's GID by name, or `None` if the group does not exist.
fn lookup_group_gid(name: &str) -> Option<u32> {
    let c_name = std::ffi::CString::new(name).ok()?;
    // SAFETY: `getgrnam` is passed a valid NUL-terminated string and returns
    // either null or a pointer to a libc-owned `group`; we copy `gr_gid` out
    // immediately and never retain the pointer.
    let entry = unsafe { libc::getgrnam(c_name.as_ptr()) };
    if entry.is_null() {
        None
    } else {
        Some(unsafe { (*entry).gr_gid })
    }
}

/// Change a file's owning group, leaving the owning user unchanged.
fn chown_to_gid(path: &Path, gid: u32) -> std::io::Result<()> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `c_path` is a valid NUL-terminated path; a `uid` of `u32::MAX`
    // (`(uid_t)-1`) tells `chown` to leave the owning user unchanged.
    let rc = unsafe { libc::chown(c_path.as_ptr(), u32::MAX, gid) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::GroupId;

    /// Handle one request, letting `answer` stand in for the control loop.
    async fn handle(request: Request, answer: impl FnOnce(Command)) -> Response {
        let mut state = DaemonState::default();
        state.commands.insert(GroupId::from("front"), 0.5);
        let (state, toml) = (RwLock::new(state), RwLock::new("active".to_owned()));
        let (sender, mut commands) = mpsc::channel(1);
        let control_loop = async {
            if let Some(command) = commands.recv().await {
                answer(command);
            }
        };
        let handler = async {
            let response =
                handle_request(request, &state, &toml, &sender, &Health::default()).await;
            drop(sender);
            response
        };
        tokio::join!(handler, control_loop).0
    }

    fn unexpected(command: Command) {
        panic!("the control loop was bothered with {command:?}");
    }

    #[tokio::test]
    async fn queries_are_answered_from_the_shared_state() {
        let Response::State(state) = handle(Request::GetState, unexpected).await else {
            panic!("expected the state");
        };
        assert!(state.commands.contains_key(&GroupId::from("front")));
        assert_eq!(
            handle(Request::GetConfig, unexpected).await,
            Response::Config {
                toml: "active".to_owned(),
            },
        );
        assert!(matches!(
            handle(Request::GetCharacterizationStatus, unexpected).await,
            Response::CharacterizationStatus { running: false, .. },
        ));
    }

    #[tokio::test]
    async fn a_reload_reports_what_the_control_loop_decided() {
        let accepted = handle(Request::Reload, |command| {
            let Command::Reload { source, reply } = command else {
                panic!("expected a reload");
            };
            assert_eq!(source, ReloadSource::FromDisk);
            reply.send(Ok(())).expect("reply");
        });
        assert_eq!(accepted.await, Response::Ok);

        let toml = "new".to_owned();
        let rejected = handle(Request::SetConfig { toml }, |command| {
            let Command::Reload { source, reply } = command else {
                panic!("expected a reload");
            };
            assert_eq!(source, ReloadSource::Inline("new".to_owned()));
            reply.send(Err("no such sensor".to_owned())).expect("reply");
        });
        assert_eq!(
            rejected.await,
            Response::Error {
                message: "no such sensor".to_owned(),
            },
        );
    }

    #[tokio::test]
    async fn a_control_loop_that_never_answers_is_an_error() {
        assert!(matches!(
            handle(Request::Reload, drop).await,
            Response::Error { .. },
        ));
    }
}
