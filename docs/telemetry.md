# Telemetry Subsystem

**Module path:** `smartfans::telemetry`

## Responsibility

Maintain a fixed-capacity in-memory ring buffer of recent control loop data (sensors, commands, tach readings) and optionally write it to a rotating CSV on disk for long-term analysis. The ring buffer is the primary source of history data for the TUI's sparklines and the IPC `GetState` response. The CSV is an optional diagnostic aid — off by default.

---

## Public API

### `TelemetryFrame`

```rust
/// One snapshot of the daemon's state at a single control tick.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TelemetryFrame {
    /// Wall-clock time this frame was captured, as Unix epoch milliseconds.
    pub timestamp_ms: u64,

    /// Raw sensor readings at this tick (Celsius, keyed by SensorId string).
    pub sensors: std::collections::HashMap<String, f32>,

    /// Commanded duty cycles at this tick (fraction [0.0, 1.0], keyed by GroupId string).
    pub commands: std::collections::HashMap<String, f32>,

    /// Tach readings at this tick (RPM). `None` if the group has no tach.
    pub tachs: std::collections::HashMap<String, Option<u32>>,
}
```

### `RingBuffer`

```rust
/// Fixed-capacity ring buffer of telemetry frames.
///
/// When at capacity, the oldest frame is evicted on each `push`.
/// The buffer is `Send + Sync` via external locking (the caller holds an
/// `Arc<Mutex<RingBuffer>>` or `Arc<RwLock<RingBuffer>>`).
pub struct RingBuffer {
    capacity: usize,
    frames: std::collections::VecDeque<TelemetryFrame>,
}

impl RingBuffer {
    /// Construct with the given capacity.
    ///
    /// Typical capacity: `(30 * 60 * 1000) / poll_interval_ms`
    /// for a 30-minute rolling window at the configured poll rate.
    pub fn new(capacity: usize) -> Self;

    /// Compute the capacity for a 30-minute window at a given poll interval.
    pub fn capacity_for_window(poll_interval_ms: u64, window_secs: u64) -> usize {
        ((window_secs * 1000) / poll_interval_ms) as usize
    }

    /// Push a new frame. If at capacity, the oldest frame is dropped.
    pub fn push(&mut self, frame: TelemetryFrame);

    /// All frames in chronological order (oldest first).
    pub fn frames(&self) -> &std::collections::VecDeque<TelemetryFrame>;

    /// The most recent `n` frames, oldest-first.
    /// If `n >= self.len()`, all frames are returned.
    pub fn recent(&self, n: usize) -> impl Iterator<Item = &TelemetryFrame> + '_;

    /// Frames whose `timestamp_ms` falls in `[start_ms, end_ms]`, inclusive.
    pub fn range(
        &self,
        start_ms: u64,
        end_ms: u64,
    ) -> impl Iterator<Item = &TelemetryFrame> + '_;

    /// Number of frames currently stored.
    pub fn len(&self) -> usize;

    pub fn is_empty(&self) -> bool;

    /// Maximum number of frames the buffer will hold.
    pub fn capacity(&self) -> usize;
}
```

### `CsvWriter`

```rust
/// Appends telemetry frames to a rotating CSV file.
///
/// Disabled by default. Enabled by setting `telemetry_csv_path` in the
/// daemon config. Rotation occurs when the file exceeds `rotation_bytes`.
///
/// **CSV format** (single file, one row per sensor/group reading per frame):
/// ```csv
/// timestamp_ms,kind,id,value
/// 1712345600000,sensor,k10temp:Tctl,72.5
/// 1712345600000,sensor,amdgpu:junction,65.0
/// 1712345600000,command,front_intake,0.471
/// 1712345600000,tach,front_intake,1200
/// 1712345601000,sensor,k10temp:Tctl,73.0
/// ...
/// ```
/// `kind` is one of `sensor`, `command`, or `tach`.
/// `value` is always a float (tach values are cast to f64).
pub struct CsvWriter {
    path: std::path::PathBuf,
    rotation_bytes: u64,
    current_bytes: u64,
    writer: Option<csv::Writer<std::fs::File>>,
}

impl CsvWriter {
    /// Open (or create, or append to) the CSV file.
    ///
    /// If the file already exceeds `rotation_bytes` at open time, it is
    /// renamed to `{path}.{timestamp}.bak` before a fresh file is created.
    pub fn open(
        path: std::path::PathBuf,
        rotation_bytes: u64,
    ) -> Result<Self, TelemetryError>;

    /// Append all rows from a frame to the CSV.
    ///
    /// Rotates the file if `current_bytes + row_size > rotation_bytes`.
    pub fn write(&mut self, frame: &TelemetryFrame) -> Result<(), TelemetryError>;

    /// Flush buffered writes to the OS buffer.
    pub fn flush(&mut self) -> Result<(), TelemetryError>;
}

#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("I/O error writing telemetry CSV at {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },

    #[error("CSV serialization error: {0}")]
    Csv(String),
}
```

---

## Capacity Sizing

At `poll_interval_ms = 1000` (1 Hz):
- 30-minute window = 1800 frames.
- At ~200 bytes per frame (3 sensors + 2 groups), the buffer uses ~360 KiB RAM.

At `poll_interval_ms = 500` (2 Hz):
- 30-minute window = 3600 frames, ~720 KiB.

The capacity is computed once at startup from `DaemonConfig::poll_interval_ms` and not changed at runtime (config reload does not resize the buffer — the window shortens or lengthens proportionally).

---

## CSV Rotation

When `current_bytes + estimated_row_size > rotation_bytes`:
1. Flush and close the current file.
2. Rename it to `{path}.{unix_timestamp_ms}.bak`.
3. Open a fresh file at `path` and write the header row.

The old `.bak` files are never deleted by the daemon. The user is responsible for disk management (logrotate, cron job, etc.).

---

## Integration Points

| Component | Interaction |
|---|---|
| Control loop | Calls `ring_buffer.push(frame)` and `csv_writer.write(&frame)` each tick |
| IPC `GetState` | Holds `Arc<RwLock<RingBuffer>>`; copies `recent(N)` frames into `DaemonState::history` |
| `ReplayHwmonSource` | Reads the `sensor` rows from a CSV produced by `CsvWriter` |
| TUI monitor tab | Reads `history` from `DaemonState` to populate sparklines |

---

## Test Strategy

### Unit tests — `RingBuffer`

- Push exactly `capacity` frames; assert `len() == capacity`.
- Push `capacity + 1` frames; assert `len() == capacity` and the oldest frame is gone.
- `recent(n)` where `n < len()` returns exactly the last `n` frames in order.
- `recent(n)` where `n >= len()` returns all frames.
- `range(start, end)` where all frames fall in range → all returned.
- `range(start, end)` where no frames fall in range → empty iterator.
- `range(start, end)` partial overlap → only matching frames returned.
- Push 0 frames; assert `is_empty() == true`.

### Property tests

- After any sequence of `push()` calls, `len() <= capacity`.
- Frames returned by `frames()` are always in chronological order (non-decreasing `timestamp_ms`).

### Unit tests — `CsvWriter`

- `open()` creates the file if absent.
- `write()` produces rows that parse back to the original values.
- Rotation: write enough rows to exceed `rotation_bytes`; assert a `.bak` file is created and the current file is fresh.
- `flush()` after `write()` → file on disk contains the written rows (verify by reopening).

### Unit test — `capacity_for_window`

- `capacity_for_window(1000, 1800) == 1800`
- `capacity_for_window(500, 1800) == 3600`
- `capacity_for_window(2000, 1800) == 900`
