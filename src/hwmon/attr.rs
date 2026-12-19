//! Reading and writing single sysfs attributes.

use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::str::FromStr;

use super::HwmonError;

/// Read an attribute as trimmed text.
///
/// # Errors
///
/// Returns [`HwmonError::Io`] if it cannot be read.
pub fn read_string(path: &Path) -> Result<String, HwmonError> {
    fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .map_err(|source| io_error(path, source))
}

/// Read a numeric attribute.
///
/// # Errors
///
/// Returns [`HwmonError::Io`] if it cannot be read, or
/// [`HwmonError::Malformed`] if it is not a number of the requested type.
pub fn read<T: FromStr>(path: &Path) -> Result<T, HwmonError> {
    let value = read_string(path)?;
    value.parse().map_err(|_| HwmonError::Malformed {
        path: path.to_path_buf(),
        value,
    })
}

/// Write an attribute that already exists.
///
/// sysfs takes a value in one `write(2)`, and a missing file means the device
/// has gone, so this never creates one.
///
/// # Errors
///
/// Returns [`HwmonError::Io`] if the file is absent or rejects the value.
pub fn write(path: &Path, value: impl Display) -> Result<(), HwmonError> {
    OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .and_then(|mut file| file.write_all(format!("{value}\n").as_bytes()))
        .map_err(|source| io_error(path, source))
}

/// Attach the path to an I/O error.
fn io_error(path: &Path, source: std::io::Error) -> HwmonError {
    HwmonError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_round_trip_and_garbage_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pwm1");
        fs::write(&path, "0\n").expect("create");

        write(&path, 200).expect("write");
        assert_eq!(read::<u8>(&path).expect("read"), 200);

        write(&path, "n/a").expect("write");
        assert!(matches!(
            read::<u8>(&path),
            Err(HwmonError::Malformed { .. })
        ));
    }

    #[test]
    fn writing_to_a_vanished_device_does_not_create_a_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("pwm1");
        assert!(write(&path, 255).is_err());
        assert!(!path.exists());
    }
}
