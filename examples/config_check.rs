//! Example: load and validate a configuration file — a config linter.
//!
//! ```text
//! cargo run --example config_check -- --config path/to/config.toml
//! ```
//!
//! Exits 0 when the configuration is valid, 1 (with the precise error on
//! stderr) when it is not.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use smartfans::config;

#[derive(Parser)]
#[command(about = "Load and validate a smartfans configuration file")]
struct Args {
    /// Path to the TOML config file.
    #[arg(long)]
    config: PathBuf,
}

fn main() -> ExitCode {
    let args = Args::parse();
    match config::load(&args.config) {
        Ok(config) => {
            println!("OK — configuration is valid");
            println!("  poll interval : {} ms", config.daemon.poll_interval_ms);
            println!("  fan groups    : {}", config.fan_groups.len());
            for (id, group) in &config.fan_groups {
                println!(
                    "    {id}: floor={} ceiling={} channels={}",
                    group.floor,
                    group.ceiling,
                    group.channels.len(),
                );
            }
            println!("  rules         : {}", config.rules.len());
            for rule in &config.rules {
                println!(
                    "    {} -> {} (target {}°C, ceiling {}°C)",
                    rule.sensor_alias, rule.primary, rule.target_c, rule.ceiling_c,
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("INVALID — {err}");
            ExitCode::FAILURE
        }
    }
}
