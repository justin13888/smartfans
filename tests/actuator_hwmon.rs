//! Integration test: actuator implementations against a fake hwmon tree.

use std::fs;

use smartfans::actuator::{Actuator, ActuatorEvent, RealHwmonActuator, RecordingActuator};
use smartfans::testkit::FakeSysfs;
use smartfans::types::{DutyCycle, PwmChannel};

#[test]
fn mini_control_loop_records_calls_and_restores_hardware() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tree = FakeSysfs::create(dir.path()).expect("tree");
    let chip = tree.add_chip("nct6798").expect("chip");
    chip.add_pwm(1, 0, 5).expect("pwm");
    chip.add_fan(1, 1_000).expect("fan");
    let channel = PwmChannel::new(chip.dir(), 1);

    let inner = RealHwmonActuator::new(dir.path().join("run/originals.json")).expect("actuator");
    let actuator = RecordingActuator::new(inner);

    actuator.take_control(&channel).expect("take control");
    for tick in 0_u8..5 {
        actuator
            .set_duty(&channel, DutyCycle(60 + tick * 10))
            .expect("set duty");
    }
    actuator.release_all();

    let log = actuator.into_log();
    let take_controls = log
        .iter()
        .filter(|e| matches!(e, ActuatorEvent::TakeControl { .. }))
        .count();
    let set_duties = log
        .iter()
        .filter(|e| matches!(e, ActuatorEvent::SetDuty { .. }))
        .count();
    let release_all_calls = log
        .iter()
        .filter(|e| matches!(e, ActuatorEvent::ReleaseAll { .. }))
        .count();
    assert_eq!((take_controls, set_duties, release_all_calls), (1, 5, 1));

    // The last duty written reached the sysfs file...
    assert_eq!(
        fs::read_to_string(channel.pwm_path())
            .expect("read pwm")
            .trim(),
        "100",
    );
    // ...and the channel was restored to its original control mode.
    assert_eq!(
        fs::read_to_string(channel.enable_path())
            .expect("read enable")
            .trim(),
        "5",
    );
}

#[test]
fn originals_file_survives_a_simulated_crash() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tree = FakeSysfs::create(dir.path()).expect("tree");
    let chip = tree.add_chip("nct6798").expect("chip");
    chip.add_pwm(2, 50, 5).expect("pwm");
    let channel = PwmChannel::new(chip.dir(), 2);
    let originals = dir.path().join("run/originals.json");

    // A process takes control, then is lost without releasing.
    {
        let actuator = RealHwmonActuator::new(&originals).expect("actuator");
        actuator.take_control(&channel).expect("take control");
    }
    assert!(originals.exists());

    // A supervisor process recovers the originals and restores the hardware.
    let supervisor = RealHwmonActuator::new(&originals).expect("actuator");
    supervisor.release_all();
    assert_eq!(
        fs::read_to_string(channel.enable_path())
            .expect("read enable")
            .trim(),
        "5",
    );
    assert!(!originals.exists());
}
