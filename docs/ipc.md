# IPC Subsystem

**Module path:** `smartfans::ipc`

## Responsibility

Provide local communication between the daemon and its clients (`smartfansctl`, `smartfans-tui`). The daemon exposes a Unix domain socket; clients connect, send a request, receive a response, and optionally keep the connection open for streaming state (future extension). All hardware control remains in the daemon — clients observe and command, never act directly.

---

## Wire Protocol

**Transport:** Unix domain socket at `DaemonConfig::ipc_socket_path` (default `/run/fanctld/sock`).

**Permissions:** Socket is group-owned by `fanctl`. Both `smartfansctl` and `smartfans-tui` require membership in this group. The daemon creates the socket with mode `0660`.

**Frame format:**
```
┌──────────────────────┬────────────────────────────────────────┐
│  4 bytes (big-endian │  N bytes (UTF-8 JSON payload)          │
│  u32): payload length│                                        │
└──────────────────────┴────────────────────────────────────────┘
```

Maximum payload: 4 MiB (`4 * 1024 * 1024` bytes). Frames exceeding this limit are rejected with `IpcError::FrameTooLarge` and the connection is closed.

**Request–response model:** One request per connection is the simplest contract; keep-alive connections are supported (the server reads requests in a loop on the same connection) but clients may close after each response.

---

## Public API

### Error type

```rust
#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("frame too large: {size} bytes (max {max})")]
    FrameTooLarge { size: usize, max: usize },

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("connection closed by peer")]
    ConnectionClosed,

    #[error("daemon returned error: {message}")]
    DaemonError { message: String },

    #[error("socket {path} not found — is smartfansd running?")]
    SocketNotFound { path: std::path::PathBuf },
}
```

### Request messages

```rust
/// All requests a client can send to the daemon.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Return the full daemon state snapshot.
    GetState,

    /// Return the currently-active config as TOML text.
    GetConfig,

    /// Replace the active config with the provided TOML.
    ///
    /// The daemon validates the new config before applying it.
    /// Returns `Response::Ok` on success or `Response::Error` on failure.
    /// The daemon's config file on disk is NOT updated — this is an
    /// in-memory override until the next `Reload` or restart.
    SetConfig { toml: String },

    /// Reload the config from disk (equivalent to `kill -HUP <pid>`).
    Reload,

    /// Pin a fan group to a fixed duty cycle for a limited time.
    ///
    /// Useful for manually testing curves without editing the config.
    /// The override bypasses the control loop's computed duty.
    /// Setting `duty = None` or waiting for `timeout_secs` cancels the override.
    Override {
        group: GroupId,
        /// Duty as a fraction [0.0, 1.0], or `None` to cancel.
        duty_fraction: Option<f32>,
        /// How long the override lasts. `None` means indefinite (until cancelled).
        timeout_secs: Option<u64>,
    },

    /// Start a characterization sweep on the listed fan groups. Other groups
    /// continue normal closed-loop control. Rejected if a job is already
    /// running or any step is outside a target group's `[floor, ceiling]`.
    /// See [`characterization.md`](characterization.md) for the workflow.
    StartCharacterization {
        groups: Vec<GroupId>,
        /// Duty fractions to step through, in `[0, 1]`.
        duty_steps: Vec<f32>,
        /// Seconds to hold each step.
        hold_secs: u32,
        /// Optional CSV output path. `None` → default `/var/lib/smartfans/characterize-<ms>.csv`.
        csv_path: Option<std::path::PathBuf>,
        /// Optional per-job sensor panic temperature (°C). `None` → derive
        /// from each rule's `hard_limit_c`.
        abort_on_sensor_c: Option<f32>,
    },

    /// Cancel any in-progress characterization job.
    CancelCharacterization,

    /// Return the current characterization job's status. `running = false`
    /// when no job is in progress.
    GetCharacterizationStatus,
}
```

While a characterization job is in progress the daemon **rejects** `SetConfig`
and `Reload` requests with an `Error` response — the job assumes the rules are
stable for its duration. Cancel or wait for the job first.

### Response messages

```rust
/// All responses the daemon can send.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// Successful response to `GetState`.
    State(DaemonState),

    /// Successful response to `GetConfig`.
    Config { toml: String },

    /// Acknowledgment for `SetConfig`, `Reload`, `Override`, or `CancelCharacterization`.
    Ok,

    /// Error response. Sent instead of any other variant when the daemon
    /// cannot fulfill the request.
    Error { message: String },

    /// Successful response to `StartCharacterization`.
    CharacterizationStarted {
        csv_path: std::path::PathBuf,
        total_secs: u64,
    },

    /// Successful response to `GetCharacterizationStatus`. `running = false`
    /// when no job is in progress; the other fields are `None` in that case.
    CharacterizationStatus {
        running: bool,
        current_step: Option<usize>,
        current_duty_fraction: Option<f32>,
        seconds_remaining_in_step: Option<u32>,
        csv_path: Option<std::path::PathBuf>,
    },
}
```

### Daemon state snapshot

```rust
/// Complete daemon state at a single point in time.
///
/// Returned by `GetState`. All fields are serializable for JSON transport.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DaemonState {
    /// Raw sensor readings from the most recent poll.
    pub sensors: std::collections::HashMap<SensorId, SensorSnapshot>,

    /// Hysteresis-smoothed sensor values the controller is acting on.
    pub smoothed_sensors: std::collections::HashMap<SensorId, f32>,

    /// Current commanded duty per group (as fraction [0.0, 1.0]).
    pub commands: std::collections::HashMap<GroupId, f32>,

    /// Most-recent tach reading per group (RPM). `None` if unavailable.
    pub tachs: std::collections::HashMap<GroupId, Option<u32>>,

    /// Which rule is the binding constraint for each group right now.
    pub binding_rules: std::collections::HashMap<GroupId, String>,

    /// Current safety subsystem status.
    pub safety_status: SafetyStatus,

    /// Active overrides (group → remaining seconds, `None` = indefinite).
    pub overrides: std::collections::HashMap<GroupId, Option<u64>>,

    /// Telemetry ring: recent frames in chronological order.
    ///
    /// Up to **300 frames** — five minutes at the default 1 Hz poll
    /// interval — long enough for the TUI's correlation view to find
    /// meaningful transitions.
    pub history: Vec<crate::telemetry::TelemetryFrame>,

    /// Snapshot of the currently-running characterization job, or `None`
    /// when no job is active.
    pub characterization: Option<CharacterizationSnapshot>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CharacterizationSnapshot {
    pub groups: Vec<GroupId>,
    /// Zero-based index of the current step.
    pub current_step: usize,
    pub total_steps: usize,
    pub current_duty_fraction: f32,
    pub seconds_remaining_in_step: u32,
    pub csv_path: std::path::PathBuf,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SensorSnapshot {
    /// Celsius.
    pub value: f32,
    /// Unix epoch milliseconds.
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyStatus {
    Ok,
    Warning { message: String },
    SafeHigh { reason: String },
    Released { reason: String },
}
```

---

## Transport Abstraction

Separates framing and serialization from socket I/O, enabling in-memory transports for unit tests.

```rust
/// Byte-level transport for IPC frames.
#[async_trait::async_trait]
pub trait Transport: Send {
    /// Write a length-prefixed frame.
    async fn send_frame(&mut self, payload: &[u8]) -> Result<(), IpcError>;

    /// Read one length-prefixed frame.
    async fn recv_frame(&mut self) -> Result<Vec<u8>, IpcError>;
}

/// Production transport over a `tokio::net::UnixStream`.
pub struct UnixTransport {
    stream: tokio::net::UnixStream,
}

impl UnixTransport {
    pub fn new(stream: tokio::net::UnixStream) -> Self;
}

#[async_trait::async_trait]
impl Transport for UnixTransport { ... }

/// In-memory transport pair for tests. Both ends are connected via
/// in-process channels; no sockets or OS resources are used.
pub struct InMemoryTransport {
    sender: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
}

impl InMemoryTransport {
    /// Create a connected pair: `(client_side, server_side)`.
    pub fn pair() -> (Self, Self);
}

#[async_trait::async_trait]
impl Transport for InMemoryTransport { ... }
```

---

## IPC Server

```rust
/// Listens on the Unix socket and dispatches requests to handlers.
pub struct IpcServer {
    socket_path: std::path::PathBuf,
    /// Shared daemon state, written by the control loop each tick.
    state: std::sync::Arc<tokio::sync::RwLock<DaemonState>>,
    /// Channel to trigger a config reload (write path).
    reload_tx: tokio::sync::mpsc::Sender<ReloadRequest>,
    /// Channel to apply or cancel an override (write path).
    override_tx: tokio::sync::mpsc::Sender<OverrideCommand>,
}

impl IpcServer {
    pub fn new(
        socket_path: std::path::PathBuf,
        state: std::sync::Arc<tokio::sync::RwLock<DaemonState>>,
        reload_tx: tokio::sync::mpsc::Sender<ReloadRequest>,
        override_tx: tokio::sync::mpsc::Sender<OverrideCommand>,
    ) -> Self;

    /// Bind the socket, set permissions, and start accepting connections.
    ///
    /// Each accepted connection is handled in its own Tokio task.
    /// Returns when `cancellation_token` is cancelled (clean shutdown).
    pub async fn run(
        self,
        cancellation_token: tokio_util::sync::CancellationToken,
    ) -> Result<(), IpcError>;
}

/// Dispatch one request to the appropriate handler.
///
/// Pure function (no I/O except through the provided shared state and channels).
/// Extracted for unit testing without a live socket.
pub async fn handle_request(
    request: Request,
    state: &tokio::sync::RwLock<DaemonState>,
    reload_tx: &tokio::sync::mpsc::Sender<ReloadRequest>,
    override_tx: &tokio::sync::mpsc::Sender<OverrideCommand>,
) -> Response;

/// Internal: reload request sent from IPC handler to main loop.
pub struct ReloadRequest;

/// Internal: override command sent from IPC handler to main loop.
pub struct OverrideCommand {
    pub group: GroupId,
    pub duty_fraction: Option<f32>,
    pub timeout_secs: Option<u64>,
}
```

---

## IPC Client

```rust
/// Client for the daemon IPC socket.
///
/// Generic over `Transport` so tests can use `InMemoryTransport`.
pub struct IpcClient<T: Transport> {
    transport: T,
}

impl IpcClient<UnixTransport> {
    /// Connect to the daemon socket at `path`.
    ///
    /// Returns `IpcError::SocketNotFound` with a helpful message if the
    /// socket does not exist (daemon not running).
    pub async fn connect(path: &std::path::Path) -> Result<Self, IpcError>;
}

impl<T: Transport> IpcClient<T> {
    pub fn new(transport: T) -> Self;

    /// Fetch the full daemon state.
    pub async fn get_state(&mut self) -> Result<DaemonState, IpcError>;

    /// Fetch the current config as TOML text.
    pub async fn get_config(&mut self) -> Result<String, IpcError>;

    /// Push a new config. The daemon validates before applying.
    pub async fn set_config(&mut self, toml: String) -> Result<(), IpcError>;

    /// Trigger a reload from disk.
    pub async fn reload(&mut self) -> Result<(), IpcError>;

    /// Set or cancel a duty override on a fan group.
    pub async fn set_override(
        &mut self,
        group: GroupId,
        duty_fraction: Option<f32>,
        timeout_secs: Option<u64>,
    ) -> Result<(), IpcError>;
}
```

---

## Integration Points

| Component | Role |
|---|---|
| Control loop | Writes `DaemonState` to `Arc<RwLock<DaemonState>>` each tick |
| IPC server | Reads `DaemonState` on `GetState`; sends `ReloadRequest`/`OverrideCommand` on write requests |
| Main loop | Receives `ReloadRequest` and `OverrideCommand` channels; processes them between ticks |
| `smartfansctl` | Uses `IpcClient<UnixTransport>` |
| `smartfans-tui` | Uses `IpcClient<UnixTransport>` via `tui::client` wrapper |
| Tests | Use `IpcClient<InMemoryTransport>` + `handle_request()` directly |

---

## Test Strategy

### Unit tests — `handle_request()`

No socket, no network. Construct an `Arc<RwLock<DaemonState>>` with known data.

- `GetState` → `Response::State(...)` containing the seeded data.
- `GetConfig` → `Response::Config { toml }` where `toml` round-trips to the same `Config`.
- `SetConfig { toml: invalid_toml }` → `Response::Error { message: ... }`.
- `SetConfig { toml: valid_toml }` → `Response::Ok`; verify `reload_tx` received a `ReloadRequest`.
- `Override { group: unknown, ... }` → `Response::Error`.
- `Override { group: known, duty_fraction: Some(0.5), timeout_secs: Some(10) }` → `Response::Ok`; verify `override_tx` received the command.

### Unit tests — frame encoding

- Encode a `Request::GetState` as JSON, wrap in a length-prefixed frame, decode the frame, deserialize → original request.
- Frame with `size > 4 MiB` → `IpcError::FrameTooLarge`.
- Frame with truncated payload → `IpcError::Io` or `IpcError::ConnectionClosed`.

### Integration tests — real Unix socket

Spawn an `IpcServer` against a temp directory socket; connect with `IpcClient<UnixTransport>`:

- Send `GetState` → receive `Response::State` with non-empty fields.
- Send `Reload` → receive `Response::Ok`; verify main loop gets the `ReloadRequest`.
- Two concurrent clients: both get correct `GetState` responses without interleaving.
- Client disconnects mid-request (drops connection) → server logs a warning, continues serving other clients.

### Integration tests — `smartfansctl` CLI

Spawn a full daemon against a tmpfs mock; invoke `smartfansctl status`, `smartfansctl config get`, etc. as subprocesses. Assert stdout and exit code.
