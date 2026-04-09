# Sensor Subsystem

**Module path:** `smartfans::sensor`

## Responsibility

Discover, label, and read temperature sensors from the kernel's `hwmon` sysfs interface. Nothing else — no PWM writes, no config parsing, no control logic. Every layer above this subsystem receives sensor data through the `SensorSource` trait and never reads `/sys/` directly.

---

## Public API

### Error type

```rust
#[derive(Debug, thiserror::Error)]
pub enum SensorError {
    #[error("I/O error reading {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },

    #[error("sensor {id:?} returned a bogus value: {value}°C (valid range: -40..120)")]
    BogusReading { id: SensorId, value: f32 },

    #[error("sensor {id:?} appears stuck: same value for {polls} consecutive polls")]
    StuckSensor { id: SensorId, polls: u32 },

    #[error("hwmon device at {path} disappeared between discovery and read")]
    DeviceGone { path: std::path::PathBuf },
}
```

### Descriptor

```rust
/// Metadata about a sensor discovered at startup.
#[derive(Debug, Clone)]
pub struct SensorDescriptor {
    /// Stable identifier used everywhere in config and IPC.
    pub id: SensorId,
    /// Human-readable label from `tempN_label`, or `"tempN"` if absent.
    pub label: String,
    /// Absolute path to the `tempN_input` sysfs file.
    pub sysfs_path: std::path::PathBuf,
    /// Value of the hwmon `name` file, e.g. `"k10temp"`, `"amdgpu"`, `"nvme"`.
    pub chip_name: String,
}
```

### Trait

```rust
/// Source of temperature sensor data.
///
/// All implementations must be `Send + Sync` so they can be shared
/// across Tokio tasks without locking.
pub trait SensorSource: Send + Sync {
    /// Enumerate every sensor this source can provide.
    ///
    /// Called once at daemon startup. Returns an error only if discovery
    /// itself is broken (e.g. `/sys/class/hwmon` is inaccessible). An
    /// individual sensor that is absent or unreadable is simply omitted
    /// from the result — the caller decides whether its absence is fatal.
    fn discover(&self) -> Result<Vec<SensorDescriptor>, SensorError>;

    /// Read all currently-available sensors.
    ///
    /// Returns a map of `SensorId → SensorReading`. A sensor that fails
    /// to read for a transient reason (permission error, bogus value) is
    /// omitted from the map; the caller tracks consecutive miss counts.
    ///
    /// This method must be non-blocking and complete well within
    /// `poll_interval_ms`. Do not perform I/O retries inside this call.
    fn read(&self) -> Result<SensorReadings, SensorError>;
}
```

---

## Implementations

### `RealHwmonSource`

Reads from `/sys/class/hwmon/` (or a configurable root for integration tests).

```rust
/// Reads temperature sensors from the kernel hwmon sysfs tree.
pub struct RealHwmonSource {
    /// Base directory. Normally `/sys/class/hwmon`; override for tests.
    hwmon_root: std::path::PathBuf,
    /// Number of consecutive identical readings before `StuckSensor` is returned.
    /// Set to 0 to disable stuck-sensor detection.
    stuck_threshold: u32,
    /// Internal: sensors discovered at `new()` time.
    sensors: Vec<DiscoveredSensor>,
    /// Internal: per-sensor stuck detection state.
    stuck_state: std::sync::Mutex<std::collections::HashMap<SensorId, StuckState>>,
}

impl RealHwmonSource {
    /// Construct and immediately run discovery.
    pub fn new(
        hwmon_root: std::path::PathBuf,
        stuck_threshold: u32,
    ) -> Result<Self, SensorError>;
}

impl SensorSource for RealHwmonSource { ... }
```

**Discovery algorithm:**

1. `read_dir(hwmon_root)` — iterate symlinks of the form `hwmonN`.
2. For each entry: read `hwmonN/name` → `chip_name`.
3. Enumerate every file matching `hwmonN/temp*_input`.
4. For each `tempN_input`:
   - Try to read `hwmonN/tempN_label`. Use it if present; else use `"tempN"`.
   - Construct `SensorId` as `"{chip_name}:{label}"`.
   - If that ID already exists (two chips with identical names and labels), append the hwmon directory name as a disambiguator: `"{chip_name}@hwmonN:{label}"`.
5. Return `Vec<SensorDescriptor>` sorted by `SensorId`.

**Read algorithm:**

1. For each `DiscoveredSensor`, open and read its `sysfs_path`.
2. Parse the contents as an `i64` (millidegrees Celsius per hwmon convention).
3. Divide by 1000 to get `f32` degrees.
4. Validate: `-40.0 <= value <= 120.0`. Outside this range → `BogusReading` (omit from result, do not propagate error — caller tracks miss counts).
5. Stuck detection: maintain `HashMap<SensorId, StuckState>` where `StuckState = { last_value: f32, same_count: u32 }`. If the new value equals `last_value` (within `f32` equality), increment `same_count`; if `same_count >= stuck_threshold`, emit `StuckSensor`. Reset `same_count` on any change.
6. Build and return `SensorReadings`.

**Hardware-specific notes:**

- `k10temp` — `Tctl` is the recommended CPU control sensor on Ryzen 7000/9000. It has a vendor-defined offset on some SKUs but is what AMD's own boost algorithm reacts to. `Tccd1`/`Tccd2` are noisier; useful for diagnostics only.
- `amdgpu` — `temp1_input` is edge, `temp2_input` is junction (hotspot), `temp3_input` is memory. **Always use junction** (`temp2`) as the control input; edge can read 20°C lower under load.
- `nvme` — exposes a `composite` temperature via `temp1_input`. Use this for NVMe thermal rules; individual die temps are rarely useful for fan control.

---

### `MockHwmonSource`

Driven by a scripted sequence of readings. Used in unit tests.

```rust
/// Sensor source that replays a scripted sequence of readings.
///
/// `read()` returns snapshots in order, then repeats the last snapshot
/// indefinitely. `discover()` returns a fixed descriptor list.
pub struct MockHwmonSource {
    snapshots: Vec<SensorReadings>,
    cursor: std::sync::Mutex<usize>,
    descriptors: Vec<SensorDescriptor>,
}

impl MockHwmonSource {
    /// Build from a map of sensor ID strings to temperature sequences.
    ///
    /// # Example
    /// ```
    /// let source = MockHwmonSource::from_sequences(&[
    ///     ("k10temp:Tctl", vec![60.0, 65.0, 70.0]),
    ///     ("amdgpu:junction", vec![55.0, 60.0, 65.0]),
    /// ]);
    /// ```
    pub fn from_sequences(sequences: &[(&str, Vec<f32>)]) -> Self;

    /// Build from a single static snapshot (all readings identical every call).
    pub fn from_static(readings: &[(&str, f32)]) -> Self;
}

impl SensorSource for MockHwmonSource { ... }
```

---

### `ReplayHwmonSource`

Replays sensor data from a CSV file produced by the telemetry subsystem. Used for golden replay tests and post-mortem analysis.

```rust
/// Replays sensor readings from a CSV telemetry file.
///
/// CSV format (produced by `CsvWriter`):
/// ```csv
/// timestamp_ms,sensor_id,celsius
/// 1712345600000,k10temp:Tctl,72.5
/// 1712345600000,amdgpu:junction,65.0
/// 1712345601000,k10temp:Tctl,73.0
/// ```
/// Frames are grouped by `timestamp_ms`. Each call to `read()` advances
/// to the next timestamp group.
pub struct ReplayHwmonSource {
    frames: Vec<SensorReadings>,
    cursor: std::sync::Mutex<usize>,
    descriptors: Vec<SensorDescriptor>,
}

impl ReplayHwmonSource {
    /// Parse a telemetry CSV file and build a replay source.
    pub fn from_csv(path: &std::path::Path) -> Result<Self, SensorError>;
}

impl SensorSource for ReplayHwmonSource { ... }
```

---

## Integration Points

| Consumer | What it uses |
|---|---|
| `main.rs` (startup) | `discover()` → validates that all `SensorId`s in config exist |
| Control loop | `read()` every tick → passed to `Controller::step()` |
| Safety monitor | Receives miss counts computed by the main loop (not by the sensor layer) |
| Telemetry | Raw `SensorReadings` stored in `RingBuffer` each tick |
| IPC `GetState` | Current `SensorReadings` included in `DaemonState` response |
| `ReplayHwmonSource` | Reads CSV produced by `CsvWriter` (sensor columns) |

The sensor layer never interacts with the actuator, config, or IPC subsystems directly.

---

## Test Strategy

### Unit tests

- **Discovery with tmpfs mock.** Create a directory structure mimicking `/sys/class/hwmon/hwmon0/` with `name`, `temp1_input`, `temp1_label` files. Assert `discover()` returns the correct `SensorDescriptor` with stable `SensorId`.
- **ID collision disambiguation.** Create two hwmon directories with the same `name` and `temp1_label`. Assert both get distinct `SensorId`s (`chip@hwmon0:label` and `chip@hwmon1:label`).
- **Read parsing.** Write `72500\n` to `temp1_input` (millidegrees). Assert `read()` returns `Celsius(72.5)`.
- **Bogus value rejection.** Write `150000\n` (150°C). Assert sensor is absent from the result map.
- **Stuck-sensor detection.** Write the same value `stuck_threshold + 1` times. Assert `StuckSensor` is absent from the result map on the crossing tick (the caller receives no reading rather than an error).
- **`MockHwmonSource` cursor.** Call `read()` more times than there are snapshots; assert the last snapshot is returned for all excess calls.
- **`ReplayHwmonSource` CSV parsing.** Write a hand-crafted CSV; assert frames are returned in timestamp order.

### Property tests (proptest / quickcheck)

- Any `i64` in `[-40_000, 120_000]` parsed as millidegrees produces a `Celsius` in `[-40.0, 120.0]`.
- Any `i64` outside `[-200_000, 200_000]` either produces `BogusReading` or a value outside `[-40.0, 120.0]` that is rejected.
- `discover()` never returns two descriptors with the same `SensorId` regardless of hwmon directory layout.

### Integration test

- Populate a tmpfs tree with 3 hwmon chips (k10temp, amdgpu, nvme), each with multiple temp files. Run `RealHwmonSource::new()` and `read()`. Assert all sensors appear in the result with correct values.
