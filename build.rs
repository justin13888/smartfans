//! Embeds the git revision in `smartfans::VERSION`.

use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=.git/HEAD");
    println!("cargo::rerun-if-changed=.git/logs/HEAD");
    let package = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    // Builds from a source tarball have no git metadata.
    let revision = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|rev| format!(" ({})", rev.trim()))
        .unwrap_or_default();
    println!("cargo::rustc-env=SMARTFANS_VERSION={package}{revision}");
}
