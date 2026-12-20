//! [`Registers`] — the seam between the actuator and a chip's attributes.

use std::path::Path;

use crate::hwmon::{HwmonError, attr};

/// Reads and writes a chip's numeric attributes.
///
/// Drivers differ in what they accept and in how soon a write can be read back.
/// Plain files do neither, so tests put a chip with that behaviour behind this.
pub trait Registers: Send + Sync {
    /// Read an attribute.
    ///
    /// # Errors
    ///
    /// Returns [`HwmonError`] if it cannot be read or is not a number.
    fn read(&self, path: &Path) -> Result<u8, HwmonError>;

    /// Write an attribute that exists.
    ///
    /// # Errors
    ///
    /// Returns [`HwmonError`] if it is absent or the driver rejects the value.
    fn write(&self, path: &Path, value: u8) -> Result<(), HwmonError>;
}

/// The real thing.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sysfs;

impl Registers for Sysfs {
    fn read(&self, path: &Path) -> Result<u8, HwmonError> {
        attr::read(path)
    }

    fn write(&self, path: &Path, value: u8) -> Result<(), HwmonError> {
        attr::write(path, value)
    }
}
