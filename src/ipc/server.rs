//! The daemon's end of the socket.

use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::net::UnixListener;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::health::{HealthReport, Severity};

use crate::telemetry::History;
use crate::tuning::TuningReport;

use super::transport::{Transport, UnixTransport};
use super::{
    CharacterizationStartParams, Command, DaemonState, Feed, IpcError, KEEP_ALIVE, PROTOCOL,
    ReloadSource, Reply, Request, Response, Update, Welcome,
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

/// Listens on a Unix-domain socket and serves clients.
pub struct IpcServer {
    /// Filesystem path of the listening socket.
    socket_path: PathBuf,
    /// What clients are told.
    feed: Feed,
    /// The control loop's inbox.
    commands: mpsc::Sender<Command>,
}

impl IpcServer {
    /// Construct an IPC server (does not bind the socket yet).
    #[must_use]
    pub fn new(socket_path: PathBuf, feed: Feed, commands: mpsc::Sender<Command>) -> Self {
        Self {
            socket_path,
            feed,
            commands,
        }
    }

    /// Serve clients until `shutdown` fires. If the socket cannot be opened,
    /// say so and keep trying.
    pub async fn run(self, shutdown: CancellationToken) {
        while let Err(error) = self.serve(&shutdown).await {
            self.feed.health().raise(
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
        self.feed.health().check(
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
                        let transport = UnixTransport::with_limit(stream, MAX_REQUEST_SIZE);
                        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                            self.turn_away(transport).await;
                            continue;
                        };
                        let serving =
                            serve_connection(transport, self.feed.clone(), self.commands.clone());
                        tokio::spawn(async move {
                            let _slot = slot;
                            match serving.await {
                                Ok(()) | Err(IpcError::ConnectionClosed) => {}
                                Err(error) => {
                                    tracing::warn!("a client's connection failed: {error}");
                                }
                            }
                        });
                    }
                    Err(err) => {
                        let text = format!("Could not accept a client: {err}");
                        self.feed.health().note(Severity::Warning, text);
                        // Out of descriptors, most likely; do not spin on it.
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                },
            }
        }

        remove_socket(&self.socket_path)?;
        Ok(())
    }

    /// Tell a client that there are too many.
    async fn turn_away(&self, mut transport: UnixTransport) {
        let message = format!("smartfansd already serves {MAX_CONNECTIONS} clients. Close some");
        self.feed.health().note(
            Severity::Warning,
            format!("Turned a client away: {MAX_CONNECTIONS} are connected"),
        );
        // A new socket's buffer is empty, so this does not wait for the client.
        // If it left already, it does not need to know.
        drop(send(&mut transport, &Response::Error { message }).await);
    }
}

/// Answer one request.
///
/// Its only side effects go through the control loop.
async fn answer(request: Request, feed: &Feed, commands: &mpsc::Sender<Command>) -> Response {
    let started = match request {
        Request::Hello { .. } | Request::Subscribe { .. } => {
            let message = "this message is out of place".to_owned();
            return Response::Error { message };
        }
        Request::GetState => {
            return Response::State {
                state: Box::new(DaemonState::clone(&feed.state())),
                health: HealthReport::clone(&feed.health().report()),
            };
        }
        Request::GetTuning => {
            let tuning = TuningReport::clone(&feed.tuning().borrow().0);
            return Response::Tuning { tuning };
        }
        Request::GetConfig => {
            let toml = feed.config().to_string();
            return Response::Config { toml };
        }
        Request::SetConfig { toml } => {
            let source = ReloadSource::Inline(toml);
            ask(commands, |reply| Command::Reload { source, reply }).await
        }
        Request::Reload => {
            let source = ReloadSource::FromDisk;
            ask(commands, |reply| Command::Reload { source, reply }).await
        }
        Request::Override {
            group,
            duty_fraction,
            timeout_secs,
        } => {
            let command = |reply| Command::Override {
                group,
                duty_fraction,
                timeout_secs,
                reply,
            };
            ask(commands, command).await
        }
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
            let command = |reply| Command::StartCharacterization { params, reply };
            match ask(commands, command).await {
                Ok(job) => {
                    return Response::CharacterizationStarted {
                        csv_path: job.csv_path,
                        total_secs: job.total_secs,
                    };
                }
                Err(message) => Err(message),
            }
        }
        Request::CancelCharacterization => {
            let sent = commands.send(Command::CancelCharacterization).await;
            sent.map_err(|_| SHUTTING_DOWN.to_owned())
        }
    };
    match started {
        Ok(()) => Response::Ok,
        Err(message) => Response::Error { message },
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

/// Serve one client until it leaves.
///
/// # Errors
///
/// Returns [`IpcError`] if the client misbehaves or the connection breaks.
pub async fn serve_connection<T: Transport>(
    mut transport: T,
    feed: Feed,
    commands: mpsc::Sender<Command>,
) -> Result<(), IpcError> {
    let Some(hello) = receive(&mut transport).await? else {
        return Ok(());
    };
    if let Err(message) = check_hello(&hello) {
        return send(&mut transport, &Response::Error { message }).await;
    }
    let welcome = Response::Welcome(Welcome {
        protocol: PROTOCOL,
        version: crate::VERSION.to_owned(),
        started_ms: feed.started_ms(),
    });
    send(&mut transport, &welcome).await?;

    while let Some(frame) = receive(&mut transport).await? {
        let response = match serde_json::from_slice(&frame) {
            Ok(Request::Subscribe { history_secs }) => {
                return stream(transport, &feed, history_secs).await;
            }
            Ok(request) => answer(request, &feed, &commands).await,
            Err(error) => Response::Error {
                message: format!("smartfansd {} does not know this: {error}", crate::VERSION),
            },
        };
        send(&mut transport, &response).await?;
    }
    Ok(())
}

/// Check that a client's first message makes it one this daemon can talk to.
fn check_hello(frame: &[u8]) -> Result<(), String> {
    let ours = crate::VERSION;
    let advice = "Install the same version of both, then restart smartfansd";
    match serde_json::from_slice(frame) {
        Ok(Request::Hello { protocol, .. }) if protocol == PROTOCOL => Ok(()),
        Ok(Request::Hello { protocol, client }) => Err(format!(
            "{client} speaks protocol {protocol}, but smartfansd {ours} speaks {PROTOCOL}. {advice}"
        )),
        _ => Err(format!(
            "This client did not say hello, so it is not made for smartfansd {ours}. {advice}"
        )),
    }
}

/// Send a subscriber everything that happens until it leaves.
///
/// Health has its own channel because the control loop may be what is stuck. A
/// client that reads slowly gets the newest state when it is ready, and misses
/// those in between.
async fn stream<T: Transport>(
    mut transport: T,
    feed: &Feed,
    history_secs: u32,
) -> Result<(), IpcError> {
    let (mut states, mut reports) = (feed.subscribe(), feed.health().subscribe());
    let mut tunings = feed.tuning();
    let (tuning, day) = tunings.borrow_and_update().clone();
    let mut update = Update::Snapshot {
        state: Box::new(DaemonState::clone(&states.borrow_and_update())),
        health: HealthReport::clone(&reports.borrow_and_update()),
        history: feed.history(history_secs),
        day: Box::new(History::clone(&day)),
        tuning: Box::new(TuningReport::clone(&tuning)),
    };
    loop {
        send(&mut transport, &update).await?;
        update = tokio::select! {
            Ok(()) = states.changed() => Update::Tick {
                state: Box::new(DaemonState::clone(&states.borrow_and_update())),
            },
            Ok(()) = reports.changed() => Update::Health {
                health: HealthReport::clone(&reports.borrow_and_update()),
            },
            Ok(()) = tunings.changed() => Update::Tuning {
                tuning: TuningReport::clone(&tunings.borrow_and_update().0),
            },
            () = tokio::time::sleep(KEEP_ALIVE) => Update::Alive,
            // It has nothing more to say, so it left or is confused.
            _ = transport.recv_frame() => return Ok(()),
        };
    }
}

/// The next message, or `None` if the client left or has been idle too long.
async fn receive<T: Transport>(transport: &mut T) -> Result<Option<Vec<u8>>, IpcError> {
    match tokio::time::timeout(IDLE_TIMEOUT, transport.recv_frame()).await {
        Ok(Ok(frame)) => Ok(Some(frame)),
        Ok(Err(IpcError::ConnectionClosed)) | Err(_) => Ok(None),
        Ok(Err(error)) => Err(error),
    }
}

/// Send a message, unless the client does not read it in time.
async fn send<T: Transport>(transport: &mut T, message: &impl Serialize) -> Result<(), IpcError> {
    let message = serde_json::to_vec(message)?;
    let sent = tokio::time::timeout(IDLE_TIMEOUT, transport.send_frame(&message));
    match sent.await {
        // Leaving in the middle is normal.
        Ok(Err(IpcError::Io(error))) if error.kind() == ErrorKind::BrokenPipe => {
            Err(IpcError::ConnectionClosed)
        }
        Ok(sent) => sent,
        Err(_) => Err(IpcError::Silent),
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
    use crate::health::Health;
    use crate::ipc::{InMemoryTransport, IpcClient};

    /// A connection to a server with this feed, and the control loop's inbox.
    fn connect(feed: &Feed) -> (InMemoryTransport, mpsc::Receiver<Command>) {
        let (client, server) = InMemoryTransport::pair();
        let (commands, inbox) = mpsc::channel(1);
        tokio::spawn(serve_connection(server, feed.clone(), commands));
        (client, inbox)
    }

    fn feed() -> Feed {
        Feed::new(Health::default(), "active")
    }

    fn tick(feed: &Feed, tick: u64) {
        let state = DaemonState {
            tick,
            at_ms: tick * 1_000,
            ..DaemonState::default()
        };
        feed.publish(state);
    }

    /// Say something first and return the answer.
    async fn opening(message: &[u8]) -> String {
        let (mut client, _inbox) = connect(&feed());
        client.send_frame(message).await.expect("send");
        let answer = client.recv_frame().await.expect("answer");
        assert!(client.recv_frame().await.is_err(), "it hangs up");
        String::from_utf8(answer).expect("text")
    }

    #[tokio::test]
    async fn a_mismatch_names_both_versions_and_the_fix() {
        let newer = br#"{"type":"hello","protocol":9,"client":"smartfansctl 7.0"}"#;
        let answer = opening(newer).await;
        for part in [
            "smartfansctl 7.0 speaks protocol 9",
            crate::VERSION,
            "Install",
        ] {
            assert!(answer.contains(part), "{answer}");
        }
    }

    #[tokio::test]
    async fn a_client_from_before_versions_is_told_so() {
        assert!(
            opening(br#"{"type":"get_state"}"#)
                .await
                .contains("Install")
        );
    }

    #[tokio::test]
    async fn a_request_it_does_not_know_is_an_error_but_not_the_end() {
        let (client, _inbox) = connect(&feed());
        let mut transport = IpcClient::hello(client, "test")
            .await
            .expect("hello")
            .into_inner();
        for _ in 0..2 {
            transport
                .send_frame(br#"{"type":"dance"}"#)
                .await
                .expect("send");
            let answer = transport.recv_frame().await.expect("answer");
            assert!(String::from_utf8_lossy(&answer).contains("does not know"));
        }
    }

    #[tokio::test]
    async fn a_reload_reports_what_the_control_loop_decided() {
        let (client, mut inbox) = connect(&feed());
        let mut client = IpcClient::hello(client, "test").await.expect("hello");
        tokio::spawn(async move {
            for outcome in [Ok(()), Err("no such sensor".to_owned())] {
                let Some(Command::Reload { reply, .. }) = inbox.recv().await else {
                    panic!("expected a reload");
                };
                reply.send(outcome).expect("reply");
            }
        });
        client.reload().await.expect("accepted");
        let rejected = client.set_config("new".to_owned()).await;
        assert_eq!(
            rejected.expect_err("rejected").to_string(),
            "no such sensor"
        );
        assert!(client.reload().await.is_err(), "the loop is gone");
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscriber_gets_everything_that_happens() {
        let feed = feed();
        tick(&feed, 1);
        tick(&feed, 2);
        let (client, _inbox) = connect(&feed);
        let client = IpcClient::hello(client, "test").await.expect("hello");
        let mut updates = client.subscribe(60).await.expect("subscribe");
        let Update::Snapshot { state, history, .. } = updates.next().await.expect("first") else {
            panic!("expected a snapshot");
        };
        assert_eq!((state.tick, history.times_ms), (2, vec![1_000, 2_000]));

        tick(&feed, 3);
        let next = updates.next().await.expect("tick");
        assert!(matches!(next, Update::Tick { state } if state.tick == 3));

        // The control loop hangs, but what the monitor finds still arrives.
        feed.health()
            .raise("k", Severity::Critical, "stuck", "wait");
        let next = updates.next().await.expect("health");
        assert!(matches!(next, Update::Health { health } if health.problems.len() == 1));
        assert_eq!(updates.next().await.expect("alive"), Update::Alive);
    }

    #[tokio::test]
    async fn a_slow_subscriber_skips_ticks_and_delays_nobody() {
        let feed = feed();
        let (client, _inbox) = connect(&feed);
        let client = IpcClient::hello(client, "test").await.expect("hello");
        let mut updates = client.subscribe(0).await.expect("subscribe");
        updates.next().await.expect("snapshot");
        for n in 1..=1_000 {
            tick(&feed, n);
        }
        let next = updates.next().await.expect("tick");
        assert!(matches!(next, Update::Tick { state } if state.tick == 1_000));
    }
}
