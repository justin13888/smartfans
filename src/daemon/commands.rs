//! Requests applied between ticks: reloads, overrides and calibration.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{self, Config, SensorConfig};
use crate::health::{Health, Severity};
use crate::ipc::{Command, ReloadOutcome, ReloadSource, Reply};
use crate::types::{GroupId, unix_millis_now};

use super::calibrate::CalibrationJob;
use super::loopctx::{ActiveOverride, LoopCtx};

/// How long an override lasts if its sender does not say.
const DEFAULT_OVERRIDE: Duration = Duration::from_secs(60 * 60);
/// The longest an override can last.
const MAX_OVERRIDE: Duration = Duration::from_secs(24 * 60 * 60);

/// Where configurations come from and what they are checked against.
pub(crate) struct ConfigSource {
    /// The configuration file.
    pub path: PathBuf,
    /// Root of the hwmon tree.
    pub hwmon_root: PathBuf,
}

/// Apply one command and answer whoever sent it.
pub(crate) fn apply(ctx: &mut LoopCtx, command: Command, source: &ConfigSource, now: Instant) {
    match command {
        Command::Reload {
            source: from,
            reply,
        } => {
            let from_file = from == ReloadSource::FromDisk;
            let outcome = reload(ctx, from, source);
            report_reload(&ctx.health, &outcome, from_file);
            if outcome.is_ok() {
                ctx.config_in_file = from_file;
            }
            ctx.last_reload = Some(ReloadOutcome {
                accepted: outcome.is_ok(),
                timestamp_ms: unix_millis_now(),
            });
            answer(reply, outcome);
        }
        Command::Override {
            group,
            duty_fraction,
            timeout_secs,
            reply,
        } => {
            let outcome = set_override(ctx, group, duty_fraction, timeout_secs, now);
            answer(reply, outcome);
        }
        Command::Calibrate {
            groups,
            hold_secs,
            reply,
        } => {
            let job = calibrate(ctx, &groups, hold_secs, now);
            let outcome = job.map(|job| {
                let total = job.total().as_secs();
                let text = format!("Calibration started; it takes {} min", total.div_ceil(60));
                ctx.health.note(Severity::Notice, text);
                ctx.calibration = Some(job);
                total
            });
            answer(reply, outcome);
        }
        Command::CancelCalibration => {
            if let Some(job) = ctx.calibration.as_mut() {
                job.cancel();
            }
        }
    }
}

/// Plan a calibration, if it would tell anything.
fn calibrate(
    ctx: &LoopCtx,
    groups: &[GroupId],
    hold_secs: Option<u32>,
    now: Instant,
) -> Result<CalibrationJob, String> {
    if ctx.calibration.is_some() {
        return Err("a calibration is already running".to_owned());
    }
    if ctx.actuator.observes_only() {
        return Err("the daemon only observes, so it cannot try out the fans".to_owned());
    }
    if ctx.safety_verdict.borrow().latched.is_some() {
        return Err("the fans are at full speed until a restart".to_owned());
    }
    if let Some(pinned) = ctx.overrides.keys().next() {
        return Err(format!("{pinned} is pinned; cancel that first"));
    }
    let readings = ctx.sensor.read(now).map_err(|error| error.to_string())?;
    let (config, control) = (&ctx.config, &ctx.ctrl_state);
    CalibrationJob::start(groups, hold_secs, config, control, &readings, now)
}

/// Answer a command. A client that left no longer cares.
fn answer<T>(reply: Reply<T>, outcome: Result<T, String>) {
    drop(reply.send(outcome));
}

/// Report how a reload went.
fn report_reload(health: &Health, outcome: &Result<(), String>, from_file: bool) {
    match (outcome, from_file) {
        (Ok(()), true) => {
            health.clear("config-rejected");
            health.clear("config-unsaved");
            health.note(Severity::Notice, "Configuration reloaded");
        }
        (Ok(()), false) => health.raise(
            "config-unsaved",
            Severity::Notice,
            "The configuration in use came from a client and is lost on a restart",
            "Save it to the configuration file to keep it, or reload the file to drop it",
        ),
        (Err(error), true) => health.raise(
            "config-rejected",
            Severity::Warning,
            format!("The configuration file was rejected, so the old one stays: {error}"),
            "Fix the file. It is loaded again as soon as it changes",
        ),
        (Err(error), false) => health.note(
            Severity::Notice,
            format!("A client's configuration was rejected: {error}"),
        ),
    }
}

/// Pin a group's duty for a limited time, or with no `fraction`, stop doing so.
fn set_override(
    ctx: &mut LoopCtx,
    group: GroupId,
    fraction: Option<f32>,
    timeout_secs: Option<u64>,
    now: Instant,
) -> Result<(), String> {
    if !ctx.config.fan_groups.contains_key(&group) {
        return Err(format!("fan group '{group}' not found"));
    }
    let Some(fraction) = fraction else {
        if ctx.overrides.remove(&group).is_some() {
            ctx.health
                .note(Severity::Notice, format!("Override of {group} cancelled"));
        }
        return Ok(());
    };
    if !(0.0..=1.0).contains(&fraction) {
        return Err(format!("duty {fraction} is not between 0 and 1"));
    }
    if ctx.safety_verdict.borrow().latched.is_some() {
        return Err("every fan is at full speed until a restart".to_owned());
    }
    if ctx.calibration.is_some() {
        return Err("a calibration is running; cancel it first".to_owned());
    }
    let lifetime = timeout_secs.map_or(DEFAULT_OVERRIDE, Duration::from_secs);
    if lifetime > MAX_OVERRIDE {
        return Err("an override can last at most 24 hours".to_owned());
    }
    let (percent, minutes) = (fraction * 100.0, lifetime.as_secs().div_ceil(60));
    ctx.health.note(
        Severity::Notice,
        format!("{group} pinned to {percent:.0} % for {minutes} min"),
    );
    let expires_at = now + lifetime;
    let pinned = ActiveOverride {
        fraction,
        expires_at,
    };
    ctx.overrides.insert(group, pinned);
    Ok(())
}

/// Reject a client's configuration that would loosen a safeguard. Being in the
/// `smartfans` group allows tuning the fans, not endangering the machine; that
/// takes editing the file.
fn check_client_config(active: &Config, proposed: &Config) -> Result<(), String> {
    if proposed.daemon != active.daemon
        || proposed.safety != active.safety
        || proposed.telemetry != active.telemetry
    {
        return Err(
            "[daemon], [safety] and [telemetry] can only be changed in the file".to_owned(),
        );
    }
    for (name, sensor) in active.cooled_sensors() {
        let same = |(_, other): &(&String, &SensorConfig)| other.spec.id == sensor.spec.id;
        let Some((_, proposed)) = proposed.cooled_sensors().find(same) else {
            return Err(format!(
                "'{name}' can only be left uncooled by editing the file"
            ));
        };
        if proposed.thresholds().limit.0 > sensor.thresholds().limit.0 {
            return Err(format!(
                "the limit of '{name}' can only be raised in the file"
            ));
        }
    }
    Ok(())
}

/// Replace the configuration, or explain why not and leave everything alone.
fn reload(ctx: &mut LoopCtx, from: ReloadSource, source: &ConfigSource) -> Result<(), String> {
    if ctx.calibration.is_some() {
        return Err("cannot reload during a calibration; cancel it first".to_owned());
    }
    let from_client = matches!(from, ReloadSource::Inline(_));
    let text = match from {
        ReloadSource::Inline(text) => text,
        ReloadSource::FromDisk => std::fs::read_to_string(&source.path)
            .map_err(|error| format!("reading {}: {error}", source.path.display()))?,
    };
    let mut config = config::parse(&text).map_err(|error| error.to_string())?;
    // The socket is already open, and may have come from the command line.
    config
        .daemon
        .ipc_socket_path
        .clone_from(&ctx.config.daemon.ipc_socket_path);
    let available = ctx.sensor.discover().map_err(|error| error.to_string())?;
    config
        .validate_sensor_ids(&available)
        .and_then(|()| config.adopt_reported_limits(&available))
        .map_err(|error| error.to_string())?;
    if from_client {
        check_client_config(&ctx.config, &config)?;
    }
    ctx.rebuild_for_config(Arc::new(config), &source.hwmon_root)
        .map_err(|error| error.to_string())?;
    ctx.feed.set_config(&text);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIVE: &str = include_str!("../../tests/fixtures/config/valid/example.toml");

    /// Whether a client may replace the example with an edited version of it.
    fn allowed(from: &str, to: &str) -> bool {
        assert!(ACTIVE.contains(from), "{from}");
        let active = config::parse(ACTIVE).expect("active");
        let proposed = config::parse(&ACTIVE.replace(from, to)).expect("proposed");
        check_client_config(&active, &proposed).is_ok()
    }

    #[test]
    fn clients_may_tune_but_not_loosen_safeguards() {
        assert!(allowed("target_c = 75.0", "target_c = 70.0"));
        assert!(allowed("limit_c = 95.0", "limit_c = 92.0"));
        assert!(!allowed("limit_c = 95.0", "limit_c = 99.0"));
        // Without one, the driver's applies, if it is not higher.
        assert!(allowed(", limit_c = 95.0", ""));
        assert!(!allowed(
            "poll_interval_ms = 1000",
            "poll_interval_ms = 2000"
        ));
        assert!(!allowed(
            "[daemon]",
            "[safety]\nmax_sensor_misses = 60\n[daemon]"
        ));
        let logging = "[telemetry]\ncsv_path = \"/etc/passwd\"\n[daemon]";
        assert!(!allowed("[daemon]", logging));
    }

    #[test]
    fn clients_may_not_stop_cooling_a_sensor() {
        assert!(!allowed(r#", "nvme_composite"]"#, "]"));
    }
}
