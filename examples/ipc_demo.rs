//! Example: an IPC server and client exchanging messages over a Unix socket.
//!
//! ```text
//! cargo run --example ipc_demo
//! ```
//!
//! Starts an `IpcServer` on a temporary socket, connects an `IpcClient`, and
//! round-trips `GetState`, `GetConfig`, and `Reload`.

use std::sync::Arc;
use std::time::Duration;

use smartfans::ipc::{DaemonState, IpcClient, IpcServer};
use smartfans::types::GroupId;
use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let dir = std::env::temp_dir().join("smartfans-ipc-demo");
    std::fs::create_dir_all(&dir)?;
    let socket = dir.join("sock");

    let mut daemon_state = DaemonState::default();
    daemon_state
        .commands
        .insert(GroupId::from("front_intake"), 0.5);
    let state = Arc::new(RwLock::new(daemon_state));
    let config_toml = Arc::new(RwLock::new("# demo config\n".to_owned()));
    let (reload_tx, mut reload_rx) = mpsc::channel(8);
    let (override_tx, _override_rx) = mpsc::channel(8);
    let (characterization_tx, _characterization_rx) = mpsc::channel(8);

    let server = IpcServer::new(
        socket.clone(),
        state,
        config_toml,
        reload_tx,
        override_tx,
        characterization_tx,
    );
    let token = CancellationToken::new();
    let server_token = token.clone();
    let handle = tokio::spawn(async move { server.run(server_token).await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut client = IpcClient::connect(&socket).await?;
    let snapshot = client.get_state().await?;
    println!("GetState  → {} fan group(s)", snapshot.commands.len());
    println!("GetConfig → {:?}", client.get_config().await?.trim());
    client.reload().await?;
    println!(
        "Reload    → daemon received: {}",
        reload_rx.try_recv().is_ok()
    );

    token.cancel();
    handle.await??;
    println!("server shut down cleanly");
    Ok(())
}
