use super::*;
use crate::sys::cmd;

pub(in crate::desktop::window_capture) fn list() -> Result<Vec<Window>, &'static str> {
    let bytes = output(
        cmd("osascript").args(["-l", "JavaScript", "-e", include_str!("macos_list.js")]),
        LIST_FAILED,
    )?;
    serde_json::from_slice(&bytes).map_err(|_| LIST_FAILED)
}

const SCREEN_RECORDING: &str =
    "ウィンドウの画像を取得できませんでした。画面収録の許可を確認してください";

fn image_command(window: &Window, path: &Path) -> std::process::Command {
    let mut command = cmd("screencapture");
    command
        .args(["-x", "-o", "-t", "png", "-l", &window.id.to_string()])
        .arg(path);
    command
}

pub(in crate::desktop::window_capture) fn image(window: &Window, path: &Path) -> Result<(), &'static str> {
    output(&mut image_command(window, path), SCREEN_RECORDING)?;
    Ok(())
}

pub(in crate::desktop::window_capture) fn control_image(
    window: &Window,
    path: &Path,
    check: Check<'_>,
) -> Result<(), &'static str> {
    control_command(&mut image_command(window, path), check, SCREEN_RECORDING)?;
    Ok(())
}

fn text_command(window: &Window) -> Option<std::process::Command> {
    if window.title.is_empty() {
        return None;
    }
    let mut command = cmd("osascript");
    command.args([
        "-l",
        "JavaScript",
        "-e",
        include_str!("macos_text.js"),
        "--",
        &window.pid.to_string(),
        &window.title,
    ]);
    Some(command)
}

pub(in crate::desktop::window_capture) fn text(window: &Window) -> Option<Vec<TextRow>> {
    match text_command(window) {
        Some(mut command) => text_output(&mut command),
        None => Some(Vec::new()),
    }
}

pub(in crate::desktop::window_capture) fn control_text(
    window: &Window,
    check: Check<'_>,
) -> Option<Vec<TextRow>> {
    let output = control_command(&mut text_command(window)?, check, TEXT_FAILED).ok()?;
    serde_json::from_str(&output).ok()
}

#[derive(Deserialize)]
struct ControlWindow {
    #[serde(flatten)]
    window: Window,
    app_id: String,
    bounds: Bounds,
}

pub(in crate::desktop::window_capture) fn control_windows(
    check: Check<'_>,
) -> Result<Vec<Target>, &'static str> {
    let output = control_command(
        cmd("osascript").args([
            "-l",
            "JavaScript",
            "-e",
            include_str!("macos_list.js"),
            "--",
            "control",
        ]),
        check,
        LIST_FAILED,
    )?;
    let windows: Vec<ControlWindow> = serde_json::from_str(&output).map_err(|_| LIST_FAILED)?;
    Ok(windows
        .into_iter()
        .map(|row| Target::new(row.window, &row.app_id, row.bounds))
        .collect())
}

pub(in crate::desktop::window_capture) fn control_target(
    window: &Window,
    check: Check<'_>,
) -> Option<Target> {
    control_windows(check)
        .ok()?
        .into_iter()
        .find(|target| target.window().id == window.id && target.window().pid == window.pid)
}

pub(in crate::desktop::window_capture) fn control_act(
    target: &Target,
    action: &Action,
    check: Check<'_>,
) -> Result<(), &'static str> {
    use app_control::{ACTION_FAILED, NOT_FRONT};
    use std::io::Write as _;
    let current = verify_target(target, check)?;
    if !current.window().front {
        return Err(NOT_FRONT);
    }
    if let Some((x, y)) = action.point() {
        current.bounds.point(x, y)?;
    }
    let mut script = tempfile::Builder::new()
        .suffix(".swift")
        .tempfile()
        .map_err(|_| ACTION_FAILED)?;
    script
        .write_all(include_bytes!("macos_input.swift"))
        .map_err(|_| ACTION_FAILED)?;
    let mut request = tempfile::NamedTempFile::new().map_err(|_| ACTION_FAILED)?;
    let args = serde_json::json!({
        "id": current.window().id, "pid": current.window().pid,
        "app_id": current.app_id, "action": action,
    });
    serde_json::to_writer(request.as_file_mut(), &args).map_err(|_| ACTION_FAILED)?;
    let result = control_command(
        cmd("/usr/bin/swift").arg(script.path()).arg(request.path()),
        check,
        ACTION_FAILED,
    )?;
    match result.trim() {
        "ok" => Ok(()),
        "front" => Err(NOT_FRONT),
        "protected" => Err(app_control::PROTECTED),
        "bounds" => Err(app_control::OUTSIDE),
        "changed" => Err(WINDOW_CHANGED),
        _ => Err(ACTION_FAILED),
    }
}
