//! Example: take control of one PWM channel, set a duty, then restore it.
//!
//! This is the riskiest subsystem to validate on real hardware. Point it at a
//! single channel and watch the fan respond:
//!
//! ```text
//! cargo run --example actuator_set -- \
//!     --hwmon-path /sys/class/hwmon/hwmon3 --pwm 1 --duty 150
//! ```
//!
//! The channel is always restored to its original control mode on a clean
//! exit — either Ctrl-C or after `--hold-secs` elapses.

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use smartfans::actuator::{Actuator, RealHwmonActuator};
use smartfans::types::{DutyCycle, PwmChannel};

#[derive(Parser)]
#[command(about = "Take control of a PWM channel, set a duty, then restore it")]
struct Args {
    /// hwmon directory containing the channel, e.g. /sys/class/hwmon/hwmon3.
    #[arg(long)]
    hwmon_path: PathBuf,
    /// PWM index — the N in pwmN.
    #[arg(long)]
    pwm: u8,
    /// Duty cycle to set, 0-255.
    #[arg(long)]
    duty: u8,
    /// Seconds to hold the duty before restoring (Ctrl-C also restores).
    #[arg(long, default_value_t = 15)]
    hold_secs: u64,
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args = Args::parse();
    let channel = PwmChannel::new(&args.hwmon_path, args.pwm);
    let originals = std::env::temp_dir().join("smartfans-actuator-set.json");
    let actuator = RealHwmonActuator::new(&originals)?;

    println!("taking control of {channel}");
    actuator.take_control(&channel)?;
    actuator.set_duty(&channel, DutyCycle(args.duty))?;
    println!(
        "set duty to {} — holding {}s (Ctrl-C restores early)",
        args.duty, args.hold_secs,
    );
    if let Some(rpm) = actuator.tach(&channel)? {
        println!("tachometer reads {rpm} RPM");
    }

    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result?;
            println!("\ninterrupted");
        }
        () = tokio::time::sleep(Duration::from_secs(args.hold_secs)) => {
            println!("hold elapsed");
        }
    }

    actuator.release(&channel)?;
    println!("restored {channel} to its original control mode");
    Ok(())
}
