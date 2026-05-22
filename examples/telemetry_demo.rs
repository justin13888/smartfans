//! Example: the telemetry ring buffer and the rotating CSV writer.
//!
//! ```text
//! cargo run --example telemetry_demo
//! ```
//!
//! Pushes frames through a small ring buffer (showing eviction) and writes a
//! batch through a `CsvWriter` with a tiny rotation threshold (showing the
//! `.bak` files it leaves behind).

use smartfans::telemetry::{CsvWriter, RingBuffer, TelemetryFrame};

fn make_frame(tick: u64) -> TelemetryFrame {
    let mut frame = TelemetryFrame::new(tick * 1000);
    frame
        .sensors
        .insert("k10temp:Tctl".to_owned(), 60.0 + tick as f32);
    frame
        .commands
        .insert("front".to_owned(), 0.30 + tick as f32 * 0.01);
    frame
        .tachs
        .insert("front".to_owned(), Some(800 + (tick as u32) * 10));
    frame
}

fn main() -> eyre::Result<()> {
    // --- Ring buffer: capacity 5, 12 frames pushed ---
    let mut ring = RingBuffer::new(5);
    for tick in 0..12 {
        ring.push(make_frame(tick));
    }
    println!(
        "ring buffer: pushed 12 frames into capacity {} → len {}",
        ring.capacity(),
        ring.len(),
    );
    let recent: Vec<u64> = ring.recent(3).map(|f| f.timestamp_ms).collect();
    println!("  three most recent timestamps: {recent:?}");

    // --- CSV writer: tiny rotation threshold so a batch trips it ---
    let dir = std::env::temp_dir().join("smartfans-telemetry-demo");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("telemetry.csv");
    for entry in std::fs::read_dir(&dir)?.filter_map(Result::ok) {
        let _ = std::fs::remove_file(entry.path());
    }

    let mut writer = CsvWriter::open(path.clone(), 400)?;
    for tick in 0..40 {
        writer.write(&make_frame(tick))?;
    }
    writer.flush()?;
    drop(writer);

    let files: Vec<String> = std::fs::read_dir(&dir)?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    println!(
        "\nCSV writer: wrote 40 frames to {} (rotation at 400 bytes)",
        path.display(),
    );
    println!("  files left behind: {}", files.len());
    for name in &files {
        println!("    {name}");
    }
    println!(
        "  active file holds {} line(s)",
        std::fs::read_to_string(&path)?.lines().count(),
    );
    Ok(())
}
