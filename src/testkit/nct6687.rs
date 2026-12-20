//! [`Nct6687`] — how the out-of-tree `nct6687` driver behaves, quirks included.
//!
//! Modelled on `nct6687.c` at commit `834ff3a` of
//! <https://github.com/Fred78290/nct6687d>.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::actuator::Registers;
use crate::hwmon::HwmonError;

/// A chip whose `pwmN` reads the output, not what was last written to it.
///
/// - `pwmN_enable` takes 1, 2 and 99, and rejects everything else, including
///   the 0 that elsewhere means full speed.
/// - Writing `pwmN` switches the channel to manual.
/// - The output follows a write only after a while.
#[derive(Debug)]
pub struct Nct6687 {
    /// How long the output takes to follow.
    lag: Duration,
    /// Channels by the path of their `pwmN`.
    channels: Mutex<HashMap<PathBuf, Channel>>,
}

/// One channel.
#[derive(Debug)]
struct Channel {
    /// `pwmN_enable`.
    enable: u8,
    /// What the fan gets.
    output: u8,
    /// What it will get, and when, soonest first.
    pending: VecDeque<(Instant, u8)>,
    /// The driver fails every write.
    broken: bool,
    /// The chip takes writes but its output never follows.
    deaf: bool,
    /// Writes to `pwmN` so far.
    writes: usize,
}

impl Nct6687 {
    /// A chip without channels whose output follows after `lag`.
    #[must_use]
    pub fn new(lag: Duration) -> Self {
        Self {
            lag,
            channels: Mutex::new(HashMap::new()),
        }
    }

    /// Add a channel under firmware control.
    pub fn add_channel(&self, pwm_path: PathBuf, output: u8) {
        let channel = Channel {
            enable: 2,
            output,
            pending: VecDeque::new(),
            broken: false,
            deaf: false,
            writes: 0,
        };
        self.lock().insert(pwm_path, channel);
    }

    /// Make every write to a channel fail from now on.
    pub fn break_writes(&self, pwm_path: &Path) {
        self.with(pwm_path, |channel| channel.broken = true);
    }

    /// Accept writes without acting on them, as system fans on some MSI boards
    /// do without `msi_fan_brute_force`.
    pub fn ignore_writes(&self, pwm_path: &Path) {
        self.with(pwm_path, |channel| channel.deaf = true);
    }

    /// Have the firmware take a channel back and run it at some duty.
    pub fn firmware_takes(&self, pwm_path: &Path, output: u8) {
        self.with(pwm_path, |channel| {
            channel.enable = 2;
            channel.output = output;
            channel.pending.clear();
        });
    }

    /// `(enable, output, writes so far)`.
    #[must_use]
    pub fn state(&self, pwm_path: &Path) -> (u8, u8, usize) {
        let mut state = (0, 0, 0);
        self.with(pwm_path, |channel| {
            state = (channel.enable, channel.output, channel.writes);
        });
        state
    }

    /// Lock the channels.
    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, Channel>> {
        self.channels.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Act on a channel once its output has caught up.
    fn with(&self, pwm_path: &Path, act: impl FnOnce(&mut Channel)) {
        if let Some(channel) = self.lock().get_mut(pwm_path) {
            let now = Instant::now();
            while let Some((_, duty)) = channel.pending.pop_front_if(|(at, _)| now >= *at) {
                channel.output = duty;
            }
            act(channel);
        }
    }
}

/// Which attribute of which channel a path means.
fn parse(path: &Path) -> (PathBuf, bool) {
    let text = path.to_string_lossy();
    match text.strip_suffix("_enable") {
        Some(pwm) => (PathBuf::from(pwm), true),
        None => (path.to_path_buf(), false),
    }
}

/// An error as the kernel would return it.
fn refuse(path: &Path, kind: io::ErrorKind) -> HwmonError {
    HwmonError::Io {
        path: path.to_path_buf(),
        source: kind.into(),
    }
}

impl Registers for Nct6687 {
    fn read(&self, path: &Path) -> Result<u8, HwmonError> {
        let (pwm, is_enable) = parse(path);
        let mut found = Err(refuse(path, io::ErrorKind::NotFound));
        self.with(&pwm, |channel| {
            found = Ok(if is_enable {
                channel.enable
            } else {
                channel.output
            });
        });
        found
    }

    fn write(&self, path: &Path, value: u8) -> Result<(), HwmonError> {
        let (pwm, is_enable) = parse(path);
        let mut outcome = Err(refuse(path, io::ErrorKind::NotFound));
        self.with(&pwm, |channel| {
            outcome = match (is_enable, value) {
                _ if channel.broken => Err(refuse(path, io::ErrorKind::Other)),
                (true, 1) => {
                    channel.enable = 1;
                    Ok(())
                }
                (true, 2 | 99) => {
                    channel.enable = 2;
                    Ok(())
                }
                (true, _) => Err(refuse(path, io::ErrorKind::InvalidInput)),
                (false, duty) => {
                    let now = Instant::now();
                    channel.enable = 1;
                    channel.writes += 1;
                    if !channel.deaf {
                        channel.pending.push_back((now + self.lag, duty));
                    }
                    Ok(())
                }
            };
        });
        outcome
    }
}
