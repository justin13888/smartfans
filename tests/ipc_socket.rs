//! Integration test: `IpcServer` and `IpcClient` over a real Unix socket.

use std::path::{Path, PathBuf};
use std::time::Duration;

use smartfans::ipc::{Command, Feed, IpcClient, IpcServer, UnixTransport};
use smartfans::testkit::sample_state;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Start a server on a temporary socket; return its socket path, a shutdown
/// token, the control loop's inbox, and the temp dir (kept alive).
async fn spawn_server() -> (
    PathBuf,
    CancellationToken,
    mpsc::Receiver<Command>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("smartfansd.sock");

    let feed = Feed::new(
        smartfans::Health::default(),
        "# integration config",
        std::path::Path::new("config.toml"),
    );
    feed.publish(sample_state());
    let (commands, inbox) = mpsc::channel(16);

    let token = CancellationToken::new();
    let server = IpcServer::new(socket.clone(), feed, commands);
    let server_token = token.clone();
    tokio::spawn(async move {
        let _ = server.run(server_token).await;
    });
    (socket, token, inbox, dir)
}

/// Connect to `socket`, retrying briefly while the server binds.
async fn connect(socket: &Path) -> IpcClient<UnixTransport> {
    for _ in 0..40 {
        if let Ok(client) = IpcClient::connect(socket, "test").await {
            return client;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("server never started accepting connections");
}

#[tokio::test]
async fn get_state_round_trips_over_a_socket() {
    let (socket, token, _reload_rx, _dir) = spawn_server().await;
    let mut client = connect(&socket).await;

    let (state, _) = client.get_state().await.expect("get_state");
    assert_eq!(state, sample_state());

    token.cancel();
}

#[tokio::test]
async fn reload_reaches_the_daemon() {
    let (socket, token, mut inbox, _dir) = spawn_server().await;
    let mut client = connect(&socket).await;

    let control_loop = async {
        match inbox.recv().await {
            Some(Command::Reload { reply, .. }) => reply.send(Ok(())).expect("reply"),
            other => panic!("expected a reload, got {other:?}"),
        }
    };
    let (reloaded, ()) = tokio::join!(client.reload(), control_loop);
    reloaded.expect("reload");

    token.cancel();
}

#[tokio::test]
async fn two_clients_are_served_concurrently() {
    let (socket, token, _reload_rx, _dir) = spawn_server().await;
    let mut first = connect(&socket).await;
    let mut second = connect(&socket).await;

    let a = first.get_state().await.expect("first get_state");
    let b = second.get_state().await.expect("second get_state");
    assert_eq!(a, b);

    token.cancel();
}

#[tokio::test]
async fn server_survives_a_client_disconnecting() {
    let (socket, token, _reload_rx, _dir) = spawn_server().await;

    // A client that connects and drops without sending anything.
    drop(connect(&socket).await);

    // The server keeps serving: a fresh client still works.
    let mut client = connect(&socket).await;
    client
        .get_state()
        .await
        .expect("get_state after disconnect");

    token.cancel();
}

#[tokio::test]
async fn a_client_over_the_limit_is_told_why() {
    let (socket, token, _inbox, _dir) = spawn_server().await;
    let mut clients = vec![connect(&socket).await];
    let refused = loop {
        match IpcClient::connect(&socket, "test").await {
            Ok(client) => clients.push(client),
            Err(error) => break error.to_string(),
        }
        assert!(clients.len() < 100, "there is no limit");
    };
    assert!(refused.contains("already serves"), "{refused}");
    token.cancel();
}
