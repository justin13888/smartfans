//! Waiting for hardware whose driver loads after the daemon starts.

use std::path::Path;
use std::time::Duration;

use tokio::time::{Instant, sleep};

use crate::config::{Config, ConfigError};
use crate::health::{Health, Severity};
use crate::hwmon::HwmonError;
use crate::sensor::SensorSource;

use super::{Absent, DaemonError, resolve_channels};

/// How often to look again.
const RETRY: Duration = Duration::from_secs(1);

/// Wait until every chip and sensor the configuration names is present, for at
/// most `daemon.hardware_wait_secs`.
///
/// A sensor still missing by then is only a warning: the safety monitor counts
/// it as failed, and the sensor source keeps looking for it. Without its PWM
/// chip, though, the daemon has nothing to do.
///
/// # Errors
///
/// Returns [`DaemonError`] if a PWM or tachometer chip never appears, or at
/// once if a reference is ambiguous, which waiting cannot fix.
pub async fn wait(
    config: &Config,
    hwmon_root: &Path,
    sensor: &dyn SensorSource,
    absent: Absent,
    health: &Health,
) -> Result<(), DaemonError> {
    let deadline = Instant::now() + Duration::from_secs(config.daemon.hardware_wait_secs.into());
    let mut reported = None;
    loop {
        let missing = match missing(config, hwmon_root, sensor, absent) {
            Ok(None) => return Ok(()),
            Ok(Some(error)) => DaemonError::from(error),
            Err(error @ DaemonError::Hwmon(HwmonError::ChipAmbiguous { .. })) => return Err(error),
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            return if let DaemonError::Config(_) = missing {
                health.note(
                    Severity::Warning,
                    format!("Starting although something is missing: {missing}"),
                );
                Ok(())
            } else {
                Err(missing)
            };
        }
        let message = missing.to_string();
        if reported.as_ref() != Some(&message) {
            health.note(Severity::Notice, format!("Waiting for hardware: {message}"));
            reported = Some(message);
        }
        sleep(RETRY).await;
    }
}

/// What is absent: an error for a chip, `Some` for a sensor.
fn missing(
    config: &Config,
    hwmon_root: &Path,
    sensor: &dyn SensorSource,
    absent: Absent,
) -> Result<Option<ConfigError>, DaemonError> {
    resolve_channels(config, hwmon_root, absent)?;
    Ok(config.validate_sensor_ids(&sensor.discover()?).err())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::sensor::RealHwmonSource;
    use crate::testkit::FakeSysfs;

    /// The minimal fixture, with a given wait.
    fn minimal(wait_secs: u32) -> Config {
        let toml = include_str!("../../tests/fixtures/config/valid/minimal.toml");
        config::parse(&format!(
            "[daemon]\nhardware_wait_secs = {wait_secs}\n{toml}"
        ))
        .expect("parse")
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_chip_is_waited_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        tree.add_chip("k10temp")
            .expect("chip")
            .add_temp(1, Some("Tctl"), 50_000)
            .expect("temp");
        let arrive = async {
            sleep(Duration::from_millis(2_500)).await;
            tree.add_chip("nct6799")
                .expect("chip")
                .add_pwm(3, 100, 5)
                .expect("pwm");
        };
        let source = RealHwmonSource::new(dir.path());
        let (config, started) = (minimal(60), Instant::now());
        let health = Health::default();
        let (outcome, ()) = tokio::join!(
            wait(&config, dir.path(), &source, Absent::Reject, &health),
            arrive
        );
        outcome.expect("found");
        assert_eq!(started.elapsed().as_secs(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_chip_that_never_arrives_is_an_error_naming_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = RealHwmonSource::new(dir.path());
        let error = wait(
            &minimal(5),
            dir.path(),
            &source,
            Absent::Reject,
            &Health::default(),
        )
        .await
        .expect_err("must fail");
        assert!(error.to_string().contains("nct6799"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_sensor_does_not_block_start_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        tree.add_chip("nct6799")
            .expect("chip")
            .add_pwm(3, 100, 5)
            .expect("pwm");
        let source = RealHwmonSource::new(dir.path());
        wait(
            &minimal(5),
            dir.path(),
            &source,
            Absent::Reject,
            &Health::default(),
        )
        .await
        .expect("starts anyway");
    }
}
