#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;
#[cfg(test)]
#[path = "../../test_sources.rs"]
mod test_sources;

#[cfg(test)]
#[path = "../../../third_party/gpui/src/platform/windows/ime_composition.rs"]
mod windows_ime_composition;

pub mod app_menu;
pub mod composer;
#[cfg(any(windows, test))]
mod windows_clipboard;
pub mod fill;
mod screen_reader;
pub mod find;
pub mod keys;
mod latest;
pub mod live;
pub mod remote;
pub mod palette;
mod prose;
mod transcript_link;
mod transcript_image;
mod transcript_cache;
mod transcript_markdown;
mod transcript_view;
pub mod qr;
pub mod root;
pub mod session_list;
pub mod settings;
mod agent_mcp_settings;
mod bundle_settings;
mod mcp_settings;
pub mod sidebar;
mod motion_preference;
pub mod custom_theme;
pub mod theme;
pub mod ui;
mod webview;
mod preview_protocol;
mod usage_pricing;
mod ui_diagnostics;
