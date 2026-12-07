//! Example: run the TUI against a `FakeDaemon` — no real daemon required.
//!
//! ```text
//! cargo run --example tui_fake
//! ```
//!
//! Serves a canned daemon state over an in-memory transport and runs the real
//! TUI against it. Press `q` to quit.

use smartfans::ipc::{DaemonState, InMemoryTransport, IpcClient, SensorSnapshot};
use smartfans::testkit::FakeDaemon;
use smartfans::tui::{App, run_app};
use smartfans::types::{GroupId, SensorId};

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let mut state = DaemonState::default();
    state.sensors.insert(
        SensorId::from("k10temp:Tctl"),
        SensorSnapshot {
            value: 78.3,
            timestamp_ms: 0,
        },
    );
    state.sensors.insert(
        SensorId::from("amdgpu:junction"),
        SensorSnapshot {
            value: 65.0,
            timestamp_ms: 0,
        },
    );
    state.commands.insert(GroupId::from("front_intake"), 0.50);
    state.commands.insert(GroupId::from("top_exhaust"), 0.40);
    state
        .smoothed_sensors
        .insert(SensorId::from("k10temp:Tctl"), 77.0);
    state
        .binding_rules
        .insert(GroupId::from("front_intake"), "cpu_tctl".to_owned());

    let (client_side, server_side) = InMemoryTransport::pair();
    tokio::spawn(
        FakeDaemon::new(state)
            .with_config("# fake configuration — edit me\n".to_owned())
            .serve(server_side),
    );

    let app = App::with_client(IpcClient::new(client_side));
    run_app(app).await?;
    Ok(())
}
