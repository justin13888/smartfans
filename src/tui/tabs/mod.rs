//! The three TUI tabs: monitor, rules, and debug.

mod debug;
mod monitor;
mod rules;

pub use debug::DebugTab;
pub use monitor::MonitorTab;
pub use rules::RulesTab;
