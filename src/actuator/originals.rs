//! The on-disk record of how the firmware was running each fan.
//!
//! It lives on tmpfs: it must outlast a killed daemon, but not a reboot, which
//! resets the hardware anyway.

use std::collections::HashMap;
use std::path::PathBuf;
use std::{fs, io};

use serde::{Deserialize, Serialize};

use crate::hwmon::{Catalogue, Chip};
use crate::types::PwmChannel;

/// How a channel was set before the daemon touched it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Original {
    /// `pwmN_enable`.
    pub enable: u8,
    /// `pwmN`, which only matters if the channel was already in manual mode.
    pub duty: u8,
    /// `pwmN_mode`, on chips that have it.
    pub mode: Option<u8>,
}

/// One channel's entry in the file.
#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    /// Boot-stable chip name, to find the chip again after a driver reload.
    chip: String,
    /// Where the chip was.
    hwmon_dir: PathBuf,
    /// The `N` in `pwmN`.
    index: u8,
    /// What to restore.
    original: Original,
}

/// Originals by channel, mirrored to a file.
#[derive(Debug)]
pub(super) struct Originals {
    /// The file.
    path: PathBuf,
    /// Its contents.
    channels: HashMap<PwmChannel, Original>,
}

impl Originals {
    /// Load the record a previous run left, if any.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a record exists but cannot be used. Going on
    /// without it would mean never restoring those channels.
    pub fn load(path: PathBuf) -> io::Result<Self> {
        let channels = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Vec<Entry>>(&bytes)?
                .into_iter()
                .map(|entry| (locate(&entry), entry.original))
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error),
        };
        Ok(Self { path, channels })
    }

    /// Every recorded channel.
    pub fn channels(&self) -> Vec<PwmChannel> {
        self.channels.keys().cloned().collect()
    }

    /// What was recorded for a channel.
    pub fn get(&self, channel: &PwmChannel) -> Option<Original> {
        self.channels.get(channel).copied()
    }

    /// Record a channel. Once this returns, a crash can be recovered from.
    pub fn insert(&mut self, channel: &PwmChannel, original: Original) -> io::Result<()> {
        self.channels.insert(channel.clone(), original);
        self.save()
    }

    /// Forget a channel whose original state is back in force.
    pub fn remove(&mut self, channel: &PwmChannel) -> io::Result<()> {
        self.channels.remove(channel);
        self.save()
    }

    /// Write the file, replacing it atomically, or delete it if empty.
    fn save(&self) -> io::Result<()> {
        if self.channels.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
        }
        let entries: Vec<Entry> = self
            .channels
            .iter()
            .map(|(channel, original)| Entry {
                chip: Chip::open(&channel.hwmon_path)
                    .map_or_else(|_| String::new(), |chip| chip.qualified),
                hwmon_dir: channel.hwmon_path.clone(),
                index: channel.index,
                original: *original,
            })
            .collect();
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let partial = self.path.with_extension("tmp");
        fs::write(&partial, serde_json::to_vec_pretty(&entries)?)?;
        fs::rename(&partial, &self.path)
    }
}

/// Find a recorded channel's chip, which may have a new `hwmonN` by now.
fn locate(entry: &Entry) -> PwmChannel {
    let dir = entry
        .hwmon_dir
        .parent()
        .and_then(|root| Catalogue::scan(root).ok())
        .and_then(|catalogue| {
            catalogue
                .find(&entry.chip)
                .ok()
                .map(|chip| chip.dir.clone())
        })
        .unwrap_or_else(|| entry.hwmon_dir.clone());
    PwmChannel::new(dir, entry.index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::FakeSysfs;

    #[test]
    fn a_record_follows_its_chip_to_a_new_hwmon_number() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tree = FakeSysfs::create(dir.path()).expect("tree");
        let old = tree.add_chip("nct6798").expect("chip");
        old.set_device("platform/nct6775.656", &[]).expect("device");
        let file = dir.path().join("originals.json");
        let original = Original {
            enable: 5,
            duty: 90,
            mode: Some(1),
        };
        Originals::load(file.clone())
            .expect("load")
            .insert(&PwmChannel::new(old.dir(), 2), original)
            .expect("insert");

        fs::remove_dir_all(old.dir()).expect("unload driver");
        let new = tree.add_chip("nct6798").expect("chip");
        new.set_device("platform/nct6775.656", &[]).expect("device");
        let reloaded = Originals::load(file).expect("reload");
        assert_eq!(reloaded.get(&PwmChannel::new(new.dir(), 2)), Some(original));
    }

    #[test]
    fn an_unusable_record_is_an_error_not_an_empty_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("originals.json");
        fs::write(&file, "not json").expect("write");
        assert!(Originals::load(file).is_err());
    }
}
