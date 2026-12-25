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

pub mod qr;
mod transcript;
pub mod root;
pub mod session_list;
pub mod settings;

pub mod sidebar;
mod motion_preference;
pub mod custom_theme;
pub mod theme;
pub mod ui;
mod webview;

mod usage_pricing;
mod ui_diagnostics;
