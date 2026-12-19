//! [`ReplayHwmonSource`] — replays sensor readings from a telemetry CSV file.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Instant;

use crate::types::{Celsius, SensorId, SensorReading, SensorReadings};

use super::{SensorDescriptor, SensorError, SensorSource, synthetic_descriptor};

/// Replays sensor readings from a CSV file produced by the telemetry
/// subsystem's `CsvWriter`.
///
/// The CSV columns are `timestamp_ms,kind,id,value`. Only rows whose `kind` is
/// `sensor` are used; rows are grouped by `timestamp_ms` into one frame each.
/// Each call to [`SensorSource::read`] advances to the next frame, then repeats
/// the final frame indefinitely. Used for golden replay tests and post-mortem
/// analysis.
pub struct ReplayHwmonSource {
    /// One frame per distinct `timestamp_ms`, in ascending time order.
    frames: Vec<SensorReadings>,
    /// Index of the next frame to return.
    cursor: Mutex<usize>,
    /// Descriptors for every sensor seen in the file.
    descriptors: Vec<SensorDescriptor>,
}

impl ReplayHwmonSource {
    /// Parse a telemetry CSV file and build a replay source.
    ///
    /// # Errors
    ///
    /// Returns [`SensorError::Io`] if the file cannot be opened, is not valid
    /// CSV, or contains a `sensor` row with a malformed timestamp or value.
    pub fn from_csv(path: &Path) -> Result<Self, SensorError> {
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(true)
            .trim(csv::Trim::All)
            .from_path(path)
            .map_err(|err| csv_error(path, err))?;

        let mut grouped: BTreeMap<u64, SensorReadings> = BTreeMap::new();
        let mut seen_ids: BTreeSet<String> = BTreeSet::new();

        for record in reader.records() {
            let record = record.map_err(|err| csv_error(path, err))?;
            if record.get(1) != Some("sensor") {
                continue;
            }
            let timestamp_ms: u64 = record
                .get(0)
                .and_then(|field| field.parse().ok())
                .ok_or_else(|| malformed_row(path, &record))?;
            let id = record
                .get(2)
                .filter(|field| !field.is_empty())
                .ok_or_else(|| malformed_row(path, &record))?;
            let value: f32 = record
                .get(3)
                .and_then(|field| field.parse().ok())
                .ok_or_else(|| malformed_row(path, &record))?;

            let sensor_id = SensorId::from(id);
            seen_ids.insert(id.to_owned());
            grouped.entry(timestamp_ms).or_default().insert(
                sensor_id.clone(),
                SensorReading {
                    id: sensor_id,
                    value: Celsius(value),
                    timestamp_ms,
                },
            );
        }

        let descriptors = seen_ids.iter().map(|id| synthetic_descriptor(id)).collect();
        Ok(Self {
            frames: grouped.into_values().collect(),
            cursor: Mutex::new(0),
            descriptors,
        })
    }

    /// Number of distinct frames parsed from the file.
    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }
}

impl SensorSource for ReplayHwmonSource {
    fn discover(&self) -> Result<Vec<SensorDescriptor>, SensorError> {
        Ok(self.descriptors.clone())
    }

    fn read(&self, _now: Instant) -> Result<SensorReadings, SensorError> {
        let mut cursor = self.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        let idx = (*cursor).min(self.frames.len().saturating_sub(1));
        *cursor += 1;
        Ok(self.frames.get(idx).cloned().unwrap_or_default())
    }
}

/// Wrap a CSV-library error as a [`SensorError::Io`].
fn csv_error(path: &Path, err: csv::Error) -> SensorError {
    SensorError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, err),
    }
}

/// Build a [`SensorError::Io`] describing a malformed `sensor` row.
fn malformed_row(path: &Path, record: &csv::StringRecord) -> SensorError {
    SensorError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            format!("malformed sensor row: {record:?}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_csv(contents: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        file.write_all(contents.as_bytes()).expect("write");
        file.flush().expect("flush");
        file
    }

    #[test]
    fn parses_sensor_rows_grouped_by_timestamp() {
        let file = write_csv(
            "timestamp_ms,kind,id,value\n\
             2000,sensor,k10temp:Tctl,70.0\n\
             1000,sensor,k10temp:Tctl,60.0\n\
             1000,command,front_intake,0.5\n\
             1000,tach,front_intake,900\n",
        );
        let source = ReplayHwmonSource::from_csv(file.path()).expect("parse");
        assert_eq!(source.frame_count(), 2);

        let first = source.read(Instant::now()).expect("read");
        let second = source.read(Instant::now()).expect("read");
        let repeated = source.read(Instant::now()).expect("read");
        assert_eq!(first[&SensorId::from("k10temp:Tctl")].value, Celsius(60.0));
        assert_eq!(second[&SensorId::from("k10temp:Tctl")].value, Celsius(70.0));
        assert_eq!(
            repeated[&SensorId::from("k10temp:Tctl")].value,
            Celsius(70.0)
        );
    }

    #[test]
    fn non_sensor_rows_are_ignored() {
        let file = write_csv(
            "timestamp_ms,kind,id,value\n\
             1000,command,front_intake,0.5\n\
             1000,tach,front_intake,900\n",
        );
        let source = ReplayHwmonSource::from_csv(file.path()).expect("parse");
        assert_eq!(source.frame_count(), 0);
        assert!(source.read(Instant::now()).expect("read").is_empty());
    }

    #[test]
    fn malformed_sensor_value_is_an_error() {
        let file = write_csv("timestamp_ms,kind,id,value\n1000,sensor,k10temp:Tctl,notanumber\n");
        assert!(matches!(
            ReplayHwmonSource::from_csv(file.path()),
            Err(SensorError::Io { .. }),
        ));
    }

    #[test]
    fn missing_file_is_an_error() {
        assert!(matches!(
            ReplayHwmonSource::from_csv(Path::new("/nonexistent/replay.csv")),
            Err(SensorError::Io { .. }),
        ));
    }

    #[test]
    fn discover_lists_every_seen_sensor() {
        let file = write_csv(
            "timestamp_ms,kind,id,value\n\
             1000,sensor,k10temp:Tctl,60.0\n\
             1000,sensor,amdgpu:junction,55.0\n",
        );
        let source = ReplayHwmonSource::from_csv(file.path()).expect("parse");
        let ids: Vec<String> = source
            .discover()
            .expect("discover")
            .into_iter()
            .map(|d| d.id.0)
            .collect();
        assert_eq!(
            ids,
            vec!["amdgpu:junction".to_owned(), "k10temp:Tctl".to_owned(),]
        );
    }
}
