//! [`FakeDaemon`] — the real server with nothing behind it, for client tests.

use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::health::Health;
use crate::ipc::{
    CharacterizationStartResult, Command, DaemonState, Feed, InMemoryTransport, IpcClient,
    serve_connection,
};

/// A daemon without a control loop. It accepts every command and does nothing.
pub struct FakeDaemon {
    /// What clients are told. Publish to it to make something happen.
    pub feed: Feed,
    /// Why every command is refused, if it is.
    refusal: Option<String>,
}

impl FakeDaemon {
    /// A daemon that has just published `state`.
    #[must_use]
    pub fn new(state: DaemonState) -> Self {
        let feed = Feed::new(Health::default(), "# fake config\n");
        feed.publish(state);
        Self {
            feed,
            refusal: None,
        }
    }

    /// Refuse every command for this reason.
    #[must_use]
    pub fn refusing(mut self, reason: &str) -> Self {
        self.refusal = Some(reason.to_owned());
        self
    }

    /// A connected client.
    ///
    /// # Panics
    ///
    /// Panics if the two do not understand each other.
    pub async fn client(&self) -> IpcClient<InMemoryTransport> {
        let (client, server) = InMemoryTransport::pair();
        let (commands, mut inbox) = mpsc::channel(4);
        tokio::spawn(serve_connection(server, self.feed.clone(), commands));
        let refusal = self.refusal.clone();
        tokio::spawn(async move {
            while let Some(command) = inbox.recv().await {
                let outcome = refusal.clone().map_or(Ok(()), Err);
                // A client that left does not care.
                match command {
                    Command::Reload { reply, .. } | Command::Override { reply, .. } => {
                        drop(reply.send(outcome));
                    }
                    Command::StartCharacterization { reply, .. } => {
                        drop(reply.send(outcome.map(|()| CharacterizationStartResult {
                            csv_path: PathBuf::from("/tmp/characterize.csv"),
                            total_secs: 600,
                        })));
                    }
                    Command::CancelCharacterization => {}
                }
            }
        });
        let client = IpcClient::hello(client, "test").await;
        client.expect("a client of the same version")
    }
}
