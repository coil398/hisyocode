#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

pub mod composer;
#[cfg(any(windows, test))]
mod windows_clipboard;
pub mod fill;
pub mod find;
pub mod keys;
pub mod live;
pub mod remote;
pub mod palette;
mod prose;
mod transcript_link;
mod transcript_cache;
mod transcript_markdown;
mod transcript_view;
pub mod qr;
pub mod root;
pub mod session_list;
pub mod settings;
mod agent_mcp_settings;
mod mcp_settings;
pub mod sidebar;
pub mod theme;
pub mod ui;
mod webview;
mod usage_pricing;
mod ui_diagnostics;
