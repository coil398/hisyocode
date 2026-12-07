use super::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::{image, list, text};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::{image, list, text};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{image, list, text};

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn list() -> Result<Vec<Window>, &'static str> {
    Err("この環境ではウィンドウを添えられません")
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn image(_: &Window, _: &Path) -> Result<(), &'static str> {
    Err(CAPTURE_FAILED)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn text(_: &Window) -> Option<Vec<TextRow>> {
    None
}
