use super::*;
use crate::sys::cmd;

pub(in crate::window_capture) fn list() -> Result<Vec<Window>, &'static str> {
    let bytes = output(
        cmd("osascript").args(["-l", "JavaScript", "-e", include_str!("macos_list.js")]),
        LIST_FAILED,
    )?;
    serde_json::from_slice(&bytes).map_err(|_| LIST_FAILED)
}

pub(in crate::window_capture) fn image(window: &Window, path: &Path) -> Result<(), &'static str> {
    output(
        cmd("screencapture")
            .args(["-x", "-o", "-t", "png", "-l", &window.id.to_string()])
            .arg(path),
        "ウィンドウの画像を取得できませんでした。画面収録の許可を確認してください",
    )?;
    Ok(())
}

pub(in crate::window_capture) fn text(window: &Window) -> Option<Vec<TextRow>> {
    if window.title.is_empty() {
        return Some(Vec::new());
    }
    text_output(cmd("osascript").args([
        "-l",
        "JavaScript",
        "-e",
        include_str!("macos_text.js"),
        "--",
        &window.pid.to_string(),
        &window.title,
    ]))
}
