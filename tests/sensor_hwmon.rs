//! Integration test: [`RealHwmonSource`] against a fake hwmon sysfs tree.

use smartfans::sensor::{RealHwmonSource, SensorSource};
use smartfans::testkit::FakeSysfs;
use smartfans::types::{Celsius, SensorId};

#[test]
fn discovers_and_reads_a_typical_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    FakeSysfs::typical(dir.path()).expect("build tree");

    let source = RealHwmonSource::new(dir.path(), 0).expect("source");

    // k10temp (2) + amdgpu (3) + nvme (1) = 6 temperature sensors.
    let descriptors = source.discover().expect("discover");
    assert_eq!(descriptors.len(), 6);

    let readings = source.read().expect("read");
    assert_eq!(readings.len(), 6);
    assert_eq!(
        readings[&SensorId::from("k10temp:Tctl")].value,
        Celsius(72.5),
    );
    assert_eq!(
        readings[&SensorId::from("amdgpu:junction")].value,
        Celsius(62.0),
    );
    assert_eq!(
        readings[&SensorId::from("nvme:Composite")].value,
        Celsius(41.0),
    );
}

#[test]
fn read_reflects_an_updated_sensor_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tree = FakeSysfs::create(dir.path()).expect("tree");
    let chip = tree.add_chip("k10temp").expect("chip");
    chip.add_temp(1, Some("Tctl"), 55_000).expect("temp");

    let source = RealHwmonSource::new(dir.path(), 0).expect("source");
    assert_eq!(
        source.read().expect("read")[&SensorId::from("k10temp:Tctl")].value,
        Celsius(55.0),
    );

    chip.add_temp(1, Some("Tctl"), 83_000).expect("rewrite");
    assert_eq!(
        source.read().expect("read")[&SensorId::from("k10temp:Tctl")].value,
        Celsius(83.0),
    );
}
