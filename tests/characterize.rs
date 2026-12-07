//! Integration test: characterization mode end-to-end via the IPC layer.
//!
//! Wires a `FakeDaemon` to a real `IpcClient`, exercises the new wire types
//! (`StartCharacterization`, `GetCharacterizationStatus`, `CancelCharacterization`),
//! and round-trips the response shapes the daemon sends back.

use std::path::PathBuf;

use smartfans::ipc::{
    CharacterizationSnapshot, DaemonState, InMemoryTransport, IpcClient, Response,
};
use smartfans::testkit::FakeDaemon;
use smartfans::types::GroupId;

#[tokio::test]
async fn start_characterization_round_trips_the_response() {
    let (client_side, server_side) = InMemoryTransport::pair();
    let daemon = FakeDaemon::new(DaemonState::default()).with_start_characterization_response(
        Response::CharacterizationStarted {
            csv_path: PathBuf::from("/tmp/characterize.csv"),
            total_secs: 600,
        },
    );
    tokio::spawn(daemon.serve(server_side));

    let mut client = IpcClient::new(client_side);
    let (path, total_secs) = client
        .start_characterization(
            vec![GroupId::from("front")],
            vec![0.3, 0.5, 0.7],
            120,
            None,
            None,
        )
        .await
        .expect("start_characterization");
    assert_eq!(path, PathBuf::from("/tmp/characterize.csv"));
    assert_eq!(total_secs, 600);
}

#[tokio::test]
async fn daemon_error_response_is_surfaced_as_a_typed_error() {
    let (client_side, server_side) = InMemoryTransport::pair();
    let daemon = FakeDaemon::new(DaemonState::default())
        .with_start_characterization_error("step 0.05 is below floor".to_owned());
    tokio::spawn(daemon.serve(server_side));

    let mut client = IpcClient::new(client_side);
    let err = client
        .start_characterization(
            vec![GroupId::from("front")],
            vec![0.05, 0.30],
            120,
            None,
            None,
        )
        .await
        .expect_err("should reject");
    assert!(err.to_string().contains("below floor"));
}

#[tokio::test]
async fn get_characterization_status_reports_idle_when_no_job() {
    let (client_side, server_side) = InMemoryTransport::pair();
    tokio::spawn(FakeDaemon::new(DaemonState::default()).serve(server_side));

    let mut client = IpcClient::new(client_side);
    let report = client.get_characterization_status().await.expect("status");
    assert!(!report.running);
    assert_eq!(report.current_step, None);
    assert_eq!(report.csv_path, None);
}

#[tokio::test]
async fn get_characterization_status_reports_running_job_fields() {
    let (client_side, server_side) = InMemoryTransport::pair();
    let state = DaemonState {
        characterization: Some(CharacterizationSnapshot {
            groups: vec![GroupId::from("front")],
            current_step: 2,
            total_steps: 5,
            current_duty_fraction: 0.55,
            seconds_remaining_in_step: 45,
            csv_path: PathBuf::from("/var/lib/smartfans/c.csv"),
        }),
        ..DaemonState::default()
    };
    tokio::spawn(FakeDaemon::new(state).serve(server_side));

    let mut client = IpcClient::new(client_side);
    let report = client.get_characterization_status().await.expect("status");
    assert!(report.running);
    assert_eq!(report.current_step, Some(2));
    assert!((report.current_duty_fraction.unwrap() - 0.55).abs() < f32::EPSILON);
    assert_eq!(report.seconds_remaining_in_step, Some(45));
    assert_eq!(
        report.csv_path,
        Some(PathBuf::from("/var/lib/smartfans/c.csv"))
    );
}

#[tokio::test]
async fn cancel_characterization_is_acknowledged() {
    let (client_side, server_side) = InMemoryTransport::pair();
    tokio::spawn(FakeDaemon::new(DaemonState::default()).serve(server_side));

    let mut client = IpcClient::new(client_side);
    client
        .cancel_characterization()
        .await
        .expect("cancel acknowledged");
}
