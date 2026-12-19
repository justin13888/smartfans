//! Requests applied between ticks: reloads, overrides and characterization.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use crate::config;
use crate::ipc::{Command, ReloadSource};

use super::characterize::CharacterizationJob;
use super::loopctx::{ActiveOverride, LoopCtx};

/// Where configurations come from and what they are checked against.
pub(super) struct ConfigSource {
    /// The configuration file.
    pub path: PathBuf,
    /// Root of the hwmon tree.
    pub hwmon_root: PathBuf,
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
            let outcome = reload(ctx, from, source).await;
            match &outcome {
                Ok(()) => tracing::info!("configuration reloaded"),
                Err(error) => tracing::error!(%error, "reload rejected; nothing has changed"),
            }
            let _ = reply.send(outcome);
        }
        Command::Override {
            group,
            duty_fraction,
            timeout_secs,
            reply,
        } => {
            let outcome = if !ctx.config.fan_groups.contains_key(&group) {
                Err(format!("fan group '{group}' not found"))
            } else if let Some(fraction) = duty_fraction {
                tracing::info!(%group, fraction, "override set");
                let expires_at =
                    timeout_secs.map(|secs| Instant::now() + Duration::from_secs(secs));
                ctx.overrides.insert(
                    group,
                    ActiveOverride {
                        fraction,
                        expires_at,
                    },
                );
                Ok(())
            } else {
                tracing::info!(%group, "override cleared");
                ctx.overrides.remove(&group);
                Ok(())
            };
            let _ = reply.send(outcome);
        }
        Command::StartCharacterization { params, reply } => {
            let outcome = if ctx.characterization.is_some() {
                Err("a characterization job is already running".to_owned())
            } else {
                let duties = &ctx.ctrl_state.current_duty;
                CharacterizationJob::start(params, &ctx.config, duties, Instant::now())
            };
            let _ = reply.send(outcome.map(|(job, started)| {
                tracing::info!(csv = %job.csv_path().display(), "characterization started");
                ctx.characterization = Some(job);
                started
            }));
        }
        // The job writes its last row on the next tick, then goes away.
        Command::CancelCharacterization => {
            if let Some(job) = ctx.characterization.as_mut() {
                tracing::info!("characterization cancelled");
                job.cancel();
            }
        }
    }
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
    let text = match from {
        ReloadSource::Inline(text) => text,
        ReloadSource::FromDisk => std::fs::read_to_string(&source.path)
            .map_err(|error| format!("reading {}: {error}", source.path.display()))?,
    };
    let config = config::parse(&text).map_err(|error| error.to_string())?;
    ctx.rebuild_for_config(Arc::new(config), &source.hwmon_root)
        .map_err(|error| error.to_string())?;
    *source.active.write().await = text;
    Ok(())
}
