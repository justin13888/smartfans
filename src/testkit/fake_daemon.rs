//! [`FakeDaemon`] — serves canned IPC responses for client and TUI tests.

use crate::ipc::{DaemonState, InMemoryTransport, Request, Response, Transport};

/// A stand-in daemon that answers IPC requests with canned data.
///
/// Pair an [`InMemoryTransport`] with a [`crate::ipc::IpcClient`], spawn
/// [`serve`](FakeDaemon::serve) on the server end, and drive the client as if
/// a real daemon were running.
pub struct FakeDaemon {
    /// State returned for [`Request::GetState`].
    state: DaemonState,
    /// TOML returned for [`Request::GetConfig`].
    config_toml: String,
    /// Response returned for [`Request::SetConfig`].
    set_config_response: Response,
}

impl FakeDaemon {
    /// Create a fake daemon that serves `state` and accepts every command.
    #[must_use]
    pub fn new(state: DaemonState) -> Self {
        Self {
            state,
            config_toml: String::new(),
            set_config_response: Response::Ok,
        }
    }

    /// Set the TOML text returned for [`Request::GetConfig`].
    #[must_use]
    pub fn with_config(mut self, toml: String) -> Self {
        self.config_toml = toml;
        self
    }

    /// Make [`Request::SetConfig`] fail with the given error message.
    #[must_use]
    pub fn with_set_config_error(mut self, message: String) -> Self {
        self.set_config_response = Response::Error { message };
        self
    }

    /// Serve requests on `transport` until the peer disconnects.
    ///
    /// Intended to be spawned as a Tokio task.
    pub async fn serve(self, mut transport: InMemoryTransport) {
        while let Ok(frame) = transport.recv_frame().await {
            let response = match serde_json::from_slice::<Request>(&frame) {
                Ok(Request::GetState) => Response::State(Box::new(self.state.clone())),
                Ok(Request::GetConfig) => Response::Config {
                    toml: self.config_toml.clone(),
                },
                Ok(Request::SetConfig { .. }) => self.set_config_response.clone(),
                Ok(Request::Reload | Request::Override { .. }) => Response::Ok,
                Err(err) => Response::Error {
                    message: format!("malformed request: {err}"),
                },
            };
            let Ok(payload) = serde_json::to_vec(&response) else {
                break;
            };
            if transport.send_frame(&payload).await.is_err() {
                break;
            }
        }
    }
}
