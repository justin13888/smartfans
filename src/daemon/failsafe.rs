//! Full speed without a daemon, for when the daemon has died.

use std::path::Path;

use crate::actuator::{self, Sysfs};
use crate::config;
use crate::hwmon::Catalogue;
use crate::types::PwmChannel;

use super::DaemonError;

/// Force every channel a dead daemon left under manual control to full speed.
///
/// The record of original settings says which those are, and is kept for the
/// next start to restore from. After a clean stop there is none, so nothing is
/// touched. If it is unreadable, the configuration says which channels to take.
///
/// # Errors
///
/// Returns the last failure, after trying every channel.
pub fn failsafe(record: &Path, config: &Path, hwmon_root: &Path) -> Result<(), DaemonError> {
    let channels = match actuator::recorded_channels(record) {
        Ok(channels) => channels,
        Err(error) => {
            tracing::error!("using the channels in the configuration instead: {error}");
            configured_channels(config, hwmon_root)?
        }
    };
    if channels.is_empty() {
        return Ok(());
    }
    let failures =
        actuator::drive_full_speed(&Sysfs, &channels, actuator::Patience::default().confirm);
    tracing::warn!(
        "forced {} of {} channels to full speed",
        channels.len() - failures.len(),
        channels.len(),
    );
    let mut outcome = Ok(());
    for (channel, error) in failures {
        tracing::error!("could not force {channel} to full speed: {error}");
        outcome = Err(error.into());
    }
    outcome
}

/// Every configured channel whose chip is present.
fn configured_channels(config: &Path, hwmon_root: &Path) -> Result<Vec<PwmChannel>, DaemonError> {
    let config = config::load(config)?;
    let catalogue = Catalogue::scan(hwmon_root)?;
    Ok(config
        .fan_groups
        .values()
        .flat_map(|group| &group.channels)
        .filter_map(|spec| match catalogue.find(&spec.hwmon_chip) {
            Ok(chip) => Some(PwmChannel::new(&chip.dir, spec.pwm_index)),
            Err(error) => {
                tracing::error!("a fan cannot be forced to full speed: {error}");
                None
            }
        })
        .collect())
}
