//! Characterization-mode state machine.
//!
//! A [`CharacterizationJob`] sweeps one or more fan groups through a sequence
//! of duty fractions, holding each for the configured number of seconds, and
//! logs one CSV row per tick to a wide-form file. The state machine is
//! deterministic given its inputs (`now`, sensor readings, the controller's
//! pre-computed commands) so the integration tests in `tests/characterize.rs`
//! can drive it through any sequence of ticks with a fake clock and a fake
//! sensor source.
//!
//! The job sits **inside** the safety subsystem: it never bypasses the
//! controller's per-group `[floor, ceiling]` band, and it aborts immediately
//! when any sensor crosses its panic threshold.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::control::SlewLimiter;
use crate::ipc::{
    CharacterizationSnapshot, CharacterizationStartParams, CharacterizationStartResult,
};
use crate::types::{
    DutyCycle, FanCommands, GroupId, Rpm, SensorId, SensorReadings, unix_millis_now,
};

/// Outcome of one job tick.
#[derive(Debug, Clone)]
pub(crate) struct JobTickOutcome {
    /// Per-group duty overrides this tick. Applied to the controller's
    /// already-computed [`FanCommands`] before the actuator writes.
    pub(crate) overrides: HashMap<GroupId, DutyCycle>,
    /// Zero-based step index this tick belongs to (for the CSV row).
    pub(crate) step_index: usize,
    /// `Ramp` while the slew limiter is still moving the duty toward the step
    /// target; `Hold` once the duty has caught up.
    pub(crate) phase: Phase,
    /// Set when this tick ends the job. The CSV row is still written before
    /// the job is dropped by the caller.
    pub(crate) terminal: Option<Termination>,
}

/// Phase of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// The slew limiter is still moving the group's duty toward the step's
    /// target fraction.
    Ramp,
    /// The duty has caught up; the rest of the step records steady-state.
    Hold,
    /// The job is terminating; this row records the final state.
    Abort,
}

/// How a job terminates.
#[derive(Debug, Clone)]
pub(crate) enum Termination {
    /// All steps completed successfully.
    Done,
    /// A sensor crossed the configured panic threshold.
    SensorPanic {
        /// The sensor that crossed the threshold.
        sensor: SensorId,
        /// The reading that triggered the abort, °C.
        value: f32,
        /// The panic threshold that was crossed, °C.
        threshold: f32,
    },
    /// The job was cancelled via IPC or signal.
    Cancelled,
}

impl Termination {
    /// Human-readable reason string for log output and IPC error responses.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Done => "done".to_owned(),
            Self::SensorPanic {
                sensor,
                value,
                threshold,
            } => format!(
                "sensor {} crossed panic threshold ({value:.1}°C >= {threshold:.1}°C)",
                sensor.0,
            ),
            Self::Cancelled => "cancelled".to_owned(),
        }
    }
}

/// One characterization sweep, in progress.
#[derive(Debug)]
pub(crate) struct CharacterizationJob {
    /// Fan groups under test.
    groups: Vec<GroupId>,
    /// Steps, each a duty fraction in `[0, 1]`.
    duty_steps: Vec<f32>,
    /// Per-group target [`DutyCycle`] per step — pre-computed at construction
    /// so the per-tick path is allocation-free.
    step_duties: Vec<HashMap<GroupId, DutyCycle>>,
    /// Slew rate (PWM steps per second) per group, snapshotted at start.
    slew_rates: HashMap<GroupId, f32>,
    /// Seconds to hold each step.
    hold_secs: u32,
    /// CSV output path.
    csv_path: PathBuf,
    /// Open file handle for the CSV. Each `write_csv_row` performs a flush so
    /// the file is durable even if the daemon is killed mid-job.
    csv_file: File,
    /// Per-group current commanded duty, slew-limited toward the step target.
    /// Initialised from the controller's pre-existing commands at job start
    /// so the first tick doesn't jolt fans.
    current_duties: HashMap<GroupId, DutyCycle>,
    /// Per-rule snapshot of `(sensor_id, panic_threshold_celsius)`. Used per
    /// tick to detect a sensor crossing without re-reading the config.
    panic_thresholds: Vec<(SensorId, f32)>,
    /// Sensor IDs covered by the CSV, in column order. Snapshotted from
    /// config.rules at start so the schema stays stable for the whole job.
    sensor_columns: Vec<SensorId>,
    /// Current step index. Advances when `step_started_at + hold_secs` elapses.
    current_step: usize,
    /// Wall-clock time of the most recent step transition.
    step_started_at: Instant,
    /// Wall-clock time of the previous `advance` call (or job start).
    last_tick_at: Instant,
    /// Total seconds the job is expected to run.
    total_secs: u64,
    /// Cancellation request from IPC. Honoured on the next `advance`.
    cancel_requested: bool,
}

impl CharacterizationJob {
    /// Build a job from validated parameters.
    ///
    /// # Errors
    ///
    /// Returns a user-facing error string if any duty step is outside the
    /// `[floor, ceiling]` band of any target group, the groups list is
    /// empty, the duty-step list is empty, `hold_secs` is zero, or the CSV
    /// path cannot be created.
    pub(crate) fn start(
        params: CharacterizationStartParams,
        config: &Config,
        current_commands: &FanCommands,
        default_panic_c: f32,
        now: Instant,
    ) -> Result<(Self, CharacterizationStartResult), String> {
        if params.groups.is_empty() {
            return Err("at least one fan group must be specified".to_owned());
        }
        if params.duty_steps.is_empty() {
            return Err("at least one duty step must be specified".to_owned());
        }
        if params.hold_secs == 0 {
            return Err("hold_secs must be > 0".to_owned());
        }
        for fraction in &params.duty_steps {
            if !(0.0..=1.0).contains(fraction) {
                return Err(format!("duty step {fraction} is outside [0.0, 1.0]",));
            }
        }

        // Resolve and validate each group; compute per-step duties.
        let mut slew_rates = HashMap::new();
        let mut current_duties = HashMap::new();
        for group_id in &params.groups {
            let group = config
                .fan_groups
                .get(group_id)
                .ok_or_else(|| format!("fan group '{}' not found", group_id.0))?;
            slew_rates.insert(group_id.clone(), group.slew_normal);
            let starting = current_commands
                .get(group_id)
                .copied()
                .unwrap_or(group.floor);
            current_duties.insert(group_id.clone(), starting);
        }
        let mut step_duties: Vec<HashMap<GroupId, DutyCycle>> = Vec::new();
        for (step_idx, fraction) in params.duty_steps.iter().enumerate() {
            let mut per_step = HashMap::new();
            for group_id in &params.groups {
                let group = &config.fan_groups[group_id];
                let raw = DutyCycle::from_fraction(*fraction);
                if raw < group.floor || raw > group.ceiling {
                    return Err(format!(
                        "step {step_idx} ({fraction:.3}) maps to duty {} which is outside [{}, {}] for group '{}'",
                        raw.0, group.floor.0, group.ceiling.0, group_id.0,
                    ));
                }
                per_step.insert(group_id.clone(), raw);
            }
            step_duties.push(per_step);
        }

        let csv_path = resolve_csv_path(params.csv_path.as_deref());
        let csv_file = open_csv_file(&csv_path, &params.groups, config)
            .map_err(|err| format!("opening CSV {}: {err}", csv_path.display()))?;

        let panic_thresholds = config
            .rules
            .iter()
            .map(|rule| {
                let limit = rule.hard_limit_c.map_or(rule.ceiling_c.0 + 10.0, |hl| hl.0);
                let effective = params
                    .abort_on_sensor_c
                    .map_or(limit, |override_c| limit.min(override_c));
                (rule.sensor_id.clone(), effective)
            })
            .collect::<Vec<_>>();

        let _ = default_panic_c; // reserved for future global override; per-rule limits are authoritative
        let sensor_columns = config
            .rules
            .iter()
            .map(|rule| rule.sensor_id.clone())
            .collect::<Vec<_>>();

        let total_secs = u64::from(params.hold_secs) * params.duty_steps.len() as u64;
        let job = Self {
            groups: params.groups,
            duty_steps: params.duty_steps,
            step_duties,
            slew_rates,
            hold_secs: params.hold_secs,
            csv_path: csv_path.clone(),
            csv_file,
            current_duties,
            panic_thresholds,
            sensor_columns,
            current_step: 0,
            step_started_at: now,
            last_tick_at: now,
            total_secs,
            cancel_requested: false,
        };
        Ok((
            job,
            CharacterizationStartResult {
                csv_path,
                total_secs,
            },
        ))
    }

    /// Mark the job for cancellation; honoured on the next [`advance`](Self::advance).
    pub(crate) fn cancel(&mut self) {
        self.cancel_requested = true;
    }

    /// Advance the state machine by one tick.
    ///
    /// Returns the per-group duty overrides to apply *before* the actuator
    /// writes, and the metadata needed for the CSV row that
    /// [`write_csv_row`](Self::write_csv_row) emits *after* the tach readings
    /// are collected.
    pub(crate) fn advance(&mut self, now: Instant, readings: &SensorReadings) -> JobTickOutcome {
        // 1. Cancellation takes precedence: stop immediately, record the row.
        if self.cancel_requested {
            return self.emit_terminal(now, Termination::Cancelled);
        }

        // 2. Safety check: any sensor over its panic threshold aborts.
        for (sensor, threshold) in &self.panic_thresholds {
            if let Some(reading) = readings.get(sensor)
                && reading.value.0 >= *threshold
            {
                return self.emit_terminal(
                    now,
                    Termination::SensorPanic {
                        sensor: sensor.clone(),
                        value: reading.value.0,
                        threshold: *threshold,
                    },
                );
            }
        }

        // 3. Advance step if the hold has expired.
        if now.saturating_duration_since(self.step_started_at)
            >= Duration::from_secs(u64::from(self.hold_secs))
        {
            self.current_step += 1;
            self.step_started_at = now;
            if self.current_step >= self.duty_steps.len() {
                return self.emit_terminal(now, Termination::Done);
            }
        }

        // 4. Slew toward this step's target per group.
        let elapsed = now
            .saturating_duration_since(self.last_tick_at)
            .as_secs_f32();
        self.last_tick_at = now;
        let mut overrides = HashMap::new();
        let mut all_caught_up = true;
        for group in &self.groups {
            let target = self.step_duties[self.current_step][group];
            let current = self.current_duties[group];
            let rate = self.slew_rates[group];
            let next = SlewLimiter {
                normal_rate: rate,
                // Emergency rate is irrelevant: we're never in emergency here.
                emergency_rate: rate,
            }
            .apply(current, target, elapsed, false);
            if next != target {
                all_caught_up = false;
            }
            self.current_duties.insert(group.clone(), next);
            overrides.insert(group.clone(), next);
        }

        let phase = if all_caught_up {
            Phase::Hold
        } else {
            Phase::Ramp
        };
        JobTickOutcome {
            overrides,
            step_index: self.current_step,
            phase,
            terminal: None,
        }
    }

    /// Write one CSV row for the just-completed tick.
    ///
    /// `commands` and `tachs` are the post-override values that were actually
    /// written to the hardware.
    pub(crate) fn write_csv_row(
        &mut self,
        outcome: &JobTickOutcome,
        commands: &FanCommands,
        readings: &SensorReadings,
        smoothed: &HashMap<SensorId, crate::types::Celsius>,
        tachs: &HashMap<GroupId, Option<Rpm>>,
    ) -> std::io::Result<()> {
        let mut row = String::new();
        row.push_str(&unix_millis_now().to_string());
        row.push(',');
        row.push_str(&outcome.step_index.to_string());
        row.push(',');
        let target_fraction = self
            .duty_steps
            .get(outcome.step_index)
            .copied()
            .unwrap_or(0.0);
        row.push_str(&format!("{target_fraction}"));
        row.push(',');
        match outcome.phase {
            Phase::Ramp => row.push_str("ramp"),
            Phase::Hold => row.push_str("hold"),
            Phase::Abort => row.push_str("abort"),
        }
        for group in &self.groups {
            row.push(',');
            let duty = commands.get(group).copied();
            if let Some(d) = duty {
                row.push_str(&format!("{}", d.as_fraction()));
            }
            row.push(',');
            if let Some(Some(rpm)) = tachs.get(group) {
                row.push_str(&rpm.0.to_string());
            }
        }
        for sensor in &self.sensor_columns {
            row.push(',');
            if let Some(reading) = readings.get(sensor) {
                row.push_str(&format!("{}", reading.value.0));
            }
            row.push(',');
            if let Some(s) = smoothed.get(sensor) {
                row.push_str(&format!("{}", s.0));
            }
        }
        row.push('\n');
        self.csv_file.write_all(row.as_bytes())?;
        self.csv_file.flush()?;
        Ok(())
    }

    /// IPC-visible snapshot of the running job.
    pub(crate) fn snapshot(&self, now: Instant) -> CharacterizationSnapshot {
        let step_elapsed = now
            .saturating_duration_since(self.step_started_at)
            .as_secs();
        let remaining = u64::from(self.hold_secs).saturating_sub(step_elapsed);
        let current_duty_fraction = self
            .duty_steps
            .get(self.current_step)
            .copied()
            .unwrap_or(0.0);
        CharacterizationSnapshot {
            groups: self.groups.clone(),
            current_step: self.current_step,
            total_steps: self.duty_steps.len(),
            current_duty_fraction,
            seconds_remaining_in_step: u32::try_from(remaining).unwrap_or(u32::MAX),
            csv_path: self.csv_path.clone(),
        }
    }

    /// CSV path the job is writing to.
    pub(crate) fn csv_path(&self) -> &Path {
        &self.csv_path
    }

    /// Total estimated job duration, seconds.
    pub(crate) fn total_secs(&self) -> u64 {
        self.total_secs
    }

    /// Produce a terminal outcome and ensure the final CSV row carries the
    /// `abort` phase.
    fn emit_terminal(&self, _now: Instant, termination: Termination) -> JobTickOutcome {
        // The terminal row uses the most recent overrides so the file ends on
        // a coherent state — we don't move duties further on the way out.
        let overrides = self.current_duties.clone();
        JobTickOutcome {
            overrides,
            step_index: self
                .current_step
                .min(self.duty_steps.len().saturating_sub(1)),
            phase: Phase::Abort,
            terminal: Some(termination),
        }
    }
}

/// Resolve the user-supplied CSV path, falling back to a timestamped name
/// under `/var/lib/smartfans` (created by systemd via `StateDirectory=`).
fn resolve_csv_path(custom: Option<&Path>) -> PathBuf {
    if let Some(path) = custom {
        return path.to_path_buf();
    }
    PathBuf::from(format!(
        "/var/lib/smartfans/characterize-{}.csv",
        unix_millis_now(),
    ))
}

/// Open the CSV file for the job, writing a header row if the file is new.
fn open_csv_file(path: &Path, groups: &[GroupId], config: &Config) -> std::io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let was_new = !path.exists();
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    if was_new {
        let mut header = String::from("timestamp_ms,step_index,target_duty_fraction,phase");
        for group in groups {
            header.push(',');
            header.push_str(&format!("group_{}_duty_fraction", group.0));
            header.push(',');
            header.push_str(&format!("group_{}_tach_rpm", group.0));
        }
        for rule in &config.rules {
            header.push(',');
            header.push_str(&format!("sensor_{}_celsius", rule.sensor_id.0));
            header.push(',');
            header.push_str(&format!("sensor_{}_smoothed_celsius", rule.sensor_id.0));
        }
        header.push('\n');
        file.write_all(header.as_bytes())?;
        file.flush()?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::types::{Celsius, SensorReading};

    const CONFIG: &str = r#"
[sensor_aliases]
cpu = "k10temp:Tctl"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
floor = 60
ceiling = 240
slew_normal = 50.0
slew_emergency = 200.0
dwell_secs = 1

[[rule]]
sensor = "cpu"
target_c = 70.0
ceiling_c = 85.0
hysteresis_c = 2.0
primary = "front"
hard_limit_c = 95.0
"#;

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn cfg() -> Config {
        config::parse(CONFIG).expect("config")
    }

    fn params(csv_path: PathBuf, steps: Vec<f32>, hold_secs: u32) -> CharacterizationStartParams {
        CharacterizationStartParams {
            groups: vec![GroupId::from("front")],
            duty_steps: steps,
            hold_secs,
            csv_path: Some(csv_path),
            abort_on_sensor_c: None,
        }
    }

    fn readings(temp: f32) -> SensorReadings {
        let id = SensorId::from("k10temp:Tctl");
        let mut map = SensorReadings::new();
        map.insert(
            id.clone(),
            SensorReading {
                id,
                value: Celsius(temp),
                timestamp_ms: 0,
            },
        );
        map
    }

    #[test]
    fn start_rejects_a_step_below_floor() {
        let dir = temp_dir();
        let cfg = cfg();
        // Floor is 60 → DutyCycle(60)/255 ≈ 0.235. Step 0.1 maps to DutyCycle(25), below floor.
        let err = CharacterizationJob::start(
            params(dir.path().join("c.csv"), vec![0.1, 0.5], 2),
            &cfg,
            &FanCommands::new(),
            100.0,
            Instant::now(),
        )
        .expect_err("should reject");
        assert!(err.contains("outside"));
    }

    #[test]
    fn start_rejects_empty_steps() {
        let dir = temp_dir();
        let err = CharacterizationJob::start(
            params(dir.path().join("c.csv"), vec![], 2),
            &cfg(),
            &FanCommands::new(),
            100.0,
            Instant::now(),
        )
        .expect_err("should reject");
        assert!(err.contains("step"));
    }

    #[test]
    fn job_progresses_through_steps_and_completes() {
        let dir = temp_dir();
        let csv = dir.path().join("c.csv");
        let cfg = cfg();
        let (mut job, result) = CharacterizationJob::start(
            params(csv.clone(), vec![0.3, 0.5, 0.7], 2),
            &cfg,
            &FanCommands::new(),
            100.0,
            Instant::now(),
        )
        .expect("start");
        assert_eq!(result.csv_path, csv);
        assert_eq!(result.total_secs, 6);

        let mut now = Instant::now();
        let mut tachs: HashMap<GroupId, Option<Rpm>> = HashMap::new();
        tachs.insert(GroupId::from("front"), Some(Rpm(900)));

        // Ten ticks of one second each spans all three 2-second holds with margin.
        let mut last_terminal = None;
        for _ in 0..10 {
            now += Duration::from_secs(1);
            let outcome = job.advance(now, &readings(60.0));
            let mut commands = FanCommands::new();
            for (g, d) in &outcome.overrides {
                commands.insert(g.clone(), *d);
            }
            let smoothed = HashMap::new();
            job.write_csv_row(&outcome, &commands, &readings(60.0), &smoothed, &tachs)
                .expect("csv");
            if outcome.terminal.is_some() {
                last_terminal = outcome.terminal.clone();
                break;
            }
        }
        assert!(matches!(last_terminal, Some(Termination::Done)));
        let body = std::fs::read_to_string(csv).expect("csv");
        assert!(body.starts_with("timestamp_ms,"));
        assert!(body.contains(",abort,"));
    }

    #[test]
    fn sensor_panic_aborts_immediately() {
        let dir = temp_dir();
        let csv = dir.path().join("c.csv");
        let cfg = cfg();
        let (mut job, _) = CharacterizationJob::start(
            params(csv.clone(), vec![0.3, 0.5], 5),
            &cfg,
            &FanCommands::new(),
            100.0,
            Instant::now(),
        )
        .expect("start");
        let now = Instant::now() + Duration::from_secs(1);
        // 96.0 exceeds the rule's hard_limit_c of 95.0.
        let outcome = job.advance(now, &readings(96.0));
        assert!(matches!(
            outcome.terminal,
            Some(Termination::SensorPanic { .. })
        ));
        assert_eq!(outcome.phase, Phase::Abort);
    }

    #[test]
    fn cancel_aborts_on_next_advance() {
        let dir = temp_dir();
        let csv = dir.path().join("c.csv");
        let cfg = cfg();
        let (mut job, _) = CharacterizationJob::start(
            params(csv, vec![0.3, 0.5], 5),
            &cfg,
            &FanCommands::new(),
            100.0,
            Instant::now(),
        )
        .expect("start");
        job.cancel();
        let outcome = job.advance(Instant::now() + Duration::from_secs(1), &readings(60.0));
        assert!(matches!(outcome.terminal, Some(Termination::Cancelled)));
    }
}
