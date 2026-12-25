//! 画面の撮影・操作、通知、読み上げなど OS に触るところ。

pub mod announce;
pub mod app_control;
pub mod browser_automation;
pub mod deep_link;
pub mod devices;
#[cfg(target_os = "macos")]
pub(crate) mod mac_notify;
pub mod notify;
pub mod resources;
#[cfg(any(unix, windows))]
pub mod screen_reader;
pub mod screen_record;
pub mod window_capture;
