//! `smartfansd check-config` — what is wrong with a configuration before it is
//! put to use. Only reads.

use std::fmt;
use std::path::Path;

use crate::config::Config;
use crate::hwmon::Catalogue;
use crate::sensor::{self, RealHwmonSource, SensorDescriptor, SensorSource as _};

use super::DaemonError;

/// How a finding bears on running the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// As it should be.
    Good,
    /// Works, with less protection than it could have.
    Weak,
    /// The daemon would not run with this.
    Broken,
}

/// What was found, in the order of the configuration.
#[derive(Debug, Default)]
pub struct Report {
    /// Each finding and its verdict.
    pub findings: Vec<(Verdict, String)>,
}

impl Report {
    /// Whether the daemon would run.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.findings.iter().all(|(v, _)| *v != Verdict::Broken)
    }

    /// Add a finding.
    fn add(&mut self, verdict: Verdict, text: impl Into<String>) {
        self.findings.push((verdict, text.into()));
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (verdict, text) in &self.findings {
            let label = match verdict {
                Verdict::Good => "ok",
                Verdict::Weak => "warning",
                Verdict::Broken => "error",
            };
            writeln!(f, "{label:<8} {text}")?;
        }
        Ok(())
    }
}

/// Check a configuration that has already been validated, against the hardware
/// as well if given the root of an hwmon tree.
///
/// # Errors
///
/// Returns [`DaemonError`] if the hwmon tree itself cannot be read.
pub fn check(config: &Config, hwmon_root: Option<&Path>) -> Result<Report, DaemonError> {
    let mut report = Report::default();
    let sensors = match hwmon_root {
        Some(root) => {
            let sensors = RealHwmonSource::new(root).discover()?;
            check_sensors(config, &sensors, &mut report);
            check_channels(config, &Catalogue::scan(root)?, &mut report);
            sensors
        }
        None => Vec::new(),
    };
    for rule in &config.rules {
        let reported = sensor::find(&sensors, &rule.sensor_id).and_then(|s| s.limits.crit);
        if rule.hard_limit_c.is_none() && reported.is_none_or(|crit| crit.0 <= rule.ceiling_c.0) {
            let alias = &rule.sensor_alias;
            report.add(
                Verdict::Weak,
                format!("the rule for '{alias}' has no hard_limit_c"),
            );
        }
    }
    for (id, group) in &config.fan_groups {
        if group.tach_channel.is_none() {
            report.add(
                Verdict::Weak,
                format!("fan group '{id}' has no tach_channel, so a stalled fan goes unnoticed"),
            );
        }
    }
    Ok(report)
}

/// Look up every configured sensor.
fn check_sensors(config: &Config, available: &[SensorDescriptor], report: &mut Report) {
    for (alias, spec) in &config.sensors {
        let id = &spec.id;
        if sensor::find(available, id).is_some() {
            report.add(Verdict::Good, format!("sensor '{alias}' is {id}"));
        } else {
            report.add(Verdict::Broken, format!("sensor '{alias}': no {id} here"));
        }
    }
}

/// Look up every configured PWM channel and tachometer.
fn check_channels(config: &Config, catalogue: &Catalogue, report: &mut Report) {
    for (id, group) in &config.fan_groups {
        let pwm = group
            .channels
            .iter()
            .map(|spec| (&spec.hwmon_chip, format!("pwm{}", spec.pwm_index), true));
        let tach = group.tach_channel.iter().map(|spec| {
            (
                &spec.hwmon_chip,
                format!("fan{}_input", spec.fan_index),
                false,
            )
        });
        for (reference, file, written) in pwm.chain(tach) {
            let (verdict, text) = match catalogue.find(reference) {
                Err(error) => (Verdict::Broken, error.to_string()),
                Ok(chip) if !chip.dir.join(&file).exists() => {
                    (Verdict::Broken, format!("{reference} has no {file}"))
                }
                Ok(chip) if written && !chip.is_writable(&file) => {
                    (Verdict::Broken, format!("{reference}/{file} is read-only"))
                }
                Ok(_) => (Verdict::Good, format!("{reference}/{file}")),
            };
            report.add(verdict, format!("fan group '{id}': {text}"));
        }
    }
    let controllable = catalogue.chips().iter().any(|chip| {
        let mut channels = chip.indices("pwm", "").into_iter();
        channels.any(|index| chip.is_writable(&format!("pwm{index}")))
    });
    if !controllable {
        report.add(
            Verdict::Broken,
            "this machine has no controllable PWM output; the board's driver may not be loaded",
        );
    }
}
