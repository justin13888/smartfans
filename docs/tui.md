# TUI

**Module path:** `smartfans::tui`
**Binary:** `smartfans-tui`

## Responsibility

Provide an interactive terminal UI for monitoring and tuning the daemon. Runs **unprivileged** — requires only membership in the `fanctl` group to access the IPC socket. Never reads sysfs, never writes PWM files. All hardware interaction is delegated to the daemon via IPC.

---

## Dependencies

Add to `Cargo.toml` when implementing:

```toml
[dependencies]
ratatui = "0.27"
crossterm = "0.28"
```

---

## Architecture

The TUI is an event loop with two input sources:

1. **Keyboard events** from `crossterm::event::poll()` — drive tab switching, navigation, and editing.
2. **Tokio interval** (default 1 s) — triggers a `GetState` IPC request and refreshes the display.

The TUI holds a local copy of the most recent `DaemonState`. All rendering reads from this cached copy; it is only refreshed from the daemon on each interval tick or on user-triggered actions.

```
crossterm event  ──► App::handle_key()
                         │
                         ▼
Tokio interval   ──► App::refresh()  ──► IpcClient::get_state()  ──► daemon
                         │
                         ▼
                    ratatui::Terminal::draw(render_fn)
```

---

## Public API

### Application state

```rust
/// Top-level TUI application state.
pub struct App {
    /// Currently displayed tab.
    pub current_tab: Tab,
    /// Most recent daemon state snapshot. `None` before the first successful refresh.
    pub daemon_state: Option<DaemonState>,
    /// Error message to display in the status bar. Cleared on next successful refresh.
    pub last_error: Option<String>,
    /// IPC connection to the daemon.
    client: IpcClient<UnixTransport>,
    /// Per-tab state.
    pub monitor_tab: MonitorTab,
    pub rules_tab: RulesTab,
    pub debug_tab: DebugTab,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Monitor,
    Rules,
    Debug,
}

impl App {
    /// Connect to the daemon and initialize all tab state.
    pub async fn new(socket_path: &std::path::Path) -> Result<Self, TuiError>;

    /// Refresh `daemon_state` from the daemon over IPC.
    ///
    /// On success, feeds new data to each tab's update method.
    /// On failure, sets `last_error` and leaves `daemon_state` unchanged.
    pub async fn refresh(&mut self);

    /// Handle one keyboard event.
    ///
    /// Tab-switch keys: `1` / `2` / `3` or `F1` / `F2` / `F3`.
    /// `q` or `Ctrl-C`: signal clean exit.
    /// Other keys are forwarded to the active tab.
    pub fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> EventOutcome;
}

/// Outcome of a key event.
pub enum EventOutcome {
    Continue,
    Quit,
}

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("IPC error: {0}")]
    Ipc(#[from] IpcError),
    #[error("terminal error: {0}")]
    Terminal(#[from] std::io::Error),
}
```

### TUI entry point

```rust
/// Initialize the terminal, run the event loop, and restore the terminal on exit.
pub async fn run(socket_path: &std::path::Path) -> Result<(), TuiError>;
```

---

## Tab: Monitor

Displays every sensor and every fan group in a single table with a 60-second sparkline.

```rust
pub struct MonitorTab {
    /// Rolling 60-point history of sensor values (Celsius) per sensor.
    pub sensor_sparklines: std::collections::HashMap<SensorId, std::collections::VecDeque<f32>>,
    /// Rolling 60-point history of duty fractions per group.
    pub duty_sparklines: std::collections::HashMap<GroupId, std::collections::VecDeque<f32>>,
    /// Rolling 60-point history of tach RPM per group.
    pub tach_sparklines: std::collections::HashMap<GroupId, std::collections::VecDeque<u32>>,
}

impl MonitorTab {
    pub fn new() -> Self;

    /// Ingest a new `DaemonState` snapshot.
    ///
    /// Appends the latest values to each sparkline deque,
    /// dropping the oldest value when length exceeds 60.
    pub fn update(&mut self, state: &DaemonState);
}
```

**Rendered layout (one row per sensor/group):**

```
┌──────────────────────────────────────────────────────────────────────────────┐
│ MONITOR                                                          [1] [2] [3] │
├─────────────────┬────────┬──────────┬─────────┬───────┬──────────────────────┤
│ Sensor / Group  │Current │ Smoothed │ Command │  Tach │ Last 60s             │
├─────────────────┼────────┼──────────┼─────────┼───────┼──────────────────────┤
│ cpu_tctl        │ 78.3°C │  77.0°C  │    —    │   —   │ ▂▃▄▄▅▄▃▃▃▄▄▅▅▄▃▂   │
│ gpu_junction    │ 65.1°C │  65.0°C  │    —    │   —   │ ▃▃▃▄▄▄▄▃▃▃▃▃▃▃▃▃   │
│ nvme_composite  │ 42.0°C │  42.0°C  │    —    │   —   │ ▂▂▂▂▂▂▂▂▂▂▂▂▂▂▂▂   │
├─────────────────┼────────┼──────────┼─────────┼───────┼──────────────────────┤
│ front_intake    │    —   │    —     │  50.2%  │ 847r  │ ▃▃▃▃▃▃▄▄▄▄▄▄▄▄▄▄   │
│ top_exhaust     │    —   │    —     │  39.6%  │ 623r  │ ▂▂▂▂▃▃▃▃▃▃▃▃▃▃▃▃   │
└─────────────────┴────────┴──────────┴─────────┴───────┴──────────────────────┘
│ Safety: OK                                           Last update: 0.3s ago   │
└──────────────────────────────────────────────────────────────────────────────┘
```

---

## Tab: Rules

Displays the current rules from the daemon config. Supports inline editing.

```rust
pub struct RulesTab {
    /// Index of the selected rule (0-based).
    pub selected_rule: usize,
    /// Whether the selected rule is being edited.
    pub edit_mode: bool,
    /// Buffer for the TOML text being edited.
    pub edit_buffer: String,
    /// Validation error from the last `SetConfig` attempt. Shown inline.
    pub validation_error: Option<String>,
    /// Preview: what duty each group would command at current sensor readings
    /// with the edited config (populated before sending to daemon).
    pub preview_commands: Option<std::collections::HashMap<GroupId, f32>>,
}

impl RulesTab {
    pub fn new() -> Self;

    /// Enter edit mode for the selected rule.
    /// Populates `edit_buffer` with the serialized TOML for that rule.
    pub fn begin_edit(&mut self, daemon_state: &DaemonState);

    /// Submit the edited buffer to the daemon via `IpcClient::set_config`.
    ///
    /// On success: clears `edit_buffer`, exits edit mode, clears `validation_error`.
    /// On failure: populates `validation_error` with the daemon's error message.
    pub async fn submit_edit(&mut self, client: &mut IpcClient<UnixTransport>) -> Result<(), TuiError>;

    /// Cancel edit mode without sending anything.
    pub fn cancel_edit(&mut self);

    /// Handle a key press in edit mode (character input, backspace, Enter, Esc).
    pub fn handle_key_edit(&mut self, key: crossterm::event::KeyEvent);

    /// Handle a key press in browse mode (j/k or arrow keys to select rule).
    pub fn handle_key_browse(&mut self, key: crossterm::event::KeyEvent, rule_count: usize);
}
```

**Edit flow:**
1. Navigate to a rule with `j`/`k`.
2. Press `e` to enter edit mode — the rule's fields become a TOML snippet in an editable buffer.
3. Edit the buffer with standard terminal input.
4. Press `Enter` to submit: the entire config TOML (with this rule replaced) is sent to the daemon via `SetConfig`.
5. If the daemon rejects it, the error appears below the buffer in red. The buffer is retained so the user can fix it.
6. Press `Esc` to cancel without sending.

---

## Tab: Debug

Shows controller internals for diagnosing unexpected behavior.

```rust
pub struct DebugTab {
    /// Per group: the sensor whose rule is the current binding constraint.
    pub binding_rules: std::collections::HashMap<GroupId, String>,
    /// Per group: remaining dwell lock time in seconds (0 = unlocked).
    pub dwell_remaining: std::collections::HashMap<GroupId, u32>,
    /// Current safety status and last escalation reason.
    pub safety_status: SafetyStatus,
    /// Last 20 duty-change events from telemetry history.
    pub recent_changes: std::collections::VecDeque<DutyChangeEvent>,
}

#[derive(Debug, Clone)]
pub struct DutyChangeEvent {
    pub timestamp_ms: u64,
    pub group: GroupId,
    pub previous_fraction: f32,
    pub new_fraction: f32,
    pub reason: String, // e.g. "cpu_tctl → 78.3°C exceeded target"
}

impl DebugTab {
    pub fn new() -> Self;
    pub fn update(&mut self, state: &DaemonState);
}
```

**Rendered layout:**
```
┌──────────────────────────────────────────────────────────────────────────────┐
│ DEBUG                                                            [1] [2] [3] │
├──────────────────────┬─────────────────────────────────────────────────────┤
│ Fan group            │ Binding rule         │                              │
├──────────────────────┼──────────────────────┤                              │
│ front_intake         │ cpu_tctl             │                              │
│ top_exhaust          │ gpu_junction         │                              │
├──────────────────────┴──────────────────────┴──────────────────────────────┤
│ Safety: OK                                                                 │
├────────────────────────────────────────────────────────────────────────────┤
│ dPWM ↔ dT (5 min, n=287)                                                   │
│  group ↓ \ sensor →     cpu_tctl  gpu_junction  nvme_composite             │
│  front_intake             -0.62      -0.21         -0.08                   │
│  top_exhaust              -0.09      -0.71            —                    │
│  rear_exhaust             -0.34      -0.19          -0.42                  │
├────────────────────────────────────────────────────────────────────────────┤
│ Recent duty changes:                                                       │
│  [14:23:01] front_intake: 23.5% → 27.1%                                    │
│  [14:22:31] front_intake: 20.0% → 23.5%                                    │
└──────────────────────────────────────────────────────────────────────────────┘
```

### Correlation table

The correlation block shows Pearson `r` between per-tick `dPWM` and per-tick
`dT_smoothed` over the last ~5 minutes (300 frames at 1 Hz), per `(group,
sensor)` pair *referenced by a binding rule*. A cell is `—` when fewer than
8 non-zero `dPWM` samples are available — the user hasn't moved that group
enough to compute a meaningful correlation.

**Sign matters.** A negative `r` is what you want: "more PWM → cooler
sensor". The strongest negative `r` per row is highlighted in **bold
green**, identifying the fan that does the most observable work on each
sensor. A near-zero or positive `r` for a `(group, sensor)` pair that a
rule connects means that fan isn't actually doing meaningful work on that
sensor — usually a sign the rule should be re-targeted or the fan is
poorly positioned.

The correlation values are computed in the TUI from the existing
`DaemonState.history` (no new IPC). Bumping `HISTORY_FRAMES` to 300 in the
daemon was the only data-plumbing change required.

---

## Integration Points

| Component | Interaction |
|---|---|
| `IpcClient<UnixTransport>` | `App::refresh()` calls `get_state()`; `RulesTab::submit_edit()` calls `set_config()` |
| `DaemonState` | All three tabs consume fields from this struct |
| Daemon (indirect) | TUI never touches hardware; all state flows through IPC |
| Tests | Use `IpcClient<InMemoryTransport>` with a `FakeDaemon` that serves canned `DaemonState` |

---

## Test Strategy

### Unit tests

- **`MonitorTab::update`** — push 61 readings to one sparkline; assert the deque length stays at 60 and the oldest value is dropped.
- **`MonitorTab::update`** — first update with empty deque adds one entry; `sensor_sparklines[id].len() == 1`.
- **`RulesTab::handle_key_browse`** — `j` increments `selected_rule`; wraps at `rule_count - 1`.
- **`RulesTab::cancel_edit`** — clears `edit_buffer` and sets `edit_mode = false`.
- **`App::handle_key`** — key `'1'` sets `current_tab = Tab::Monitor`; `'2'` → `Rules`; `'3'` → `Debug`.
- **`App::handle_key`** — `'q'` returns `EventOutcome::Quit`.

### Integration tests

- **`App::refresh`** — construct `App::new` using an `IpcClient<InMemoryTransport>` backed by a `FakeDaemon` task that returns a fixed `DaemonState`. Call `refresh()`. Assert `daemon_state` is populated with the expected values.
- **`RulesTab::submit_edit`** — `FakeDaemon` returns `Response::Ok` on `SetConfig`. Assert `validation_error` is `None` and `edit_mode` is `false`.
- **`RulesTab::submit_edit`** — `FakeDaemon` returns `Response::Error { message: "..." }`. Assert `validation_error` is populated and `edit_mode` is still `true`.

### Optional snapshot tests (ratatui `TestBackend`)

Use `ratatui::backend::TestBackend` to render the monitor tab with a known `DaemonState` and assert the rendered buffer matches a golden string. These are fragile to layout changes; use sparingly for high-value regression coverage.
