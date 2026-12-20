//! `smartfans-tui` — interactive terminal UI for the smartfans daemon.
//!
//! A thin shell that parses arguments, installs a terminal-restoring panic
//! hook, and hands off to [`smartfans::tui::run`].

use std::path::PathBuf;

use clap::Parser;

/// Command-line arguments for `smartfans-tui`.
#[derive(Debug, Parser)]
#[command(
    name = "smartfans-tui",
    about = "Interactive terminal UI for the smartfans daemon",
    version = smartfans::VERSION
)]
struct Args {
    /// Daemon socket [default: the system daemon's, else this user's].
    #[arg(long)]
    socket: Option<PathBuf>,
}

/// Install a panic hook that restores the terminal before the panic message
/// is printed, so a crash never leaves the terminal in raw mode.
fn install_terminal_restore_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // A terminal that cannot be restored cannot show an error either.
        drop(crossterm::terminal::disable_raw_mode());
        drop(crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::LeaveAlternateScreen,
        ));
        previous(info);
    }));
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args = Args::parse();
    install_terminal_restore_hook();
    let socket = args.socket.unwrap_or_else(smartfans::ipc::default_socket);
    smartfans::tui::run(&socket).await?;
    Ok(())
}
