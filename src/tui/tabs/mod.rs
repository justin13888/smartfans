//! The three TUI tabs: monitor, rules, and debug.

mod debug;
mod monitor;
mod rules;

pub use debug::DebugTab;
pub use monitor::render as render_monitor;
pub use rules::RulesTab;
