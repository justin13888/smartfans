//! [`SimulatedPc`] — the real control loop on a computer that is not there.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::actuator::RealHwmonActuator;
use crate::config;
use crate::daemon::{
    ConfigSource, LoopCtx, apply_command, control_tick, safety_config_from, watch_config,
};
use crate::health::{Health, Severity};
use crate::ipc::{Command, Feed, IpcServer};
use crate::safety;
use crate::sensor::{RealHwmonSource, SensorSource as _};
use crate::types::unix_millis_now;

use super::{FakeChip, FakeSysfs};

/// The machine's configuration.
const CONFIG: &str = r#"# A simulated PC.
[sensors]
cpu   = { id = "k10temp:Tctl", limit_c = 95 }
vram  = "amdgpu:mem"
nvme0 = "nvme:Composite"

[[fan_group]]
id = "front"
channels = [{ hwmon = "nct6798", pwm = 1 }]
tach_channel = { hwmon = "nct6798", fan = 1 }
cools = ["vram", "nvme0", { sensor = "cpu", weight = 0.5 }]

[[fan_group]]
id = "rear"
channels = [{ hwmon = "nct6798", pwm = 2 }]
tach_channel = { hwmon = "nct6798", fan = 2 }
cools = ["cpu"]
"#;

/// How long trouble takes to begin once clients can watch.
const CALM: Duration = Duration::from_secs(10);
/// How long a hang or a disconnection lasts.
const TROUBLE: Duration = Duration::from_secs(30);
/// Temperature of the room.
const ROOM: f32 = 24.0;
/// Speed of a fan at full duty.
const MAX_RPM: f32 = 1_800.0;
/// Length of a tick.
const TICK: Duration = Duration::from_secs(1);

/// What happens to the simulated PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scenario {
    /// Work comes and goes, and everything works.
    #[default]
    Daily,
    /// Heavy load that does not end.
    Load,
    /// The front fans stop turning.
    StalledFan,
    /// The SSD's sensor disappears.
    LostSensor,
    /// The control loop stops for a while, as if a driver hung.
    Hang,
    /// Clients lose their connection for a while.
    Disconnect,
}

impl Scenario {
    /// Every scenario and its name.
    pub const ALL: [(&'static str, Self); 6] = [
        ("daily", Self::Daily),
        ("load", Self::Load),
        ("stalled-fan", Self::StalledFan),
        ("lost-sensor", Self::LostSensor),
        ("hang", Self::Hang),
        ("disconnect", Self::Disconnect),
    ];

    /// The scenario with this name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        let mut all = Self::ALL.into_iter();
        all.find_map(|(known, scenario)| (known == name).then_some(scenario))
    }
}

/// A part that gets warm.
struct Part {
    /// Its sensor's directory.
    chip: FakeChip,
    /// Which temperature input it is.
    index: u8,
    /// How far above the room it gets without airflow, idle and busy.
    heat: (f32, f32),
    /// Share of that which each group of fans takes away at full speed.
    cooling: [f32; 2],
    /// Seconds it takes to follow.
    lag: f32,
    /// Its temperature.
    celsius: f32,
}

/// A computer made of numbers: parts that warm up, and fans that cool them. What
/// runs on it is the daemon's own control loop, through files in a fake hwmon
/// tree.
pub struct SimulatedPc {
    /// The loop.
    ctx: LoopCtx,
    /// What clients are told.
    feed: Feed,
    /// Where its configuration is.
    source: ConfigSource,
    /// The warm parts.
    parts: Vec<Part>,
    /// The fan controller.
    board: FakeChip,
    /// Speed of each group of fans.
    rpm: [f32; 2],
    /// What happens.
    scenario: Scenario,
    /// When everything began.
    began: Instant,
    /// Where it is now.
    now: Instant,
    /// When clients could start to watch.
    live: Option<Instant>,
}

impl SimulatedPc {
    /// Build one with its files in `dir`, which must be empty, after it has been
    /// running for `past`.
    ///
    /// # Panics
    ///
    /// Panics if the files cannot be written or the control loop fails.
    #[must_use]
    pub fn new(dir: &Path, scenario: Scenario, past: Duration) -> Self {
        let hwmon_root = dir.join("hwmon");
        let mut tree = FakeSysfs::create(&hwmon_root).expect("a fake tree");
        let mut part = |name: &str, label: &str, crit, index, heat, cooling, lag| {
            let chip = tree.add_chip(name).expect("a chip");
            let celsius = ROOM + heat_of(heat, 0.2);
            chip.add_temp(index, Some(label), (celsius * 1_000.0) as i64)
                .expect("a sensor");
            if let Some(crit) = crit {
                chip.write_raw(&format!("temp{index}_crit"), crit)
                    .expect("a limit");
            }
            Part {
                chip,
                index,
                heat,
                cooling,
                lag,
                celsius,
            }
        };
        let parts = vec![
            part("k10temp", "Tctl", None, 1, (20.0, 62.0), [0.12, 0.28], 20.0),
            part(
                "amdgpu",
                "mem",
                Some("106000"),
                3,
                (26.0, 88.0),
                [0.38, 0.04],
                80.0,
            ),
            part(
                "nvme",
                "Composite",
                Some("84800"),
                1,
                (18.0, 38.0),
                [0.25, 0.0],
                150.0,
            ),
        ];
        let board = tree.add_chip("nct6798").expect("a chip");
        for index in 1..=2 {
            board.add_pwm(index, 100, 5).expect("a fan header");
            board.add_fan(index, 700).expect("a tachometer");
        }

        let path = dir.join("config.toml");
        std::fs::write(&path, CONFIG).expect("a configuration file");
        let source = ConfigSource { path, hwmon_root };
        let sensor = Arc::new(RealHwmonSource::new(&source.hwmon_root));
        let mut config = config::parse(CONFIG).expect("a valid configuration");
        config
            .adopt_reported_limits(&sensor.discover().expect("sensors"))
            .expect("limits");

        let now = Instant::now();
        let began = now.checked_sub(past).unwrap_or(now);
        let began_ms = unix_millis_now().saturating_sub(past.as_millis() as u64);
        let health = Health::default();
        let feed = Feed::new(health.clone(), CONFIG, &source.path);
        let actuator = RealHwmonActuator::new(dir.join("originals.json")).expect("an actuator");
        let actuator = Arc::new(actuator);
        // The monitor goes by the real time, which the past is far behind.
        let mut limits = safety_config_from(&config);
        limits.heartbeat_timeout += past * 2;
        let (watchdog, verdict, _thread) =
            safety::spawn(limits, actuator.clone(), health, || ()).expect("a monitor");
        let mut ctx = LoopCtx::build(
            Arc::new(config),
            &source.hwmon_root,
            sensor,
            actuator,
            feed.clone(),
            watchdog,
            verdict,
        )
        .expect("a control loop");
        ctx.clock =
            Box::new(move |now| began_ms + now.saturating_duration_since(began).as_millis() as u64);
        Self {
            ctx,
            feed,
            source,
            parts,
            board,
            rpm: [700.0; 2],
            scenario,
            began,
            now: began,
            live: None,
        }
    }

    /// What it publishes.
    #[must_use]
    pub fn feed(&self) -> &Feed {
        &self.feed
    }

    /// Ask for something, as a client would.
    pub fn apply(&mut self, command: Command) {
        apply_command(&mut self.ctx, command, &self.source, self.now);
    }

    /// Measure every fan, which takes half an hour.
    ///
    /// # Panics
    ///
    /// Panics if the daemon refuses.
    pub fn calibrate(&mut self) {
        let (reply, mut answer) = oneshot::channel();
        self.apply(Command::Calibrate {
            groups: Vec::new(),
            hold_secs: None,
            reply,
        });
        let total = answer.try_recv().expect("an answer").expect("a start");
        self.run_for(Duration::from_secs(total + 2));
    }

    /// Let `time` pass, as fast as possible.
    pub fn run_for(&mut self, time: Duration) {
        for _ in 0..time.as_secs() {
            self.tick(self.now + TICK);
        }
    }

    /// Go through one tick of the world and of the control loop.
    ///
    /// # Panics
    ///
    /// Panics if the control loop fails.
    fn tick(&mut self, now: Instant) {
        let secs = now.saturating_duration_since(self.now).as_secs_f32();
        self.now = now;
        self.live_on(secs);
        control_tick(&mut self.ctx, now).expect("a tick");
    }

    /// Whether the scenario's trouble has begun, and how long ago.
    fn trouble(&self) -> Option<Duration> {
        let live = self.now.saturating_duration_since(self.live?);
        live.checked_sub(CALM)
    }

    /// Move fans and temperatures on.
    fn live_on(&mut self, secs: f32) {
        let stalled = self.scenario == Scenario::StalledFan && self.trouble().is_some();
        for (index, rpm) in self.rpm.iter_mut().enumerate() {
            let file = format!("pwm{}", index + 1);
            // While somebody writes it, there is nothing in it.
            let duty = self.board.read_raw(&file).unwrap_or_default();
            let Ok(duty) = duty.trim().parse::<f32>() else {
                continue;
            };
            let goal = if stalled && index == 0 {
                0.0
            } else {
                duty / 255.0 * MAX_RPM
            };
            *rpm += (goal - *rpm) * (secs / 2.0).min(1.0);
            let shown = if *rpm < 100.0 { 0 } else { rpm.round() as u32 };
            self.board
                .add_fan(index as u8 + 1, shown)
                .expect("a tachometer");
        }

        let clock = self.now.saturating_duration_since(self.began).as_secs_f32();
        let (load, spike) = self.load(clock);
        let lost = self.scenario == Scenario::LostSensor && self.trouble().is_some();
        for (number, part) in self.parts.iter_mut().enumerate() {
            let taken: f32 = part
                .cooling
                .iter()
                .zip(self.rpm)
                .map(|(share, rpm)| share * rpm / MAX_RPM)
                .sum();
            let goal = ROOM + heat_of(part.heat, load) * (1.0 - taken);
            part.celsius += (goal - part.celsius) * (secs / part.lag).min(1.0);
            // Only the CPU is small enough to jump.
            let jump = if number == 0 { spike } else { 0.0 };
            let noise = 0.4 * jitter(clock + number as f32 * 7.0);
            let shown = ((part.celsius + jump + noise) * 1_000.0) as i64;
            if lost && number == 2 {
                let file = part.chip.dir().join(format!("temp{}_input", part.index));
                // Gone is gone, also the second time.
                drop(std::fs::remove_file(file));
            } else {
                part.chip
                    .add_temp(part.index, None, shown)
                    .expect("a sensor");
            }
        }
    }

    /// How busy the machine is from 0 to 1, and how far the CPU jumps.
    fn load(&self, clock: f32) -> (f32, f32) {
        if self.ctx.calibration.is_some() {
            return (0.6, 0.0);
        }
        let spike = if jitter((clock / 4.0).floor()) > 0.8 {
            11.0
        } else {
            0.0
        };
        if self.scenario == Scenario::Load && self.trouble().is_some() {
            return (1.0, spike);
        }
        // Counted from when clients start to watch, so that they see both.
        let now = self.live.unwrap_or_else(Instant::now);
        let since = self.now.saturating_duration_since(self.began).as_secs_f32()
            - now.saturating_duration_since(self.began).as_secs_f32();
        let busy = (since + 150.0).rem_euclid(1_500.0) < 600.0;
        let wave = 0.06 * (clock / 47.0).sin();
        (if busy { 0.85 + wave } else { 0.2 + wave }, spike)
    }

    /// Serve clients at `socket` and run in real time until `shutdown`.
    ///
    /// # Panics
    ///
    /// Panics if the control loop fails.
    pub async fn serve(mut self, socket: PathBuf, shutdown: CancellationToken) {
        // Simulating the past took a while too.
        while self.now + TICK < Instant::now() {
            self.tick(self.now + TICK);
        }
        // From here on, the monitor can go by the real time.
        while self
            .ctx
            .watchdog
            .reconfigure(safety_config_from(&self.ctx.config))
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (commands, mut inbox) = mpsc::channel(32);
        let listen = |feed: &Feed| {
            let stop = shutdown.child_token();
            let server = IpcServer::new(socket.clone(), feed.clone(), commands.clone());
            tokio::spawn(server.run(stop.clone()));
            stop
        };
        let mut server = listen(&self.feed);
        let file = self.source.path.clone();
        tokio::spawn(watch_config(file, self.feed.clone(), commands.clone()));
        let mut connected = true;
        self.live = Some(Instant::now());
        self.feed.health().note(Severity::Notice, "Ready");
        let mut ticks = tokio::time::interval(TICK);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                Some(command) = inbox.recv() => self.apply(command),
                _ = ticks.tick() => {
                    let now = Instant::now();
                    let ongoing = self.trouble().is_some_and(|past| past < TROUBLE);
                    if self.scenario == Scenario::Hang && ongoing {
                        tokio::time::sleep(TROUBLE).await;
                    }
                    self.tick(Instant::now().max(now));
                    let reachable = !(self.scenario == Scenario::Disconnect && ongoing);
                    if connected && !reachable {
                        server.cancel();
                    } else if !connected && reachable {
                        server = listen(&self.feed);
                    }
                    connected = reachable;
                }
            }
        }
    }
}

impl std::fmt::Debug for SimulatedPc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimulatedPc")
            .field("scenario", &self.scenario)
            .field("state", &self.feed.state())
            .finish_non_exhaustive()
    }
}

/// How far above the room a part gets at this load without airflow.
fn heat_of((idle, busy): (f32, f32), load: f32) -> f32 {
    idle + (busy - idle) * load
}

/// A number from -1 to 1 that looks random and is always the same.
fn jitter(seed: f32) -> f32 {
    let value = (seed * 12.989).sin() * 43_758.547;
    value.fract()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{Level, View, follow};
    use crate::tuning::{Finding, SelfTuner};

    /// Watch a scenario until its verdict is `level`, or give up.
    async fn until(scenario: Scenario, level: Level) -> View {
        let dir = tempfile::tempdir().expect("tempdir");
        let pc = SimulatedPc::new(dir.path(), scenario, Duration::ZERO);
        let socket = dir.path().join("sock");
        let shutdown = CancellationToken::new();
        let _stop = shutdown.clone().drop_guard();
        tokio::spawn(pc.serve(socket.clone(), shutdown));
        let mut news = follow(socket, "test");
        let mut view = View::default();
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let wait = tokio::time::timeout(Duration::from_millis(500), news.recv());
            if let Ok(Some(news)) = wait.await {
                view.apply(news, Instant::now());
            }
            let verdict = view.verdict(Instant::now());
            // Not having started yet does not count.
            let started = view.state.as_ref().is_some_and(|state| state.tick > 0);
            if started && verdict.level == level {
                return view;
            }
        }
        panic!("{scenario:?} never got to {level:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stalled_fan_is_a_warning() {
        let view = until(Scenario::StalledFan, Level::Warning).await;
        let detail = view.verdict(Instant::now()).detail;
        assert!(detail.contains("0 RPM"), "{detail}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_sensor_is_critical() {
        let view = until(Scenario::LostSensor, Level::Critical).await;
        let detail = view.verdict(Instant::now()).detail;
        assert!(detail.contains("nvme"), "{detail}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hanging_loop_is_critical() {
        until(Scenario::Hang, Level::Critical).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_disconnection_is_critical() {
        let view = until(Scenario::Disconnect, Level::Critical).await;
        assert!(view.lost.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_ordinary_hours() {
        let dir = tempfile::tempdir().expect("tempdir");
        let past = Duration::from_secs(3 * 3_600);
        let mut pc = SimulatedPc::new(dir.path(), Scenario::Daily, past);
        pc.calibrate();
        pc.run_for(Duration::from_secs(2 * 3_600));
        let feed = pc.feed();
        assert!(
            feed.health().report().is_good(),
            "{:?}",
            feed.health().report()
        );
        let (report, _) = feed.tuning().borrow().clone();
        let [front, rear] = &report.groups[..] else {
            panic!("{report:?}");
        };
        let effect = |group: &crate::tuning::GroupTuning, sensor: &str| {
            let found = group.calibration.as_ref().expect("a calibration");
            let mut effects = found.effects.iter();
            effects
                .find(|effect| effect.sensor == sensor)
                .cloned()
                .expect(sensor)
        };
        // It found out how this machine is built.
        assert!(effect(front, "vram").cooler > 5.0);
        assert!(effect(rear, "cpu").cooler > effect(front, "cpu").cooler);
        assert!(!effect(rear, "nvme0").is_measurable());
        for group in [front, rear] {
            assert_ne!(group.advice.finding, Finding::NotEnoughData);
            let SelfTuner::Compared(found) = &group.self_tuner else {
                panic!("{group:?}");
            };
            assert!(found.tuner.reversals <= 12.0, "{found:?}");
            for part in &found.highest {
                assert!(part.tuner < part.curves + 6.0, "{found:?}");
            }
        }
    }
}
