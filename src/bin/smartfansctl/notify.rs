//! `smartfansctl notify`: desktop notifications, for who wants them.
//!
//! It talks to the desktop through `busctl`, which comes with systemd.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use smartfans::client::{Level, View, follow};
use smartfans::health::Severity;
use tokio::process::Command;

/// How long a connection or a tick must be missing. A restart takes a moment.
const GRACE: Duration = Duration::from_secs(15);

/// Something to tell the user.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Alert {
    /// Whether it must not go away by itself.
    critical: bool,
    /// The title.
    title: String,
    /// The text.
    body: String,
}

/// Show a notification for every new problem, and when all are over.
pub async fn run(socket: PathBuf) -> Result<ExitCode, String> {
    let server = call(&["GetServerInformation"]).await.map_err(|error| {
        format!(
            "this session has no notification service, so there is nothing to show problems \
             with ({error}). On a machine without a desktop, use the metrics or the journal \
             instead: systemctl --user disable smartfans-notify"
        )
    })?;
    eprintln!("Notifying through {server}");

    let mut news = follow(socket, "smartfansctl notify");
    let mut view = View::default();
    let mut shown: BTreeMap<String, String> = BTreeMap::new();
    let mut clock = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            item = news.recv() => match item {
                Some(item) => view.apply(item, Instant::now()),
                None => return Err("the connection task ended".to_owned()),
            },
            _ = clock.tick() => {}
        }
        // Until the first answer, only its absence is worth a notification.
        let current = alerts(&view, Instant::now());
        let had_some = !shown.is_empty();
        for (key, alert) in &current {
            if !shown.contains_key(key) {
                shown.insert(key.clone(), show(alert).await?);
            }
        }
        // Without a connection, nobody knows whether a problem is over.
        if view.lost.is_some() {
            continue;
        }
        let over: Vec<_> = shown
            .keys()
            .filter(|key| !current.contains_key(*key))
            .cloned()
            .collect();
        for id in over.iter().filter_map(|key| shown.remove(key)) {
            // Most likely the user dismissed it.
            drop(call(&["CloseNotification", "u", &id]).await);
        }
        if had_some && shown.is_empty() {
            let verdict = view.verdict(Instant::now());
            show(&Alert {
                critical: false,
                title: "Fans: working again".to_owned(),
                body: verdict.detail,
            })
            .await?;
        }
    }
}

/// Everything worth a notification, by what it is about.
fn alerts(view: &View, now: Instant) -> BTreeMap<String, Alert> {
    let mut alerts = BTreeMap::new();
    let problems = view.health.problems.iter();
    for problem in problems.filter(|problem| problem.severity > Severity::Notice) {
        let alert = Alert {
            critical: problem.severity == Severity::Critical,
            title: "Fans: problem".to_owned(),
            body: format!("{}\n{}", problem.message, problem.remedy),
        };
        alerts.insert(problem.key.clone(), alert);
    }
    let verdict = view.verdict(now);
    let gone = view
        .lost
        .as_ref()
        .is_some_and(|(_, since)| now.saturating_duration_since(*since) > GRACE);
    let stuck = view.lost.is_none()
        && alerts.is_empty()
        && verdict.level == Level::Critical
        && view.age(now) > GRACE;
    if gone || stuck {
        let remedy = verdict.remedy.unwrap_or_default();
        let alert = Alert {
            critical: true,
            title: format!("Fans: {}", verdict.headline.to_lowercase()),
            body: format!("{}\n{remedy}", verdict.detail),
        };
        alerts.insert("connection".to_owned(), alert);
    }
    alerts
}

/// Show a notification and return its ID.
async fn show(alert: &Alert) -> Result<String, String> {
    let urgency = if alert.critical { "2" } else { "1" };
    let body = alert.body.replace('&', "&amp;").replace('<', "&lt;");
    let arguments = [
        "Notify",
        "susssasa{sv}i",
        "smartfans",
        "0",
        "dialog-warning",
        &alert.title,
        &body,
        "0",
        "1",
        "urgency",
        "y",
        urgency,
        "-1",
    ];
    let id = call(&arguments)
        .await
        .map_err(|error| format!("a problem could not be shown ({error}): {}", alert.body))?;
    Ok(id.trim_start_matches("u ").to_owned())
}

/// Call a method of the desktop's notification service.
async fn call(arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("busctl")
        .args(["--user", "--timeout=10", "call", "--"])
        .args([
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        ])
        .args(arguments)
        .output()
        .await
        .map_err(|error| format!("running busctl: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smartfans::client::News;
    use smartfans::health::{Health, HealthReport};

    #[test]
    fn every_problem_has_an_alert_but_notices_do_not() {
        let health = Health::default();
        health.raise("a", Severity::Notice, "fine", "");
        health.raise("b", Severity::Warning, "a fan stalled", "look at it");
        health.raise("c", Severity::Critical, "too hot", "");
        let mut view = View::default();
        view.health = HealthReport::clone(&health.report());
        let alerts = alerts(&view, Instant::now());
        assert_eq!(alerts.keys().collect::<Vec<_>>(), ["b", "c"]);
        assert!(!alerts["b"].critical && alerts["c"].critical);
        assert_eq!(alerts["b"].body, "a fan stalled\nlook at it");
    }

    #[test]
    fn a_restart_is_not_worth_an_alert_but_an_absence_is() {
        let (mut view, now) = (View::default(), Instant::now());
        view.apply(News::Lost("connection refused".to_owned()), now);
        assert!(alerts(&view, now + Duration::from_secs(10)).is_empty());
        let later = now + Duration::from_secs(20);
        view.apply(News::Lost("connection refused".to_owned()), later);
        assert!(alerts(&view, later)["connection"].critical);
    }
}
