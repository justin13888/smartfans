//! Example: discover and print every temperature sensor at 1 Hz.
//!
//! Demonstrates the [`smartfans::sensor`] subsystem standalone. Run it against
//! real hardware to confirm a board exposes the expected `hwmon` sensors:
//!
//! ```text
//! cargo run --example sensor_dump
//! ```
//!
//! Or against a fake tree, with no hardware required:
//!
//! ```text
//! cargo run --example sensor_dump -- --hwmon-root /path/to/fake --iterations 3
//! ```

use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use clap::Parser;
use smartfans::sensor::{RealHwmonSource, SensorSource};

#[derive(Parser)]
#[command(about = "Discover and print hwmon temperature sensors")]
struct Args {
    /// hwmon sysfs root to read from.
    #[arg(long, default_value = "/sys/class/hwmon")]
    hwmon_root: PathBuf,
    /// Stop after this many polls (0 = run until interrupted).
    #[arg(long, default_value_t = 0)]
    iterations: u32,
}

fn main() -> eyre::Result<()> {
    let args = Args::parse();
    let source = RealHwmonSource::new(&args.hwmon_root, 0)?;

    let descriptors = source.discover()?;
    println!(
        "Discovered {} sensor(s) under {}:",
        descriptors.len(),
        args.hwmon_root.display(),
    );
    for descriptor in &descriptors {
        println!(
            "  {:<28} chip={:<12} label={}",
            descriptor.id, descriptor.chip_name, descriptor.label,
        );
    }
    println!();

    let mut polls = 0_u32;
    loop {
        let readings = source.read()?;
        let mut rows: Vec<_> = readings.values().collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));

        print!("poll {polls:>4}:");
        for reading in rows {
            print!("  {}={:.1}°C", reading.id, reading.value.0);
        }
        println!();

        polls += 1;
        if args.iterations != 0 && polls >= args.iterations {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}
