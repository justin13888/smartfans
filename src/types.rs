//! Shared primitive types used by every subsystem.
//!
//! These newtypes give each quantity a distinct compile-time identity so a
//! temperature can never be passed where a duty cycle is expected, and so the
//! unit of every value is unambiguous at every call site.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// A temperature in degrees Celsius.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Celsius(pub f32);

impl fmt::Display for Celsius {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // No unit suffix: callers (and `thiserror` messages) append `°C`.
        write!(f, "{}", self.0)
    }
}

/// A PWM duty cycle in the range `[0, 255]`, where `255` is 100% duty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DutyCycle(pub u8);

impl DutyCycle {
    /// The minimum duty cycle (fan signal fully off).
    pub const MIN: Self = Self(0);
    /// The maximum duty cycle (fan signal at 100%).
    pub const MAX: Self = Self(255);

    /// Clamp this duty cycle into the inclusive range `[lo, hi]`.
    ///
    /// `lo` must not exceed `hi`; callers pass validated `(floor, ceiling)`
    /// pairs from the configuration subsystem.
    #[must_use]
    pub fn clamp(self, lo: Self, hi: Self) -> Self {
        Self(self.0.clamp(lo.0, hi.0))
    }

    /// Convert from a fraction in `[0.0, 1.0]`, saturating at the boundaries.
    ///
    /// Values outside the range are clamped; `NaN` maps to [`DutyCycle::MIN`].
    #[must_use]
    pub fn from_fraction(f: f32) -> Self {
        if f.is_nan() {
            return Self::MIN;
        }
        Self((f.clamp(0.0, 1.0) * 255.0).round() as u8)
    }

    /// Express this duty cycle as a fraction in `[0.0, 1.0]`.
    #[must_use]
    pub fn as_fraction(self) -> f32 {
        f32::from(self.0) / 255.0
    }
}

impl fmt::Display for DutyCycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A fan speed in revolutions per minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Rpm(pub u32);

impl fmt::Display for Rpm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Stable sensor identifier derived from `(chip_name, label_or_index)`.
///
/// Deliberately *not* tied to the `hwmonN` allocation-order number, which the
/// kernel can reassign across boots.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SensorId(pub String);

impl SensorId {
    /// Borrow the identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SensorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for SensorId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for SensorId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Identifier for a configured fan group.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GroupId(pub String);

impl GroupId {
    /// Borrow the identifier as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GroupId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for GroupId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for GroupId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Identifies a single PWM channel within the `hwmon` sysfs tree.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PwmChannel {
    /// Path to the hwmon directory, e.g. `/sys/class/hwmon/hwmon3`.
    pub hwmon_path: PathBuf,
    /// PWM index — the `N` in `pwmN`.
    pub index: u8,
}

impl PwmChannel {
    /// Construct a channel from an hwmon directory and a PWM index.
    #[must_use]
    pub fn new(hwmon_path: impl Into<PathBuf>, index: u8) -> Self {
        Self {
            hwmon_path: hwmon_path.into(),
            index,
        }
    }

    /// Path to the duty-cycle file (`hwmon_path/pwmN`).
    #[must_use]
    pub fn pwm_path(&self) -> PathBuf {
        self.hwmon_path.join(format!("pwm{}", self.index))
    }

    /// Path to the control-mode file (`hwmon_path/pwmN_enable`).
    #[must_use]
    pub fn enable_path(&self) -> PathBuf {
        self.hwmon_path.join(format!("pwm{}_enable", self.index))
    }

    /// Path to the output-type file (`hwmon_path/pwmN_mode`).
    #[must_use]
    pub fn mode_path(&self) -> PathBuf {
        self.hwmon_path.join(format!("pwm{}_mode", self.index))
    }

    /// Path to the co-located tachometer file (`hwmon_path/fanN_input`).
    #[must_use]
    pub fn tach_path(&self) -> PathBuf {
        self.hwmon_path.join(format!("fan{}_input", self.index))
    }
}

/// How a header drives its fan (`pwmN_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PwmMode {
    /// By voltage, for 3-pin fans.
    Dc = 0,
    /// By a PWM signal, for 4-pin fans.
    Pwm = 1,
}

impl fmt::Display for PwmChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/pwm{}", self.hwmon_path.display(), self.index)
    }
}

/// One temperature sensor reading captured at a single poll.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorReading {
    /// Stable identifier of the sensor this reading came from.
    pub id: SensorId,
    /// The temperature measured.
    pub value: Celsius,
    /// Capture time as Unix-epoch milliseconds.
    pub timestamp_ms: u64,
}

/// All sensor readings produced by a single poll cycle.
pub type SensorReadings = HashMap<SensorId, SensorReading>;

/// Commanded duty cycles for all fan groups — the output of one control step.
pub type FanCommands = HashMap<GroupId, DutyCycle>;

/// Current Unix-epoch time in milliseconds.
///
/// Used to stamp readings and telemetry frames. Falls back to `0` only if the
/// system clock is set before the Unix epoch, which cannot happen in practice.
#[must_use]
pub fn unix_millis_now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duty_clamp_bounds_value() {
        assert_eq!(
            DutyCycle(200).clamp(DutyCycle(60), DutyCycle(180)),
            DutyCycle(180)
        );
        assert_eq!(
            DutyCycle(10).clamp(DutyCycle(60), DutyCycle(180)),
            DutyCycle(60)
        );
        assert_eq!(
            DutyCycle(120).clamp(DutyCycle(60), DutyCycle(180)),
            DutyCycle(120)
        );
    }

    #[test]
    fn duty_from_fraction_saturates() {
        assert_eq!(DutyCycle::from_fraction(0.0), DutyCycle(0));
        assert_eq!(DutyCycle::from_fraction(1.0), DutyCycle(255));
        assert_eq!(DutyCycle::from_fraction(0.5), DutyCycle(128));
        assert_eq!(DutyCycle::from_fraction(-1.0), DutyCycle::MIN);
        assert_eq!(DutyCycle::from_fraction(2.0), DutyCycle::MAX);
        assert_eq!(DutyCycle::from_fraction(f32::NAN), DutyCycle::MIN);
    }

    #[test]
    fn duty_as_fraction_round_trips_endpoints() {
        assert!((DutyCycle::MIN.as_fraction() - 0.0).abs() < f32::EPSILON);
        assert!((DutyCycle::MAX.as_fraction() - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn pwm_channel_paths_follow_convention() {
        let ch = PwmChannel::new("/sys/class/hwmon/hwmon3", 1);
        assert_eq!(ch.pwm_path(), PathBuf::from("/sys/class/hwmon/hwmon3/pwm1"));
        assert_eq!(
            ch.enable_path(),
            PathBuf::from("/sys/class/hwmon/hwmon3/pwm1_enable")
        );
        assert_eq!(
            ch.tach_path(),
            PathBuf::from("/sys/class/hwmon/hwmon3/fan1_input")
        );
    }

    #[test]
    fn id_types_convert_from_strings() {
        assert_eq!(SensorId::from("k10temp:Tctl").as_str(), "k10temp:Tctl");
        assert_eq!(
            GroupId::from("front_intake".to_owned()).as_str(),
            "front_intake"
        );
    }

    #[test]
    fn celsius_display_has_no_unit_suffix() {
        assert_eq!(Celsius(72.5).to_string(), "72.5");
    }
}
