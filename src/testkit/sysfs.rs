//! Fake `hwmon` sysfs trees for hardware-free testing.
//!
//! [`FakeSysfs`] builds a directory that mimics `/sys/class/hwmon/` closely
//! enough for the real hwmon sensor and actuator implementations to run
//! against it. Integration tests and the subsystem example programs use it,
//! and it doubles as a way to run the whole daemon (`smartfansd --hwmon-root
//! <dir>`) with no real hardware.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Builder for a fake `hwmon` sysfs tree.
///
/// Each [`add_chip`](FakeSysfs::add_chip) call creates an `hwmonN` directory
/// (numbered in creation order) populated via the returned [`FakeChip`] handle.
pub struct FakeSysfs {
    root: PathBuf,
    chip_count: usize,
}

impl FakeSysfs {
    /// Create a fake sysfs builder rooted at `root`, creating the directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the root directory cannot be created.
    pub fn create(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            chip_count: 0,
        })
    }

    /// The hwmon root directory; pass this as the daemon's `--hwmon-root`.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Add an `hwmonN` chip directory with the given `name`-file contents.
    ///
    /// # Errors
    ///
    /// Returns an error if the chip directory or its `name` file cannot be
    /// written.
    pub fn add_chip(&mut self, name: &str) -> io::Result<FakeChip> {
        let dir = self.root.join(format!("hwmon{}", self.chip_count));
        self.chip_count += 1;
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("name"), format!("{name}\n"))?;
        Ok(FakeChip { dir })
    }

    /// Build a representative AM5/X670 layout: a `k10temp` CPU chip, an
    /// `amdgpu` chip, an `nvme` chip, and an `nct6798` super-I/O chip with two
    /// controllable fans.
    ///
    /// # Errors
    ///
    /// Returns an error if any file in the tree cannot be written.
    pub fn typical(root: impl Into<PathBuf>) -> io::Result<Self> {
        let mut tree = Self::create(root)?;

        let cpu = tree.add_chip("k10temp")?;
        cpu.add_temp(1, Some("Tctl"), 72_500)?
            .add_temp(2, Some("Tccd1"), 70_000)?;

        let gpu = tree.add_chip("amdgpu")?;
        gpu.add_temp(1, Some("edge"), 55_000)?
            .add_temp(2, Some("junction"), 62_000)?
            .add_temp(3, Some("mem"), 58_000)?;

        let nvme = tree.add_chip("nvme")?;
        nvme.add_temp(1, Some("Composite"), 41_000)?;

        let sio = tree.add_chip("nct6798")?;
        sio.add_pwm(1, 100, 5)?
            .add_pwm(2, 90, 5)?
            .add_fan(1, 1_100)?
            .add_fan(2, 950)?;

        Ok(tree)
    }
}

impl FakeSysfs {
    /// Add an NCT6798D as the `nct6775` driver presents it, with seven headers
    /// under firmware control.
    ///
    /// # Errors
    ///
    /// Returns an error if any file in the tree cannot be written.
    pub fn add_nct6798(&mut self) -> io::Result<FakeChip> {
        let chip = self.add_chip("nct6798")?;
        chip.set_device("platform/nct6775.656", &[])?;
        for index in 1..=7 {
            chip.add_pwm(index, 100, 5)?
                .write_raw(&format!("pwm{index}_mode"), "1")?
                .add_fan(index, 900)?;
        }
        Ok(chip)
    }
}

/// Handle to one chip directory inside a [`FakeSysfs`] tree.
pub struct FakeChip {
    dir: PathBuf,
}

impl FakeChip {
    /// The chip's directory (e.g. `<root>/hwmon0`).
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Write any attribute file.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the file cannot be written.
    pub fn write_raw(&self, file: &str, contents: &str) -> io::Result<&Self> {
        fs::write(self.dir.join(file), format!("{contents}\n"))?;
        Ok(self)
    }

    /// Link the chip to a backing device at `path` below a fake
    /// `/sys/devices`, holding the given attribute files.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the device cannot be created.
    pub fn set_device(&self, path: &str, files: &[(&str, &str)]) -> io::Result<&Self> {
        let root = self.dir.parent().unwrap_or(&self.dir);
        let device = root.join(".devices").join(path);
        fs::create_dir_all(&device)?;
        for (file, contents) in files {
            fs::write(device.join(file), format!("{contents}\n"))?;
        }
        std::os::unix::fs::symlink(&device, self.dir.join("device"))?;
        Ok(self)
    }

    /// Write a `tempN_input` file (millidegrees) and an optional
    /// `tempN_label` file.
    ///
    /// Calling this again for the same `index` overwrites the value, which is
    /// how a test simulates a temperature changing between polls.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be written.
    pub fn add_temp(&self, index: u8, label: Option<&str>, millidegrees: i64) -> io::Result<&Self> {
        fs::write(
            self.dir.join(format!("temp{index}_input")),
            format!("{millidegrees}\n"),
        )?;
        if let Some(label) = label {
            fs::write(
                self.dir.join(format!("temp{index}_label")),
                format!("{label}\n"),
            )?;
        }
        Ok(self)
    }

    /// Write a `pwmN` duty file and its `pwmN_enable` control-mode file.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be written.
    pub fn add_pwm(&self, index: u8, duty: u8, enable: u8) -> io::Result<&Self> {
        fs::write(self.dir.join(format!("pwm{index}")), format!("{duty}\n"))?;
        fs::write(
            self.dir.join(format!("pwm{index}_enable")),
            format!("{enable}\n"),
        )?;
        Ok(self)
    }

    /// Write a `fanN_input` tachometer file (RPM).
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    pub fn add_fan(&self, index: u8, rpm: u32) -> io::Result<&Self> {
        fs::write(
            self.dir.join(format!("fan{index}_input")),
            format!("{rpm}\n"),
        )?;
        Ok(self)
    }

    /// Read back a raw file from this chip directory (for test assertions).
    ///
    /// # Errors
    ///
    /// Returns an error if the file does not exist or cannot be read.
    pub fn read_raw(&self, file: &str) -> io::Result<String> {
        fs::read_to_string(self.dir.join(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typical_tree_has_expected_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tree = FakeSysfs::typical(dir.path()).expect("build typical tree");

        assert_eq!(tree.root(), dir.path());
        let cpu_name = fs::read_to_string(dir.path().join("hwmon0/name")).expect("read");
        assert_eq!(cpu_name.trim(), "k10temp");
        let tctl = fs::read_to_string(dir.path().join("hwmon0/temp1_input")).expect("read");
        assert_eq!(tctl.trim(), "72500");
        assert!(dir.path().join("hwmon3/pwm1_enable").exists());
        assert!(dir.path().join("hwmon3/fan1_input").exists());
    }

    #[test]
    fn add_temp_overwrites_on_repeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("create");
        let chip = tree.add_chip("k10temp").expect("add chip");
        chip.add_temp(1, Some("Tctl"), 60_000).expect("write");
        chip.add_temp(1, Some("Tctl"), 81_000).expect("rewrite");
        assert_eq!(chip.read_raw("temp1_input").expect("read").trim(), "81000");
    }
}
