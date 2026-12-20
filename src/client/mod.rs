//! What every client shares: staying connected, and judging what it sees.

mod verdict;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::health::HealthReport;
use crate::ipc::{DaemonState, IpcClient, IpcError, Transport, Update, Welcome};
use crate::telemetry::History;
use crate::tuning::TuningReport;
use crate::types::unix_millis_now;

pub use verdict::{Level, Verdict, judge};

/// How long to wait before connecting again.
const RETRY: Duration = Duration::from_secs(1);
/// How long opening the socket may take. A hung daemon has a full backlog.
const CONNECT_PATIENCE: Duration = Duration::from_secs(5);
/// History a client asks for and keeps.
const HISTORY_SECS: u32 = 3_600;

/// Something that happened to the connection.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    /// The daemon answered.
    Connected(Welcome),
    /// The daemon sent something.
    Update(Box<Update>),
    /// There is no connection, for this reason. It is tried again.
    Lost(String),
}

/// Follow the daemon on a task of its own, reconnecting for as long as the
/// receiver exists.
#[must_use]
pub fn follow(socket: PathBuf, name: &'static str) -> mpsc::Receiver<News> {
    let (news, receiver) = mpsc::channel(16);
    tokio::spawn(async move {
        while !news.is_closed() {
            let connected = tokio::time::timeout(CONNECT_PATIENCE, async {
                IpcClient::connect(&socket, name).await
            });
            let error = match connected.await {
                Ok(Ok(client)) => relay(client, &news).await,
                Ok(Err(error)) => error,
                Err(_) => IpcError::Silent,
            };
            if news.send(News::Lost(error.to_string())).await.is_err() {
                return;
            }
            tokio::time::sleep(RETRY).await;
        }
    });
    receiver
}

/// Pass on everything the daemon sends until the connection ends, and say why it
/// did.
pub async fn relay<T: Transport>(client: IpcClient<T>, news: &mpsc::Sender<News>) -> IpcError {
    let welcome = client.welcome().clone();
    let mut updates = match client.subscribe(HISTORY_SECS).await {
        Ok(updates) => updates,
        Err(error) => return error,
    };
    if news.send(News::Connected(welcome)).await.is_err() {
        return IpcError::ConnectionClosed;
    }
    loop {
        match updates.next().await {
            Ok(update) => {
                if news.send(News::Update(Box::new(update))).await.is_err() {
                    return IpcError::ConnectionClosed;
                }
            }
            Err(error) => return error,
        }
    }
}

/// Everything a client knows.
#[derive(Debug, Clone, Default)]
pub struct View {
    /// The daemon it is connected to, or was last.
    pub daemon: Option<Welcome>,
    /// Why there is no connection, and since when. `None` while there is one.
    pub lost: Option<(String, Instant)>,
    /// The last state received, however old.
    pub state: Option<DaemonState>,
    /// The last health report received.
    pub health: HealthReport,
    /// The last hour.
    pub history: History,
    /// The last 24 hours, with an average for each minute.
    pub day: History,
    /// How well the settings do.
    pub tuning: TuningReport,
    /// When the last tick arrived.
    heard: Option<Instant>,
}

impl View {
    /// Take in what happened.
    pub fn apply(&mut self, news: News, now: Instant) {
        match news {
            News::Connected(welcome) => self.daemon = Some(welcome),
            News::Lost(reason) => {
                let since = self.lost.take().map_or(now, |(_, since)| since);
                self.lost = Some((reason, since));
            }
            News::Update(update) => {
                self.lost = None;
                match *update {
                    Update::Snapshot {
                        state,
                        health,
                        history,
                        day,
                        tuning,
                    } => {
                        self.health = health;
                        self.history = history;
                        self.day = *day;
                        self.tuning = *tuning;
                        self.tick(*state, now);
                    }
                    Update::Tick { state } => {
                        self.history.extend(&state.frame(), HISTORY_SECS);
                        self.tick(*state, now);
                    }
                    Update::Health { health } => self.health = health,
                    Update::Tuning { tuning } => self.tuning = tuning,
                    Update::Alive | Update::Unknown => {}
                }
            }
        }
    }

    /// Take in a state.
    fn tick(&mut self, state: DaemonState, now: Instant) {
        self.state = Some(state);
        self.heard = Some(now);
    }

    /// How old the last tick is.
    #[must_use]
    pub fn age(&self, now: Instant) -> Duration {
        let heard = self.heard.map(|heard| now.saturating_duration_since(heard));
        let state_age = self.state.as_ref().map_or(Duration::ZERO, age_by_clock);
        // The first state after connecting can be old, if the loop hangs. The
        // clock alone would be fooled by being set back.
        heard.unwrap_or_default().max(state_age)
    }

    /// Whether what is shown is what is happening.
    #[must_use]
    pub fn is_live(&self, now: Instant) -> bool {
        let fresh = |state: &DaemonState| self.age(now) < verdict::stale_after(state);
        self.lost.is_none() && self.state.as_ref().is_some_and(fresh)
    }

    /// How things are.
    #[must_use]
    pub fn verdict(&self, now: Instant) -> Verdict {
        match (&self.lost, &self.state) {
            (Some((reason, since)), _) => {
                Verdict::lost(reason, now.saturating_duration_since(*since))
            }
            (None, None) => Verdict::connecting(),
            (None, Some(state)) => judge(state, &self.health, self.age(now)),
        }
    }
}

/// How old a state is, going by the clock.
#[must_use]
pub fn age_by_clock(state: &DaemonState) -> Duration {
    if state.tick == 0 {
        return Duration::ZERO;
    }
    Duration::from_millis(unix_millis_now().saturating_sub(state.at_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{FakeDaemon, sample_state};

    /// A state as of now.
    fn fresh() -> DaemonState {
        let mut state = sample_state();
        state.at_ms = unix_millis_now();
        for sensor in &mut state.sensors {
            sensor.value = Some(50.0);
        }
        state
    }

    #[tokio::test]
    async fn it_follows_a_daemon_and_notices_when_it_goes_away() {
        let daemon = FakeDaemon::new(fresh());
        let (news, mut inbox) = mpsc::channel(16);
        let client = daemon.client().await;
        tokio::spawn(async move {
            let error = relay(client, &news).await;
            drop(news.send(News::Lost(error.to_string())).await);
        });
        let mut view = View::default();
        let now = Instant::now();
        assert_eq!(view.verdict(now).level, Level::Warning, "connecting");
        for _ in 0..2 {
            view.apply(inbox.recv().await.expect("news"), now);
        }
        assert!(view.is_live(now));
        assert!(view.verdict(now).level < Level::Warning);

        // The old state stays on screen, but is no longer called live.
        view.apply(News::Lost("gone".to_owned()), now);
        assert!(!view.is_live(now) && view.state.is_some());
        assert_eq!(view.verdict(now).level, Level::Critical);
    }

    #[test]
    fn a_loop_that_stops_is_noticed_although_the_daemon_is_alive() {
        let (mut view, now) = (View::default(), Instant::now());
        let state = Box::new(fresh());
        view.apply(News::Update(Box::new(Update::Tick { state })), now);
        assert!(view.is_live(now));
        let later = now + Duration::from_secs(10);
        view.apply(News::Update(Box::new(Update::Alive)), later);
        assert!(!view.is_live(later));
        assert_eq!(view.verdict(later).level, Level::Critical);
    }

    #[test]
    fn a_stale_first_state_is_not_live() {
        let mut state = fresh();
        state.at_ms -= 60_000;
        let (mut view, now) = (View::default(), Instant::now());
        let state = Box::new(state);
        view.apply(News::Update(Box::new(Update::Tick { state })), now);
        assert!(!view.is_live(now));
    }
}
