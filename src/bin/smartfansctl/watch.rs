//! `smartfansctl watch`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use smartfans::client::{News, View, follow};
use smartfans::ipc::Update;

/// Print events and changes of the verdict as they happen.
pub async fn run(socket: PathBuf, json: bool) -> Result<ExitCode, String> {
    let mut news = follow(socket, "smartfansctl");
    let mut view = View::default();
    let mut printer = Printer::default();
    // A loop that hangs sends nothing, so look at the time as well.
    let mut clock = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            item = news.recv() => {
                let Some(item) = item else {
                    return Err("the connection task ended".to_owned());
                };
                if json {
                    println!("{}", to_json(&item)?);
                }
                view.apply(item, Instant::now());
            }
            _ = clock.tick() => {}
        }
        if !json {
            for line in printer.lines(&view, Instant::now()) {
                println!("{line}");
            }
        }
    }
}

/// One line of JSON for something that happened.
fn to_json(news: &News) -> Result<String, String> {
    let text = match news {
        News::Connected(welcome) => serde_json::to_string(welcome),
        News::Update(update) => serde_json::to_string::<Update>(update),
        News::Lost(reason) => serde_json::to_string(&serde_json::json!({
            "type": "lost",
            "reason": reason,
        })),
    };
    text.map_err(|error| error.to_string())
}

/// Remembers what was printed.
#[derive(Default)]
struct Printer {
    /// The last verdict's headline.
    headline: String,
    /// The next event's number, once there was one.
    next_event: Option<u64>,
}

impl Printer {
    /// What is new since the last call.
    fn lines(&mut self, view: &View, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        let events = &view.health.events;
        let latest = events.back().map(|event| event.seq + 1);
        if view.state.is_some() {
            // What happened before is in the journal. A restarted daemon that
            // lost its log starts counting again.
            let next = self.next_event.or(latest).unwrap_or(0);
            let next = if latest.is_some_and(|latest| latest < next) {
                0
            } else {
                next
            };
            let new = events.iter().filter(|event| event.seq >= next);
            lines.extend(new.map(|event| event.message.clone()));
            self.next_event = Some(latest.unwrap_or(next));
        }
        let verdict = view.verdict(now);
        if verdict.headline != self.headline {
            lines.push(format!("{}: {}", verdict.headline, verdict.detail));
            self.headline = verdict.headline;
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartfans::health::{Health, HealthReport, Severity};
    use smartfans::testkit::sample_state;

    #[test]
    fn every_event_is_printed_once_and_old_ones_are_not() {
        let (health, now) = (Health::default(), Instant::now());
        health.note(Severity::Notice, "before");
        let mut view = View::default();
        view.state = Some(sample_state());
        view.health = HealthReport::clone(&health.report());
        let mut printer = Printer::default();
        assert_eq!(printer.lines(&view, now).len(), 1, "only the verdict");

        health.note(Severity::Warning, "one");
        health.note(Severity::Warning, "two");
        view.health = HealthReport::clone(&health.report());
        assert_eq!(printer.lines(&view, now), ["one", "two"]);
        assert!(printer.lines(&view, now).is_empty());

        view.apply(News::Lost("it left".to_owned()), now);
        assert!(printer.lines(&view, now)[0].starts_with("NOT CONNECTED: it left"));
    }
}
