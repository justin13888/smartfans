//! A state with a bit of everything, for tests of what clients show.

use crate::ipc::{
    CoolingState, DaemonState, DecidedBy, GroupState, Motion, PinnedState, ReloadOutcome,
    SensorState,
};
use crate::types::{GroupId, SensorId};

/// A busy CPU, a disk that cannot be read, a fan that is speeding up and one
/// that somebody pinned.
#[must_use]
pub fn sample_state() -> DaemonState {
    const NOW: u64 = 1_700_000_000_250;
    let cools = |sensor: &str, weight, demand| CoolingState {
        sensor: sensor.to_owned(),
        weight,
        demand,
        urgent: false,
    };
    DaemonState {
        tick: 42,
        at_ms: NOW,
        interval_ms: 1_000,
        observing: false,
        sensors: vec![
            SensorState {
                name: "cpu".to_owned(),
                id: SensorId::from("k10temp:Tctl"),
                value: Some(81.5),
                steady: Some(79.0),
                target: 70.0,
                ceiling: 87.0,
                limit: 95.0,
                misses: 0,
                read_at_ms: Some(NOW),
            },
            SensorState {
                name: "disk".to_owned(),
                id: SensorId::from("nvme@S\"1\":Composite"),
                value: None,
                steady: Some(40.0),
                target: 58.0,
                ceiling: 75.0,
                limit: 83.0,
                misses: 2,
                read_at_ms: None,
            },
        ],
        groups: vec![
            GroupState {
                id: GroupId::from("front"),
                duty: 0.5,
                goal: 0.625,
                decided_by: DecidedBy::Controller,
                follows: Some("cpu".to_owned()),
                cools: vec![
                    cools("cpu", 1.0, Some(0.625)),
                    cools("disk", 1.0, Some(0.25)),
                ],
                motion: Motion::Rising,
                rest_secs: 0,
                floor: 0.25,
                ceiling: 1.0,
                rpm: Some(900),
                has_tach: true,
                simulated: false,
                pinned: None,
            },
            GroupState {
                id: GroupId::from("rear"),
                duty: 0.25,
                goal: 0.25,
                decided_by: DecidedBy::Pin,
                follows: None,
                cools: vec![cools("cpu", 0.5, Some(0.4375))],
                motion: Motion::Resting,
                rest_secs: 0,
                floor: 0.25,
                ceiling: 1.0,
                rpm: None,
                has_tach: false,
                simulated: false,
                pinned: Some(PinnedState {
                    duty: 0.25,
                    secs_left: 600,
                    suspended: false,
                }),
            },
        ],
        characterization: None,
        config_in_file: true,
        last_reload: Some(ReloadOutcome {
            accepted: true,
            timestamp_ms: 1_699_999_000_000,
        }),
        csv_path: None,
    }
}
