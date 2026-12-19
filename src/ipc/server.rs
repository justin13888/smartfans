//! IPC server: listens on the Unix socket and dispatches requests.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use super::transport::{Transport, UnixTransport};
use super::{
    CharacterizationCommand, CharacterizationStartParams, DaemonState, IpcError, OverrideCommand,
    ReloadRequest, ReloadSource, Request, Response,
};

/// Listens on a Unix-domain socket and dispatches requests to [`handle_request`].
pub struct IpcServer {
    /// Filesystem path of the listening socket.
    socket_path: PathBuf,
    /// Shared daemon state, written by the control loop each tick.
    state: Arc<RwLock<DaemonState>>,
    /// The active configuration's source TOML, for [`Request::GetConfig`].
    config_toml: Arc<RwLock<String>>,
    /// Channel to request a configuration reload.
    reload_tx: mpsc::Sender<ReloadRequest>,
    /// Channel to apply or cancel a fan-group override.
    override_tx: mpsc::Sender<OverrideCommand>,
    /// Channel to start or cancel a characterization job.
    characterization_tx: mpsc::Sender<CharacterizationCommand>,
}

impl IpcServer {
    /// Construct an IPC server (does not bind the socket yet).
    #[must_use]
    pub fn new(
        socket_path: PathBuf,
        state: Arc<RwLock<DaemonState>>,
        config_toml: Arc<RwLock<String>>,
        reload_tx: mpsc::Sender<ReloadRequest>,
        override_tx: mpsc::Sender<OverrideCommand>,
        characterization_tx: mpsc::Sender<CharacterizationCommand>,
    ) -> Self {
        Self {
            socket_path,
            state,
            config_toml,
            reload_tx,
            override_tx,
            characterization_tx,
        }
    }

    /// Bind the socket and accept connections until `cancellation_token` fires.
    ///
    /// Each accepted connection is served on its own Tokio task.
    ///
    /// # Errors
    ///
    /// Returns [`IpcError::Io`] if the socket cannot be bound.
    pub async fn run(self, cancellation_token: CancellationToken) -> Result<(), IpcError> {
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A stale socket file from a previous run would block the bind.
        let _ = std::fs::remove_file(&self.socket_path);
        let listener = UnixListener::bind(&self.socket_path)?;
        set_socket_permissions(&self.socket_path);
        tracing::info!(
            socket = %self.socket_path.display(),
            "ipc server listening",
        );

        loop {
            tokio::select! {
                () = cancellation_token.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _addr)) => {
                        let state = Arc::clone(&self.state);
                        let config_toml = Arc::clone(&self.config_toml);
                        let reload_tx = self.reload_tx.clone();
                        let override_tx = self.override_tx.clone();
                        let characterization_tx = self.characterization_tx.clone();
                        tokio::spawn(async move {
                            if let Err(err) = serve_connection(
                                stream, state, config_toml, reload_tx, override_tx, characterization_tx,
                            )
                            .await
                            {
                                tracing::warn!(error = %err, "ipc connection error");
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "ipc accept failed");
                    }
                },
            }
        }

        let _ = std::fs::remove_file(&self.socket_path);
        Ok(())
    }
}

/// Dispatch one request, producing the [`Response`] to send back.
///
/// A pure handler (its only side effects are through the provided shared state
/// and channels), extracted so it can be unit-tested without a live socket.
pub async fn handle_request(
    request: Request,
    state: &RwLock<DaemonState>,
    config_toml: &RwLock<String>,
    reload_tx: &mpsc::Sender<ReloadRequest>,
    override_tx: &mpsc::Sender<OverrideCommand>,
    characterization_tx: &mpsc::Sender<CharacterizationCommand>,
) -> Response {
    match request {
        Request::GetState => Response::State(Box::new(state.read().await.clone())),

        Request::GetConfig => Response::Config {
            toml: config_toml.read().await.clone(),
        },

        Request::SetConfig { toml } => {
            if state.read().await.characterization.is_some() {
                return Response::Error {
                    message: "cannot apply config while characterization is running".to_owned(),
                };
            }
            match crate::config::parse(&toml) {
                Ok(_) => {
                    send_reload(
                        reload_tx,
                        ReloadRequest {
                            source: ReloadSource::Inline(toml),
                        },
                    )
                    .await
                }
                Err(err) => Response::Error {
                    message: err.to_string(),
                },
            }
        }

        Request::Reload => {
            if state.read().await.characterization.is_some() {
                return Response::Error {
                    message: "cannot reload while characterization is running".to_owned(),
                };
            }
            send_reload(
                reload_tx,
                ReloadRequest {
                    source: ReloadSource::FromDisk,
                },
            )
            .await
        }

        Request::Override {
            group,
            duty_fraction,
            timeout_secs,
        } => {
            if !state.read().await.commands.contains_key(&group) {
                return Response::Error {
                    message: format!("fan group '{group}' not found"),
                };
            }
            let command = OverrideCommand {
                group,
                duty_fraction,
                timeout_secs,
            };
            if override_tx.send(command).await.is_err() {
                shutting_down()
            } else {
                Response::Ok
            }
        }

        Request::StartCharacterization {
            groups,
            duty_steps,
            hold_secs,
            csv_path,
            abort_on_sensor_c,
        } => {
            if state.read().await.characterization.is_some() {
                return Response::Error {
                    message: "a characterization job is already running".to_owned(),
                };
            }
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let command = CharacterizationCommand::Start {
                params: CharacterizationStartParams {
                    groups,
                    duty_steps,
                    hold_secs,
                    csv_path,
                    abort_on_sensor_c,
                },
                reply: reply_tx,
            };
            if characterization_tx.send(command).await.is_err() {
                return shutting_down();
            }
            match reply_rx.await {
                Ok(Ok(result)) => Response::CharacterizationStarted {
                    csv_path: result.csv_path,
                    total_secs: result.total_secs,
                },
                Ok(Err(message)) => Response::Error { message },
                Err(_) => shutting_down(),
            }
        }

        Request::CancelCharacterization => {
            if characterization_tx
                .send(CharacterizationCommand::Cancel)
                .await
                .is_err()
            {
                shutting_down()
            } else {
                Response::Ok
            }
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

/// Send a reload request, mapping a closed channel to a clear error.
async fn send_reload(reload_tx: &mpsc::Sender<ReloadRequest>, request: ReloadRequest) -> Response {
    if reload_tx.send(request).await.is_err() {
        shutting_down()
    } else {
        Response::Ok
    }
}

/// The error response used when a command channel is closed.
fn shutting_down() -> Response {
    Response::Error {
        message: "daemon is shutting down".to_owned(),
    }
}

/// Serve one client connection: read requests until the peer disconnects.
async fn serve_connection(
    stream: UnixStream,
    state: Arc<RwLock<DaemonState>>,
    config_toml: Arc<RwLock<String>>,
    reload_tx: mpsc::Sender<ReloadRequest>,
    override_tx: mpsc::Sender<OverrideCommand>,
    characterization_tx: mpsc::Sender<CharacterizationCommand>,
) -> Result<(), IpcError> {
    let mut transport = UnixTransport::new(stream);
    loop {
        let frame = match transport.recv_frame().await {
            Ok(frame) => frame,
            Err(IpcError::ConnectionClosed) => return Ok(()),
            Err(err) => return Err(err),
        };

        let response = match serde_json::from_slice::<Request>(&frame) {
            Ok(request) => {
                handle_request(
                    request,
                    &state,
                    &config_toml,
                    &reload_tx,
                    &override_tx,
                    &characterization_tx,
                )
                .await
            }
            Err(err) => Response::Error {
                message: format!("malformed request: {err}"),
            },
        };
        transport
            .send_frame(&serde_json::to_vec(&response)?)
            .await?;
    }
}

/// Apply the IPC socket's permissions: mode `0660`, group-owned by `smartfans`
/// when that group exists. Best-effort — failures are logged, not fatal.
fn set_socket_permissions(path: &Path) {
    if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660)) {
        tracing::warn!(error = %err, "failed to set ipc socket mode");
    }
    match lookup_group_gid("smartfans") {
        Some(gid) => chown_to_gid(path, gid),
        None => tracing::debug!("group 'smartfans' not found; leaving ipc socket group unchanged",),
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
fn chown_to_gid(path: &Path, gid: u32) {
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path; a `uid` of `u32::MAX`
    // (`(uid_t)-1`) tells `chown` to leave the owning user unchanged.
    let rc = unsafe { libc::chown(c_path.as_ptr(), u32::MAX, gid) };
    if rc != 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "failed to set ipc socket group",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::GroupId;

    const VALID_CONFIG: &str = r#"
[sensor_aliases]
cpu = "k10temp:Tctl"
[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 255
slew_normal = 2.0
slew_emergency = 50.0
dwell_secs = 30
[[rule]]
sensor = "cpu"
target_c = 75.0
ceiling_c = 90.0
hysteresis_c = 2.0
primary = "front"
"#;

    /// Build the shared handler inputs with one known fan group, "front".
    #[allow(clippy::type_complexity)] // a bundle of test fixtures
    fn fixtures() -> (
        RwLock<DaemonState>,
        RwLock<String>,
        mpsc::Sender<ReloadRequest>,
        mpsc::Receiver<ReloadRequest>,
        mpsc::Sender<OverrideCommand>,
        mpsc::Receiver<OverrideCommand>,
        mpsc::Sender<CharacterizationCommand>,
        mpsc::Receiver<CharacterizationCommand>,
    ) {
        let mut daemon_state = DaemonState::default();
        daemon_state.commands.insert(GroupId::from("front"), 0.5);
        let (reload_tx, reload_rx) = mpsc::channel(4);
        let (override_tx, override_rx) = mpsc::channel(4);
        let (characterization_tx, characterization_rx) = mpsc::channel(4);
        (
            RwLock::new(daemon_state),
            RwLock::new(VALID_CONFIG.to_owned()),
            reload_tx,
            reload_rx,
            override_tx,
            override_rx,
            characterization_tx,
            characterization_rx,
        )
    }

    #[tokio::test]
    async fn get_state_returns_the_shared_state() {
        let (state, toml, reload_tx, _rr, override_tx, _or, characterization_tx, _cr) = fixtures();
        let response = handle_request(
            Request::GetState,
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        match response {
            Response::State(returned) => {
                assert!(returned.commands.contains_key(&GroupId::from("front")));
            }
            other => panic!("expected State, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn get_config_returns_the_toml_text() {
        let (state, toml, reload_tx, _rr, override_tx, _or, characterization_tx, _cr) = fixtures();
        let response = handle_request(
            Request::GetConfig,
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert_eq!(
            response,
            Response::Config {
                toml: VALID_CONFIG.to_owned(),
            },
        );
    }

    #[tokio::test]
    async fn set_config_validates_and_enqueues_a_reload() {
        let (state, toml, reload_tx, mut reload_rx, override_tx, _or, characterization_tx, _cr) =
            fixtures();
        let response = handle_request(
            Request::SetConfig {
                toml: VALID_CONFIG.to_owned(),
            },
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert_eq!(response, Response::Ok);
        let queued = reload_rx.try_recv().expect("reload queued");
        assert!(matches!(queued.source, ReloadSource::Inline(_)));
    }

    #[tokio::test]
    async fn set_config_rejects_invalid_toml() {
        let (state, toml, reload_tx, _rr, override_tx, _or, characterization_tx, _cr) = fixtures();
        let response = handle_request(
            Request::SetConfig {
                toml: "this is not = valid".to_owned(),
            },
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert!(matches!(response, Response::Error { .. }));
    }

    #[tokio::test]
    async fn reload_enqueues_a_from_disk_request() {
        let (state, toml, reload_tx, mut reload_rx, override_tx, _or, characterization_tx, _cr) =
            fixtures();
        let response = handle_request(
            Request::Reload,
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert_eq!(response, Response::Ok);
        assert!(matches!(
            reload_rx.try_recv().expect("reload queued").source,
            ReloadSource::FromDisk,
        ));
    }

    #[tokio::test]
    async fn override_of_known_group_is_enqueued() {
        let (state, toml, reload_tx, _rr, override_tx, mut override_rx, characterization_tx, _cr) =
            fixtures();
        let response = handle_request(
            Request::Override {
                group: GroupId::from("front"),
                duty_fraction: Some(0.7),
                timeout_secs: Some(60),
            },
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert_eq!(response, Response::Ok);
        let command = override_rx.try_recv().expect("override queued");
        assert_eq!(command.group, GroupId::from("front"));
        assert_eq!(command.duty_fraction, Some(0.7));
    }

    #[tokio::test]
    async fn override_of_unknown_group_is_rejected() {
        let (state, toml, reload_tx, _rr, override_tx, _or, characterization_tx, _cr) = fixtures();
        let response = handle_request(
            Request::Override {
                group: GroupId::from("ghost"),
                duty_fraction: Some(0.5),
                timeout_secs: None,
            },
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert!(matches!(response, Response::Error { .. }));
    }

    #[tokio::test]
    async fn reload_is_rejected_while_characterizing() {
        let (state, toml, reload_tx, _rr, override_tx, _or, characterization_tx, _cr) = fixtures();
        // Stamp the state as if a job is in progress.
        state.write().await.characterization = Some(crate::ipc::CharacterizationSnapshot {
            groups: vec![GroupId::from("front")],
            current_step: 0,
            total_steps: 3,
            current_duty_fraction: 0.3,
            seconds_remaining_in_step: 60,
            csv_path: std::path::PathBuf::from("/tmp/x.csv"),
        });
        let response = handle_request(
            Request::Reload,
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert!(matches!(response, Response::Error { .. }));
    }

    #[tokio::test]
    async fn cancel_characterization_enqueues_a_cancel() {
        let (state, toml, reload_tx, _rr, override_tx, _or, characterization_tx, mut cr) =
            fixtures();
        let response = handle_request(
            Request::CancelCharacterization,
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        assert_eq!(response, Response::Ok);
        assert!(matches!(
            cr.try_recv().expect("cancel queued"),
            CharacterizationCommand::Cancel,
        ));
    }

    #[tokio::test]
    async fn get_characterization_status_reports_no_job_when_idle() {
        let (state, toml, reload_tx, _rr, override_tx, _or, characterization_tx, _cr) = fixtures();
        let response = handle_request(
            Request::GetCharacterizationStatus,
            &state,
            &toml,
            &reload_tx,
            &override_tx,
            &characterization_tx,
        )
        .await;
        match response {
            Response::CharacterizationStatus { running, .. } => assert!(!running),
            other => panic!("expected CharacterizationStatus, got {other:?}"),
        }
    }
}
