//! The only code that knows how the kernel lays out `/sys/class/hwmon`.
//!
//! [`Catalogue`] scans the tree and names every chip; [`attr`] reads and
//! writes single attributes. Sensors and the actuator are built on these.

pub mod attr;
mod identity;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// Where the kernel exposes hwmon devices.
pub const SYSFS_ROOT: &str = "/sys/class/hwmon";

/// Errors from the hwmon layer.
#[derive(Debug, thiserror::Error)]
pub enum HwmonError {
    /// A sysfs file or directory could not be accessed.
    #[error("{}: {source}", .path.display())]
    Io {
        /// The path involved.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },

    /// An attribute held something other than the expected number.
    #[error("{}: expected a number, found {value:?}", .path.display())]
    Malformed {
        /// The attribute's path.
        path: PathBuf,
        /// What it contained.
        value: String,
    },

    /// No chip matches a reference.
    #[error("hwmon chip '{reference}' was not found (present: {present})")]
    ChipNotFound {
        /// The name or qualified name looked up.
        reference: String,
        /// The chips that do exist.
        present: String,
    },

    /// Several chips share the referenced name.
    #[error("hwmon chip '{reference}' is ambiguous; use one of: {candidates}")]
    ChipAmbiguous {
        /// The name looked up.
        reference: String,
        /// The qualified names that would be unambiguous.
        candidates: String,
    },
}

/// One hwmon device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    /// Driver-supplied name, e.g. `nct6798`.
    pub name: String,
    /// `name@identity`, where the identity survives reboots.
    pub qualified: String,
    /// The `hwmonN` directory, valid only until the driver is reloaded.
    pub dir: PathBuf,
}

impl Chip {
    /// Open the chip at an `hwmonN` directory.
    ///
    /// # Errors
    ///
    /// Returns [`HwmonError::Io`] if the directory has no readable `name`.
    pub fn open(dir: &Path) -> Result<Self, HwmonError> {
        let name = attr::read_string(&dir.join("name"))?;
        let qualified = format!("{name}@{}", identity::of(dir));
        Ok(Self {
            name,
            qualified,
            dir: dir.to_path_buf(),
        })
    }

    /// Whether the driver lets root write an attribute. Judged by the file mode,
    /// so any user can ask.
    #[must_use]
    pub fn is_writable(&self, attribute: &str) -> bool {
        fs::metadata(self.dir.join(attribute))
            .is_ok_and(|metadata| metadata.permissions().mode() & 0o200 != 0)
    }

    /// Indices `N` for which the attribute `{prefix}N{suffix}` exists, sorted.
    #[must_use]
    pub fn indices(&self, prefix: &str, suffix: &str) -> Vec<u8> {
        let mut found: Vec<u8> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let index = name.to_str()?.strip_prefix(prefix)?.strip_suffix(suffix)?;
                index.parse().ok()
            })
            .collect();
        found.sort_unstable();
        found
    }
}

/// Every chip found by one scan.
#[derive(Debug, Clone, Default)]
pub struct Catalogue {
    /// Chips ordered by qualified name, so the order is stable across boots.
    chips: Vec<Chip>,
}

impl Catalogue {
    /// Scan an hwmon root. Entries that vanish mid-scan are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`HwmonError::Io`] if the root itself cannot be listed.
    pub fn scan(root: &Path) -> Result<Self, HwmonError> {
        let entries = fs::read_dir(root).map_err(|source| HwmonError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let mut chips: Vec<Chip> = entries
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("hwmon"))
            .filter_map(|entry| Chip::open(&entry.path()).ok())
            .collect();

        // One device can register several hwmon nodes under the same name.
        let mut seen: HashMap<String, usize> = HashMap::new();
        for chip in &chips {
            *seen.entry(chip.qualified.clone()).or_default() += 1;
        }
        for chip in &mut chips {
            if seen[&chip.qualified] > 1 {
                chip.qualified = format!("{}/{}", chip.qualified, dir_name(&chip.dir));
            }
        }
        chips.sort_by(|a, b| a.qualified.cmp(&b.qualified));
        Ok(Self { chips })
    }

    /// Every chip, in a boot-stable order.
    #[must_use]
    pub fn chips(&self) -> &[Chip] {
        &self.chips
    }

    /// The shortest reference that identifies `chip`: its plain name when
    /// unique, otherwise its qualified name.
    #[must_use]
    pub fn reference<'a>(&self, chip: &'a Chip) -> &'a str {
        if self.named(&chip.name).count() > 1 {
            &chip.qualified
        } else {
            &chip.name
        }
    }

    /// Find the chip a configuration refers to, by plain or qualified name.
    ///
    /// # Errors
    ///
    /// Returns [`HwmonError::ChipNotFound`], or [`HwmonError::ChipAmbiguous`]
    /// rather than guess between chips that share a name.
    pub fn find(&self, reference: &str) -> Result<&Chip, HwmonError> {
        if let Some(chip) = self.chips.iter().find(|chip| chip.qualified == reference) {
            return Ok(chip);
        }
        let mut matches = self.named(reference);
        match (matches.next(), matches.next()) {
            (Some(chip), None) => Ok(chip),
            (None, _) => Err(HwmonError::ChipNotFound {
                reference: reference.to_owned(),
                present: join(self.chips.iter().map(|chip| self.reference(chip))),
            }),
            (Some(_), Some(_)) => Err(HwmonError::ChipAmbiguous {
                reference: reference.to_owned(),
                candidates: join(self.named(reference).map(|chip| chip.qualified.as_str())),
            }),
        }
    }

    /// Chips whose driver name is `name`.
    fn named(&self, name: &str) -> impl Iterator<Item = &Chip> {
        self.chips.iter().filter(move |chip| chip.name == name)
    }
}

/// Comma-separate names for an error message.
fn join<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.collect::<Vec<_>>().join(", ")
}

/// The final component of a path, lossily.
fn dir_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeSysfs;

    /// Two NVMe drives, registered in the given serial order.
    fn two_drives(dir: &Path, serials: [&str; 2]) -> Catalogue {
        let mut tree = FakeSysfs::create(dir).expect("tree");
        for serial in serials {
            let chip = tree.add_chip("nvme").expect("chip");
            chip.set_device(&format!("nvme/{serial}"), &[("serial", serial)])
                .expect("device");
        }
        Catalogue::scan(dir).expect("scan")
    }

    #[test]
    fn a_unique_chip_is_found_by_plain_or_qualified_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let chip = tree.add_chip("nct6798").expect("chip");
        chip.set_device("platform/nct6775.656", &[]).expect("dev");

        let catalogue = Catalogue::scan(dir.path()).expect("scan");
        assert_eq!(catalogue.find("nct6798").expect("plain").dir, chip.dir());
        let qualified = catalogue.find("nct6798@nct6775.656").expect("qualified");
        assert_eq!(catalogue.reference(qualified), "nct6798");
    }

    #[test]
    fn a_shared_name_is_ambiguous_and_lists_the_alternatives() {
        let dir = tempfile::tempdir().expect("tempdir");
        let error = two_drives(dir.path(), ["AAA", "BBB"])
            .find("nvme")
            .expect_err("must not guess")
            .to_string();
        assert!(error.contains("nvme@AAA") && error.contains("nvme@BBB"));
    }

    #[test]
    fn a_qualified_name_follows_the_device_when_hwmon_numbers_swap() {
        let (first, second) = (tempfile::tempdir(), tempfile::tempdir());
        let (first, second) = (first.expect("dir"), second.expect("dir"));
        let before = two_drives(first.path(), ["AAA", "BBB"]);
        let after = two_drives(second.path(), ["BBB", "AAA"]);

        let hwmon = |catalogue: &Catalogue| dir_name(&catalogue.find("nvme@AAA").expect("AAA").dir);
        assert_eq!(hwmon(&before), "hwmon0");
        assert_eq!(hwmon(&after), "hwmon1");
    }

    #[test]
    fn a_missing_chip_names_what_is_present() {
        let dir = tempfile::tempdir().expect("tempdir");
        FakeSysfs::typical(dir.path()).expect("tree");
        let catalogue = Catalogue::scan(dir.path()).expect("scan");
        let error = catalogue.find("nct6799").expect_err("missing").to_string();
        assert!(error.contains("nct6799") && error.contains("nct6798"));
    }

    #[test]
    fn two_nodes_on_one_device_stay_distinct() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        for _ in 0..2 {
            let chip = tree.add_chip("asus").expect("chip");
            chip.set_device("platform/asus", &[]).expect("device");
        }
        let catalogue = Catalogue::scan(dir.path()).expect("scan");
        let [a, b] = catalogue.chips() else {
            panic!("expected two chips")
        };
        assert_ne!(a.qualified, b.qualified);
    }
}
