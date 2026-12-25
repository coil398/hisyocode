use super::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::{
    control_act, control_image, control_target, control_text, control_windows, image, list, text,
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::{
    control_act, control_image, control_target, control_text, control_windows, image, list, text,
};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{control_act, control_target, control_windows, image, list, text};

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

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn control_windows(_: Check<'_>) -> Result<Vec<Target>, &'static str> {
    Err(app_control::UNAVAILABLE)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn control_target(_: &Window, _: Check<'_>) -> Option<Target> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) fn control_act(_: &Target, _: &Action, _: Check<'_>) -> Result<(), &'static str> {
    Err(app_control::UNAVAILABLE)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn control_image(
    window: &Window,
    path: &Path,
    check: Check<'_>,
) -> Result<(), &'static str> {
    check()?;
    image(window, path)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn control_text(window: &Window, check: Check<'_>) -> Option<Vec<TextRow>> {
    check().ok()?;
    text(window)
}
