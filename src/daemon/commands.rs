//! Requests applied between ticks: reloads, overrides and characterization.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use crate::config::{self, Config};
use crate::health::{Health, Severity};
use crate::ipc::{Command, ReloadOutcome, ReloadSource, Reply};
use crate::types::{GroupId, unix_millis_now};

use super::characterize::CharacterizationJob;
use super::loopctx::{ActiveOverride, LoopCtx};

/// How long an override lasts if its sender does not say.
const DEFAULT_OVERRIDE: Duration = Duration::from_secs(60 * 60);
/// The longest an override can last.
const MAX_OVERRIDE: Duration = Duration::from_secs(24 * 60 * 60);

/// Where configurations come from and what they are checked against.
pub(super) struct ConfigSource {
    /// The configuration file.
    pub path: PathBuf,
    /// Root of the hwmon tree.
    pub hwmon_root: PathBuf,
    /// Where characterization results go.
    pub state_dir: PathBuf,
    /// Text of the configuration in force, shared with the IPC server.
    pub active: Arc<RwLock<String>>,
}

/// Apply one command and answer whoever sent it.
pub(super) async fn apply(ctx: &mut LoopCtx, command: Command, source: &ConfigSource) {
    match command {
        Command::Reload {
            source: from,
            reply,
        } => {
            let from_file = from == ReloadSource::FromDisk;
            let outcome = reload(ctx, from, source).await;
            report_reload(&ctx.health, &outcome, from_file);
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
            let outcome = set_override(ctx, group, duty_fraction, timeout_secs);
            answer(reply, outcome);
        }
        Command::StartCharacterization { params, reply } => {
            let outcome = if ctx.characterization.is_some() {
                Err("a characterization job is already running".to_owned())
            } else {
                let (config, dir) = (&ctx.config, &source.state_dir);
                CharacterizationJob::start(params, config, &ctx.ctrl_state, dir, Instant::now())
            };
            let outcome = outcome.map(|(job, started)| {
                let path = job.csv_path().display().to_string();
                ctx.health.note(
                    Severity::Notice,
                    format!("Characterization started: {path}"),
                );
                ctx.characterization = Some(job);
                started
            });
            answer(reply, outcome);
        }
        // The job writes its last row on the next tick, then goes away.
        Command::CancelCharacterization => {
            if let Some(job) = ctx.characterization.as_mut() {
                job.cancel();
            }
        }
    }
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
    let lifetime = timeout_secs.map_or(DEFAULT_OVERRIDE, Duration::from_secs);
    if lifetime > MAX_OVERRIDE {
        return Err("an override can last at most 24 hours".to_owned());
    }
    let (percent, minutes) = (fraction * 100.0, lifetime.as_secs().div_ceil(60));
    ctx.health.note(
        Severity::Notice,
        format!("{group} pinned to {percent:.0} % for {minutes} min"),
    );
    let expires_at = Instant::now() + lifetime;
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
    for rule in &active.rules {
        let limit = |config: &Config| {
            let limits = config
                .rules
                .iter()
                .filter(|r| r.sensor_id == rule.sensor_id);
            limits
                .filter_map(|r| r.hard_limit_c.map(|limit| limit.0))
                .reduce(f32::min)
        };
        let loosened = match (limit(active), limit(proposed)) {
            (Some(old), Some(new)) => new > old,
            (Some(_), None) => true,
            (None, _) => !proposed.rules.iter().any(|r| r.sensor_id == rule.sensor_id),
        };
        if loosened {
            return Err(format!(
                "the rule or hard limit for '{}' can only be raised or removed in the file",
                rule.sensor_alias,
            ));
        }
    }
    Ok(())
}

/// Replace the configuration, or explain why not and leave everything alone.
async fn reload(
    ctx: &mut LoopCtx,
    from: ReloadSource,
    source: &ConfigSource,
) -> Result<(), String> {
    if ctx.characterization.is_some() {
        return Err("cannot reload while a characterization is running".to_owned());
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
    if from_client {
        check_client_config(&ctx.config, &config)?;
    }
    ctx.rebuild_for_config(Arc::new(config), &source.hwmon_root)
        .map_err(|error| error.to_string())?;
    *source.active.write().await = text;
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
        assert!(allowed("hard_limit_c = 95.0", "hard_limit_c = 92.0"));
        assert!(!allowed("hard_limit_c = 95.0", "hard_limit_c = 99.0"));
        assert!(!allowed("hard_limit_c = 95.0", ""));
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
    fn clients_may_not_stop_watching_a_sensor() {
        let rule = ACTIVE.rfind("[[rule]]").expect("a last rule");
        let active = config::parse(ACTIVE).expect("active");
        let proposed = config::parse(&ACTIVE[..rule]).expect("proposed");
        assert!(check_client_config(&active, &proposed).is_err());
    }
}
