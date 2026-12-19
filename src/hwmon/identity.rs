//! Boot-stable identity for an hwmon device.

use std::fs;
use std::path::Path;

use super::{attr, dir_name};

/// Attributes of the backing device that identify the hardware itself: a SCSI
/// disk's WWN and an NVMe controller's serial number.
const HARDWARE_IDS: [&str; 2] = ["wwid", "serial"];

/// Derive an identity for the device behind an `hwmonN` directory.
///
/// Prefers an ID burned into the hardware, then the bus position, which holds
/// for as long as the part stays in the same slot. Bus, USB and HID instance
/// numbers are assigned at probe time, so those are dropped. Only a device
/// with no parent at all falls back to the unstable `hwmonN`.
pub(super) fn of(hwmon_dir: &Path) -> String {
    let device = hwmon_dir.join("device");
    for file in HARDWARE_IDS {
        if let Ok(id) = attr::read_string(&device.join(file))
            && !id.is_empty()
        {
            return id.split_whitespace().collect::<Vec<_>>().join("_");
        }
    }
    let Ok(path) = fs::canonicalize(&device) else {
        return dir_name(hwmon_dir);
    };
    from_bus_path(&path)
}

/// Reduce a `/sys/devices/...` path to the part that is stable across boots.
fn from_bus_path(path: &Path) -> String {
    let parts: Vec<&str> = path.iter().filter_map(|part| part.to_str()).collect();
    let Some(&leaf) = parts.last() else {
        return String::new();
    };
    if is_pci_address(leaf) {
        return leaf.to_owned();
    }
    let slot = parts
        .iter()
        .rev()
        .find(|part| is_pci_address(part) || is_usb_port(part));
    match (slot, i2c_address(leaf)) {
        (Some(slot), Some(address)) => format!("{slot}/i2c-{address}"),
        (Some(slot), None) => (*slot).to_owned(),
        (None, Some(address)) => format!("i2c-{address}"),
        (None, None) => leaf.to_owned(),
    }
}

/// `0000:03:00.0`
fn is_pci_address(part: &str) -> bool {
    let bytes = part.as_bytes();
    bytes.len() == 12
        && bytes.iter().enumerate().all(|(i, byte)| match i {
            4 | 7 => *byte == b':',
            10 => *byte == b'.',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// `1-9` or `1-9.2`, but not the interface `1-9:1.0`.
fn is_usb_port(part: &str) -> bool {
    part.split_once('-').is_some_and(|(bus, port)| {
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits(bus) && port.split('.').all(digits) && i2c_address(part).is_none()
    })
}

/// The `0051` in an i2c client name such as `18-0051`.
fn i2c_address(part: &str) -> Option<&str> {
    let (bus, address) = part.split_once('-')?;
    let is_client = !bus.is_empty()
        && bus.bytes().all(|b| b.is_ascii_digit())
        && address.len() == 4
        && address.bytes().all(|b| b.is_ascii_hexdigit());
    is_client.then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_paths_keep_the_slot_and_drop_probe_order() {
        let cases = [
            (
                "/sys/devices/pci0000:00/0000:00:01.1/0000:03:00.0",
                "0000:03:00.0",
            ),
            (
                "/sys/devices/pci0000:00/0000:00:14.0/i2c-18/18-0051",
                "0000:00:14.0/i2c-0051",
            ),
            (
                "/sys/devices/pci0000:00/0000:12:00.0/usb1/1-9/1-9:1.0/0003:1B1C:1C23.000D",
                "1-9",
            ),
            (
                "/sys/devices/pci0000:00/0000:0d:00.0/ieee80211/phy0",
                "0000:0d:00.0",
            ),
            ("/sys/devices/platform/nct6775.656", "nct6775.656"),
            ("/sys/devices/i2c-3/3-004c", "i2c-004c"),
        ];
        for (path, expected) in cases {
            assert_eq!(from_bus_path(Path::new(path)), expected, "{path}");
        }
    }
}
