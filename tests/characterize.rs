//! Characterization over the protocol, from a client's side.

use std::path::PathBuf;

use smartfans::ipc::DaemonState;
use smartfans::testkit::FakeDaemon;
use smartfans::types::GroupId;

#[tokio::test]
async fn starting_says_where_the_results_go_and_how_long_it_takes() {
    let mut client = FakeDaemon::new(DaemonState::default()).client().await;
    let (path, total_secs) = client
        .start_characterization(vec![GroupId::from("front")], vec![0.3, 0.5, 0.7], 120, None)
        .await
        .expect("start_characterization");
    assert_eq!(path, PathBuf::from("/tmp/characterize.csv"));
    assert_eq!(total_secs, 600);
    client.cancel_characterization().await.expect("cancel");
}

#[tokio::test]
async fn a_rejected_job_says_why() {
    let daemon = FakeDaemon::new(DaemonState::default()).refusing("step 0.05 is below floor");
    let mut client = daemon.client().await;
    let err = client
        .start_characterization(vec![GroupId::from("front")], vec![0.05, 0.30], 120, None)
        .await
        .expect_err("should reject");
    assert_eq!(err.to_string(), "step 0.05 is below floor");
}
