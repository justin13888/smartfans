//! [`CsvWriter`] — appends telemetry frames to a rotating CSV file.
//!
//! The CSV has one row per sensor / command / tach reading per frame, with
//! columns `timestamp_ms,kind,id,value`. Rows within a frame are written in
//! sorted-id order so the output is deterministic (important for golden
//! tests). This is the exact format `ReplayHwmonSource::from_csv` parses.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use super::{TelemetryError, TelemetryFrame};

/// Appends telemetry frames to a CSV file, rotating it once it grows past a
/// size threshold.
pub struct CsvWriter {
    /// Path of the active CSV file.
    path: PathBuf,
    /// Size threshold, in bytes, that triggers rotation (`0` disables it).
    rotation_bytes: u64,
    /// Approximate current size of the active file.
    current_bytes: u64,
    /// The underlying CSV writer.
    writer: csv::Writer<File>,
}

impl CsvWriter {
    /// Open (creating or appending to) the CSV file at `path`.
    ///
    /// If the file already exceeds `rotation_bytes` it is rotated first.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError`] if the file or its parent directory cannot
    /// be created or written.
    pub fn open(path: PathBuf, rotation_bytes: u64) -> Result<Self, TelemetryError> {
        if rotation_bytes > 0 && std::fs::metadata(&path).is_ok_and(|m| m.len() >= rotation_bytes) {
            rename_to_backup(&path)?;
        }
        let (writer, current_bytes) = open_csv_file(&path)?;
        Ok(Self {
            path,
            rotation_bytes,
            current_bytes,
            writer,
        })
    }

    /// Append every row of `frame` to the CSV, rotating first if the file has
    /// grown past the size threshold.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError`] on any I/O or serialization failure.
    pub fn write(&mut self, frame: &TelemetryFrame) -> Result<(), TelemetryError> {
        if self.rotation_bytes > 0 && self.current_bytes >= self.rotation_bytes {
            self.rotate()?;
        }
        write_frame(&mut self.writer, frame)?;
        self.flush()?;
        self.current_bytes = std::fs::metadata(&self.path)
            .map_err(|err| io_error(&self.path, err))?
            .len();
        Ok(())
    }

    /// Flush buffered rows to the operating system.
    ///
    /// # Errors
    ///
    /// Returns [`TelemetryError::Io`] if the flush fails.
    pub fn flush(&mut self) -> Result<(), TelemetryError> {
        self.writer.flush().map_err(|err| io_error(&self.path, err))
    }

    /// Rotate: flush and rename the current file to a timestamped backup,
    /// then open a fresh file.
    fn rotate(&mut self) -> Result<(), TelemetryError> {
        self.flush()?;
        rename_to_backup(&self.path)?;
        let (writer, current_bytes) = open_csv_file(&self.path)?;
        // Dropping the old writer flushes it (to the now-renamed backup file).
        self.writer = writer;
        self.current_bytes = current_bytes;
        Ok(())
    }
}

/// Open `path` for appending, writing the CSV header if the file is new.
/// Returns the writer and the file's current size.
fn open_csv_file(path: &Path) -> Result<(csv::Writer<File>, u64), TelemetryError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| io_error(path, err))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| io_error(path, err))?;
    let was_empty = file.metadata().map_err(|err| io_error(path, err))?.len() == 0;

    let mut writer = csv::Writer::from_writer(file);
    if was_empty {
        writer
            .write_record(["timestamp_ms", "kind", "id", "value"])
            .map_err(csv_error)?;
        writer.flush().map_err(|err| io_error(path, err))?;
    }
    let current = std::fs::metadata(path)
        .map_err(|err| io_error(path, err))?
        .len();
    Ok((writer, current))
}

/// Rename `path` to `{path}.{unix_ms}.bak`.
fn rename_to_backup(path: &Path) -> Result<(), TelemetryError> {
    let mut backup = path.as_os_str().to_owned();
    backup.push(format!(".{}.bak", crate::types::unix_millis_now()));
    std::fs::rename(path, PathBuf::from(backup)).map_err(|err| io_error(path, err))
}

/// Write every sorted row of `frame` to `writer`.
fn write_frame(
    writer: &mut csv::Writer<File>,
    frame: &TelemetryFrame,
) -> Result<(), TelemetryError> {
    let timestamp = frame.timestamp_ms.to_string();

    let mut sensors: Vec<_> = frame.sensors.iter().collect();
    sensors.sort_by(|a, b| a.0.cmp(b.0));
    for (id, value) in sensors {
        let value = value.to_string();
        writer
            .write_record([timestamp.as_str(), "sensor", id, value.as_str()])
            .map_err(csv_error)?;
    }

    let mut commands: Vec<_> = frame.commands.iter().collect();
    commands.sort_by(|a, b| a.0.cmp(b.0));
    for (id, value) in commands {
        let value = value.to_string();
        writer
            .write_record([timestamp.as_str(), "command", id, value.as_str()])
            .map_err(csv_error)?;
    }

    let mut tachs: Vec<_> = frame.tachs.iter().collect();
    tachs.sort_by(|a, b| a.0.cmp(b.0));
    for (id, value) in tachs {
        if let Some(rpm) = value {
            let value = f64::from(*rpm).to_string();
            writer
                .write_record([timestamp.as_str(), "tach", id, value.as_str()])
                .map_err(csv_error)?;
        }
    }
    Ok(())
}

/// Build a [`TelemetryError::Io`] for `path`.
fn io_error(path: &Path, source: io::Error) -> TelemetryError {
    TelemetryError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Build a [`TelemetryError::Csv`] from a CSV-library error.
fn csv_error(err: csv::Error) -> TelemetryError {
    TelemetryError::Csv(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_frame(timestamp_ms: u64) -> TelemetryFrame {
        let mut frame = TelemetryFrame::new(timestamp_ms);
        frame.sensors.insert("k10temp:Tctl".to_owned(), 72.5);
        frame.commands.insert("front".to_owned(), 0.5);
        frame.tachs.insert("front".to_owned(), Some(900));
        frame.tachs.insert("top".to_owned(), None);
        frame
    }

    #[test]
    fn open_creates_a_file_with_a_header() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("telemetry.csv");
        let _writer = CsvWriter::open(path.clone(), 0).expect("open");
        let contents = std::fs::read_to_string(&path).expect("read");
        assert_eq!(contents.trim(), "timestamp_ms,kind,id,value");
    }

    #[test]
    fn write_emits_one_row_per_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("telemetry.csv");
        let mut writer = CsvWriter::open(path.clone(), 0).expect("open");
        writer.write(&sample_frame(1000)).expect("write");
        drop(writer);

        let contents = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = contents.lines().collect();
        // header + 1 sensor + 1 command + 1 tach (the None tach is skipped).
        assert_eq!(lines.len(), 4);
        assert!(lines.contains(&"1000,sensor,k10temp:Tctl,72.5"));
        assert!(lines.contains(&"1000,command,front,0.5"));
        assert!(lines.contains(&"1000,tach,front,900"));
    }

    #[test]
    fn written_rows_reparse_to_the_original_values() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("telemetry.csv");
        let mut writer = CsvWriter::open(path.clone(), 0).expect("open");
        writer.write(&sample_frame(2000)).expect("write");
        drop(writer);

        let mut reader = csv::Reader::from_path(&path).expect("reader");
        let mut sensors: HashMap<String, f32> = HashMap::new();
        for record in reader.records() {
            let record = record.expect("record");
            if &record[1] == "sensor" {
                sensors.insert(record[2].to_owned(), record[3].parse().expect("float"));
            }
        }
        assert_eq!(sensors["k10temp:Tctl"], 72.5);
    }

    #[test]
    fn flush_persists_rows_to_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("telemetry.csv");
        let mut writer = CsvWriter::open(path.clone(), 0).expect("open");
        writer.write(&sample_frame(1)).expect("write");
        writer.flush().expect("flush");
        // Without dropping the writer, the rows are already on disk.
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .contains("sensor")
        );
    }

    #[test]
    fn rotation_creates_a_backup_and_a_fresh_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("telemetry.csv");
        // A tiny rotation threshold so a couple of frames trip it.
        let mut writer = CsvWriter::open(path.clone(), 80).expect("open");
        for ts in 0..20 {
            writer.write(&sample_frame(ts)).expect("write");
        }
        drop(writer);

        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .collect();
        assert!(!backups.is_empty(), "expected at least one .bak file");
        // The active file is fresh — it still starts with the header.
        assert!(
            std::fs::read_to_string(&path)
                .expect("read")
                .starts_with("timestamp_ms,kind,id,value"),
        );
    }
}
