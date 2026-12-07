//! Example: the safety monitor's escalation logic under injected failures.
//!
//! ```text
//! cargo run --example safety_demo
//! ```
//!
//! Drives the pure `evaluate` step with a `FakeClock` and crafted heartbeats,
//! printing the escalation each scenario produces.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smartfans::actuator::MockActuator;
use smartfans::safety::{
    Clock, Escalation, FakeClock, Heartbeat, SafetyConfig, SafetyError, SafetyMonitor,
};
use smartfans::types::{Celsius, DutyCycle, GroupId, Rpm, SensorId};
use tokio_util::sync::CancellationToken;

fn report(scenario: &str, outcome: Option<(Escalation, SafetyError)>) {
    match outcome {
        Some((escalation, error)) => {
            println!("  {scenario}\n    -> {escalation:?}: {error}");
        }
        None => println!("  {scenario}\n    -> no escalation"),
    }
}

fn main() {
    let clock = FakeClock::new(Instant::now());
    let mut config = SafetyConfig::default();
    config
        .hard_limits
        .insert(SensorId::from("amdgpu:junction"), Celsius(100.0));
    let (monitor, _handle, _status) = SafetyMonitor::new(
        config,
        Arc::new(MockActuator::empty()),
        clock.clone(),
        8,
        CancellationToken::new(),
    );
    let no_stalls = HashMap::new();

    println!("Safety monitor escalation scenarios:\n");

    report(
        "healthy heartbeat",
        monitor.evaluate(
            &Heartbeat::empty(clock.now()),
            clock.now(),
            &no_stalls,
            None,
        ),
    );

    let mut failing = Heartbeat::empty(clock.now());
    failing
        .sensor_miss_counts
        .insert(SensorId::from("k10temp:Tctl"), 6);
    report(
        "6 consecutive sensor read failures",
        monitor.evaluate(&failing, clock.now(), &no_stalls, None),
    );

    let mut hot = Heartbeat::empty(clock.now());
    hot.sensor_values
        .insert(SensorId::from("amdgpu:junction"), Celsius(103.0));
    report(
        "GPU crossed its 100C hard limit",
        monitor.evaluate(&hot, clock.now(), &no_stalls, None),
    );

    let last_beat = clock.now();
    clock.advance(Duration::from_secs(30));
    report(
        "no heartbeat for 30 seconds",
        monitor.evaluate(&Heartbeat::empty(clock.now()), last_beat, &no_stalls, None),
    );

    let group = GroupId::from("front");
    let mut stalled = Heartbeat::empty(clock.now());
    stalled.tach_readings.insert(group.clone(), Some(Rpm(0)));
    stalled.current_duties.insert(group.clone(), DutyCycle(150));
    let mut stalls = HashMap::new();
    stalls.insert(group, Some(clock.now() - Duration::from_secs(60)));
    report(
        "stalled fan, but SafeHigh is already in force (monotone)",
        monitor.evaluate(&stalled, clock.now(), &stalls, Some(Escalation::SafeHigh)),
    );
}
