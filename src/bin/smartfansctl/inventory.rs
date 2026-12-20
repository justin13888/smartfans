//! `smartfansctl sensors` — what this machine offers to a configuration.

#![expect(
    clippy::let_underscore_must_use,
    reason = "writing to a String cannot fail"
)]

use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

use smartfans::hwmon::{Catalogue, Chip, HwmonError, attr};
use smartfans::sensor::{RealHwmonSource, SensorError, SensorSource as _, SensorSpec};

/// Describe every temperature sensor and PWM channel under `root`.
pub fn render(root: &Path) -> Result<String, SensorError> {
    let source = RealHwmonSource::new(root);
    let sensors = source.discover()?;
    let specs: Vec<_> = sensors
        .iter()
        .map(|s| SensorSpec::every_tick(s.id.as_str()))
        .collect();
    source.watch(&specs);
    let readings = source.read(Instant::now())?;

    let width = sensors
        .iter()
        .map(|s| s.id.as_str().len())
        .max()
        .unwrap_or(0);
    let mut out = String::from("Temperature sensors\n");
    for sensor in &sensors {
        let now = readings.get(&sensor.id).map_or_else(
            || "unreadable".to_owned(),
            |r| format!("{:.1}°C", r.value.0),
        );
        let crit = sensor
            .limits
            .crit
            .map_or_else(String::new, |crit| format!("  critical at {:.0}°C", crit.0));
        let _ = writeln!(out, "  {:<width$}  {now:>10}{crit}", sensor.id.as_str());
    }

    out.push_str("\nFan channels\n");
    let catalogue = Catalogue::scan(root)?;
    let mut none = true;
    for chip in catalogue.chips() {
        for index in chip.indices("pwm", "") {
            none = false;
            let _ = writeln!(
                out,
                "  {{ hwmon = \"{}\", pwm = {index} }}  {}",
                catalogue.reference(chip),
                describe_channel(chip, index)?,
            );
        }
    }
    if none {
        out.push_str("  none: no loaded driver exposes a PWM output\n");
    }
    Ok(out)
}

/// Duty, control mode, speed and writability of one PWM channel.
fn describe_channel(chip: &Chip, index: u8) -> Result<String, HwmonError> {
    let duty: u8 = attr::read(&chip.dir.join(format!("pwm{index}")))?;
    let mode = match attr::read::<u8>(&chip.dir.join(format!("pwm{index}_enable"))) {
        Ok(0) => "full speed",
        Ok(1) => "manual",
        Ok(_) => "firmware",
        Err(_) => "no mode control",
    };
    let rpm = attr::read::<u32>(&chip.dir.join(format!("fan{index}_input")))
        .map_or_else(|_| "no tachometer".to_owned(), |rpm| format!("{rpm} RPM"));
    let access = if chip.is_writable(&format!("pwm{index}")) {
        ""
    } else {
        ", read-only"
    };
    Ok(format!(
        "{:.0}%, {rpm}, {mode}{access}",
        f32::from(duty) / 2.55
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartfans::testkit::FakeSysfs;

    #[test]
    fn lists_sensors_and_channels_ready_to_paste() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::typical(dir.path()).expect("tree");
        let text = render(dir.path()).expect("render");
        assert!(text.contains("k10temp:Tctl"));
        assert!(text.contains("72.5°C"));
        assert!(text.contains("{ hwmon = \"nct6798\", pwm = 1 }  39%, 1100 RPM, firmware"));
    }

    #[test]
    fn says_so_when_nothing_is_controllable() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::create(dir.path()).expect("tree");
        assert!(
            render(dir.path())
                .expect("render")
                .contains("no loaded driver")
        );
    }
}
