//! The TUI's tabs: monitor and rules.

mod monitor;
mod rules;

pub use monitor::render as render_monitor;
pub use rules::RulesTab;
