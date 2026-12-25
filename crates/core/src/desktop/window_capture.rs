//! Local desktop windows and captures for an explicitly selected draft.
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::desktop::app_control::{self, Action, Bounds, Observation, Target};

mod platform;

const LIST_FAILED: &str = "ウィンドウ一覧を取得できませんでした";
const CAPTURE_FAILED: &str = "ウィンドウの画像を取得できませんでした";
pub const WINDOW_CHANGED: &str = "選んだウィンドウが変わりました。選び直してください";
pub const TEXT_FAILED: &str = "ウィンドウのテキストを取得できませんでした";
const SAVE_FAILED: &str = "ウィンドウの画像を保存できませんでした";
const TOO_LARGE: &str = "画像が大きすぎます";
const MAX_PNG: u64 = 10 * 1024 * 1024;
const MAX_PIXELS: u64 = 16_777_216;
const MAX_TEXT: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Window {
    id: u64,
    pid: u32,
    pub app: String,
    pub title: String,
    pub front: bool,
}

impl Window {
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

pub(crate) type Check<'a> = &'a dyn Fn() -> Result<(), &'static str>;

pub(crate) fn control_windows(check: Check<'_>) -> Result<Vec<Target>, &'static str> {
    platform::control_windows(check)
}

pub(crate) fn control_target(id: u64, pid: u32, check: Check<'_>) -> Result<Target, &'static str> {
    check()?;
    let target = platform::control_target(
        &Window {
            id,
            pid,
            app: String::new(),
            title: String::new(),
            front: false,
        },
        check,
    );
    check()?;
    target.ok_or(WINDOW_CHANGED)
}

pub(crate) fn control_act(
    target: &Target,
    action: &Action,
    check: Check<'_>,
) -> Result<(), &'static str> {
    let current = verify_target(target, check)?;
    control_text(&current, check)?;
    platform::control_act(&current, action, check)
}

fn verify_target(target: &Target, check: Check<'_>) -> Result<Target, &'static str> {
    check()?;
    let current = platform::control_target(target.window(), check);
    check()?;
    let current = current.ok_or(WINDOW_CHANGED)?;
    if current.app_id != target.app_id || current.protected() {
        return Err(app_control::PROTECTED);
    }
    Ok(current)
}

pub(crate) fn control_observe(
    target: &Target,
    check: Check<'_>,
) -> Result<Observation, &'static str> {
    let current = verify_target(target, check)?;
    let rows = control_text(&current, check)?;
    let current = verify_target(target, check)?;
    let scratch = capture_scratch()?;
    let path = capture_path(&scratch)?;
    platform::control_image(current.window(), &path, check)?;
    let after = verify_target(target, check)?;
    if current.bounds != after.bounds {
        return Err(WINDOW_CHANGED);
    }
    let png = read_png(std::fs::File::open(path).map_err(|_| CAPTURE_FAILED)?)?;
    let text = rows
        .map(|rows| format_text(current.window(), &rows))
        .filter(|text| !text.is_empty());
    Ok(Observation {
        bounds: current.bounds,
        png,
        text,
    })
}

fn control_text(target: &Target, check: Check<'_>) -> Result<Option<Vec<TextRow>>, &'static str> {
    let rows = platform::control_text(target.window(), check);
    check()?;
    if rows
        .as_ref()
        .is_some_and(|rows| rows.iter().any(|row| row.protected))
    {
        return Err(app_control::PROTECTED);
    }
    Ok(rows)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Image,
    Text,
    Both,
}

impl Mode {
    pub fn has_image(self) -> bool {
        self != Self::Text
    }
}

pub struct Capture {
    pub image: Option<CapturedImage>,
    pub text: Option<String>,
}

pub struct CapturedImage {
    file: tempfile::NamedTempFile,
    bytes: u64,
}

impl CapturedImage {
    pub fn keep(self) -> Result<(std::path::PathBuf, u64), &'static str> {
        let (_, path) = self.file.keep().map_err(|_| SAVE_FAILED)?;
        Ok((path, self.bytes))
    }
}

pub fn list() -> Result<Vec<Window>, &'static str> {
    let _span = crate::dlog::slow("window_capture.list");
    let result = platform::list().map(|mut windows| {
        order_windows(&mut windows, std::process::id());
        windows
    });
    match &result {
        Ok(windows) => crate::dlog::kv(
            "window_capture.list",
            &[("count", &windows.len().to_string())],
        ),
        Err(error) => crate::dlog::kv("window_capture.list", &[("error", error)]),
    }
    result
}

fn order_windows(windows: &mut Vec<Window>, own_pid: u32) {
    windows.retain(|window| window.id != 0);
    windows.sort_by_key(|window| (window.pid == own_pid, !window.front));
    if windows.first().is_some_and(|window| window.pid != own_pid) {
        for (index, window) in windows.iter_mut().enumerate() {
            window.front = index == 0;
        }
    }
}

pub fn capture(home: &Path, selected: &Window, mode: Mode) -> Result<Capture, &'static str> {
    let _span = crate::dlog::slow("window_capture.capture");
    let result = capture_window(home, selected, mode);
    match &result {
        Ok(capture) => crate::dlog::kv(
            "window_capture.capture",
            &[
                ("mode", &format!("{mode:?}")),
                (
                    "image_bytes",
                    &capture
                        .image
                        .as_ref()
                        .map_or(0, |image| image.bytes)
                        .to_string(),
                ),
                (
                    "text_chars",
                    &capture
                        .text
                        .as_ref()
                        .map_or(0, |text| text.chars().count())
                        .to_string(),
                ),
            ],
        ),
        Err(error) => crate::dlog::kv(
            "window_capture.capture",
            &[("mode", &format!("{mode:?}")), ("error", error)],
        ),
    }
    result
}

fn capture_window(home: &Path, selected: &Window, mode: Mode) -> Result<Capture, &'static str> {
    capture_with(
        selected,
        mode,
        platform::list,
        |window| capture_image(home, window),
        platform::text,
    )
}

fn capture_with(
    selected: &Window,
    mode: Mode,
    mut list: impl FnMut() -> Result<Vec<Window>, &'static str>,
    image: impl FnOnce(&Window) -> Result<CapturedImage, &'static str>,
    text: impl FnOnce(&Window) -> Option<Vec<TextRow>>,
) -> Result<Capture, &'static str> {
    let is_same = |window: &Window| window.id == selected.id && window.pid == selected.pid;
    let current = list()?.into_iter().find(is_same).ok_or(WINDOW_CHANGED)?;
    let image = mode.has_image().then(|| image(&current)).transpose();
    let text = if mode != Mode::Image && image.is_ok() {
        match text(&current) {
            Some(rows) => Some(format_text(&current, &rows)).filter(|text| !text.trim().is_empty()),
            None => {
                crate::dlog::kv("window_capture.accessibility", &[("result", "unavailable")]);
                None
            }
        }
    } else {
        None
    };
    if !list()?.iter().any(is_same) {
        return Err(WINDOW_CHANGED);
    }
    let image = image?;
    if image.is_none() && text.is_none() {
        return Err(TEXT_FAILED);
    }
    Ok(Capture { image, text })
}

fn capture_image(home: &Path, selected: &Window) -> Result<CapturedImage, &'static str> {
    let scratch = capture_scratch()?;
    let path = capture_path(&scratch)?;
    platform::image(selected, &path)?;
    let png = read_png(std::fs::File::open(path).map_err(|_| CAPTURE_FAILED)?)?;
    let mut file = image_file(home)?;
    file.write_all(&png).map_err(|_| SAVE_FAILED)?;
    Ok(CapturedImage {
        file,
        bytes: png.len() as u64,
    })
}

fn capture_scratch() -> Result<tempfile::TempDir, &'static str> {
    let mut scratch = tempfile::Builder::new();
    scratch.prefix("hisyocode-window-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        scratch.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let scratch = scratch.tempdir().map_err(|_| SAVE_FAILED)?;
    #[cfg(windows)]
    crate::mcp_selection::restrict_windows_file(scratch.path()).map_err(|_| SAVE_FAILED)?;
    Ok(scratch)
}

fn capture_path(scratch: &tempfile::TempDir) -> Result<std::path::PathBuf, &'static str> {
    let path = scratch.path().join("window.png");
    #[cfg(windows)]
    {
        std::fs::File::create(&path).map_err(|_| SAVE_FAILED)?;
        crate::mcp_selection::restrict_windows_file(&path).map_err(|_| SAVE_FAILED)?;
    }
    Ok(path)
}

fn image_file(home: &Path) -> Result<tempfile::NamedTempFile, &'static str> {
    let dir = home.join(".hisyocode").join("attachments");
    std::fs::create_dir_all(&dir).map_err(|_| SAVE_FAILED)?;
    let file = tempfile::Builder::new()
        .prefix("window-")
        .suffix(".png")
        .tempfile_in(&dir)
        .map_err(|_| SAVE_FAILED)?;
    #[cfg(windows)]
    crate::mcp_selection::restrict_windows_file(file.path()).map_err(|_| SAVE_FAILED)?;
    Ok(file)
}

fn read_png(file: std::fs::File) -> Result<Vec<u8>, &'static str> {
    use image::ImageDecoder as _;
    let mut bytes = Vec::new();
    file.take(MAX_PNG + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CAPTURE_FAILED)?;
    if bytes.len() as u64 > MAX_PNG {
        return Err(TOO_LARGE);
    }
    let mut decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(&bytes))
        .map_err(|_| CAPTURE_FAILED)?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(TOO_LARGE);
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_PIXELS * 8);
    decoder.set_limits(limits).map_err(|_| TOO_LARGE)?;
    let mut pixels = vec![0; decoder.total_bytes() as usize];
    decoder
        .read_image(&mut pixels)
        .map_err(|_| CAPTURE_FAILED)?;
    Ok(bytes)
}

#[derive(Debug, Deserialize)]
struct TextRow {
    text: String,
    #[serde(default)]
    protected: bool,
}

pub(crate) fn sensitive(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "password",
        "passcode",
        "passwd",
        "secret",
        "token",
        "authorization:",
        "bearer ",
        "private key",
        "api key",
        "api_key",
        "apikey",
        "パスワード",
        "暗証番号",
        "秘密鍵",
        "アクセストークン",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

fn clean_line(text: &str, limit: usize) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

fn format_text(window: &Window, rows: &[TextRow]) -> String {
    let mut lines = [&window.app, &window.title]
        .into_iter()
        .filter(|text| !sensitive(text))
        .map(|text| clean_line(text, 300))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>();
    for row in rows
        .iter()
        .filter(|row| !row.protected && !sensitive(&row.text))
    {
        let line = clean_line(&row.text, 500);
        if !line.is_empty() && !lines.contains(&line) {
            lines.push(line);
        }
    }
    lines
        .join("\n")
        .chars()
        .take(MAX_TEXT)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn output(
    command: &mut std::process::Command,
    error: &'static str,
) -> Result<Vec<u8>, &'static str> {
    command_output(command).map_err(|_| error)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn text_output(command: &mut std::process::Command) -> Option<Vec<TextRow>> {
    match command_output(command) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).unwrap_or_default()),
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => None,
        Err(_) => Some(Vec::new()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn command_output(command: &mut std::process::Command) -> std::io::Result<Vec<u8>> {
    use std::process::Stdio;
    use std::time::Duration;

    let _span = crate::dlog::slow("window_capture.command");
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    wait_for_output(child, Duration::from_secs(8))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wait_for_output(
    mut child: std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<Vec<u8>> {
    use std::io;
    use std::thread;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + timeout;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let stdout = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    let stderr = thread::spawn(move || io::copy(&mut stderr, &mut io::sink()));
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) if !status.success() => {
                break Err(io::Error::other("window capture command failed"));
            }
            Ok(Some(_)) if stdout.is_finished() && stderr.is_finished() => {
                break stdout
                    .join()
                    .map_err(|_| io::Error::other("stdout reader panicked"))?;
            }
            Ok(_) => {}
            Err(error) => break Err(error),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            crate::dlog::kv(
                "window_capture.command",
                &[
                    ("result", "timeout"),
                    ("pid", &child.id().to_string()),
                    ("timeout_ms", &timeout.as_millis().to_string()),
                ],
            );
            break Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    };
    if result.is_err() {
        let _ = child.kill();
        child.wait()?;
    }
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn control_command(
    command: &mut std::process::Command,
    check: Check<'_>,
    error: &'static str,
) -> Result<String, &'static str> {
    use std::{
        os::unix::process::CommandExt as _,
        process::Stdio,
        time::{Duration, Instant},
    };
    check()?;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| error)?;
    let pipe = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = String::new();
        const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
        pipe.take(MAX_OUTPUT + 1).read_to_string(&mut bytes)?;
        if bytes.len() as u64 > MAX_OUTPUT {
            return Err(std::io::Error::other(
                "desktop command output exceeds its limit",
            ));
        }
        Ok(bytes)
    });
    let end = Instant::now() + Duration::from_secs(8);
    let result = loop {
        if let Err(error) = check() {
            break Err(error);
        }
        match child.try_wait() {
            Ok(Some(status)) if !status.success() => break Err(error),
            Ok(Some(_)) if reader.is_finished() => {
                return reader.join().map_err(|_| error)?.map_err(|_| error);
            }
            Err(_) => break Err(error),
            _ if Instant::now() >= end => break Err(error),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    // A script launcher can leave an interpreter running after its own exit.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    let _ = child.wait();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, pid: u32, title: &str, front: bool) -> Window {
        Window {
            id,
            pid,
            app: "Editor".into(),
            title: title.into(),
            front,
        }
    }

    #[test]
    fn other_windows_take_priority_over_our_own_foreground_window() {
        let mut windows = vec![
            window(1, 10, "Hisyocode", true),
            window(2, 20, "Notes", false),
            window(3, 10, "Hisyocode detached", false),
            window(4, 30, "Terminal", false),
        ];
        order_windows(&mut windows, 10);
        assert_eq!(
            windows
                .iter()
                .map(|win| (win.id, win.front))
                .collect::<Vec<_>>(),
            [(2, true), (4, false), (1, false), (3, false)]
        );
    }

    #[test]
    fn title_changes_keep_the_selected_window_and_use_its_current_title() {
        let selected = window(1, 10, "Build 1s", true);
        let mut snapshots = ["Build 2s", "Build 3s"].into_iter();
        let capture = capture_with(
            &selected,
            Mode::Text,
            || Ok(vec![window(1, 10, snapshots.next().unwrap(), true)]),
            |_| panic!("text capture must not take a screenshot"),
            |current| {
                assert_eq!(current.title, "Build 2s");
                Some(Vec::new())
            },
        )
        .unwrap();
        assert_eq!(capture.text.as_deref(), Some("Editor\nBuild 2s"));
        assert!(snapshots.next().is_none());
    }

    #[test]
    fn missing_or_replaced_window_reports_change_before_and_after_capture() {
        let selected = window(1, 10, "Notes", true);
        for replacement in [window(2, 10, "Notes", true), window(1, 20, "Notes", true)] {
            for replaced_before in [true, false] {
                let mut snapshots = [
                    if replaced_before {
                        replacement.clone()
                    } else {
                        selected.clone()
                    },
                    replacement.clone(),
                ]
                .into_iter();
                let result = capture_with(
                    &selected,
                    Mode::Text,
                    || Ok(vec![snapshots.next().unwrap()]),
                    |_| unreachable!(),
                    |_| {
                        assert!(!replaced_before);
                        Some(Vec::new())
                    },
                );
                assert_eq!(result.err(), Some(WINDOW_CHANGED));
            }
        }
    }

    #[test]
    fn empty_text_reports_failure_and_missing_text_allows_an_image() {
        let selected = Window {
            app: "1Password".into(),
            ..window(1, 10, " \n\t ", true)
        };
        for rows in [Some(Vec::new()), None] {
            let result = capture_with(
                &selected,
                Mode::Text,
                || Ok(vec![selected.clone()]),
                |_| unreachable!(),
                |_| rows,
            );
            assert_eq!(result.err(), Some(TEXT_FAILED));
        }
        let capture = capture_with(
            &selected,
            Mode::Both,
            || Ok(vec![selected.clone()]),
            |_| {
                Ok(CapturedImage {
                    file: tempfile::NamedTempFile::new().unwrap(),
                    bytes: 42,
                })
            },
            |_| None,
        )
        .unwrap();
        assert_eq!(capture.image.unwrap().bytes, 42);
        assert!(capture.text.is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn timed_out_command_is_killed_and_reaped() {
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        let child = crate::sys::cmd("sleep")
            .arg("30")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let start = Instant::now();
        let error = wait_for_output(child, Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));
        let mut status = 0;
        // A live child returns 0 and a zombie returns its PID. Neither should remain.
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn text_keeps_metadata_and_unique_static_rows_with_character_limits() {
        let window = Window {
            id: 1,
            pid: 2,
            app: "Editor".into(),
            title: "Notes\nToday".into(),
            front: true,
        };
        let row = |text: &str, protected| TextRow {
            text: text.into(),
            protected,
        };
        let mut rows = vec![
            row("visible\u{0000} words", false),
            row("visible words", false),
            row("hidden value", true),
            row("API_KEY=mykey", false),
            row("パスワード: abc", false),
        ];
        assert_eq!(
            format_text(&window, &rows),
            "Editor\nNotes Today\nvisible words"
        );
        rows.extend(('あ'..='ん').map(|ch| row(&ch.to_string().repeat(800), false)));
        assert_eq!(format_text(&window, &rows).chars().count(), MAX_TEXT);
        assert!(format_text(&window, &rows)
            .lines()
            .all(|line| line.chars().count() <= 500));
    }

    #[test]
    fn private_png_is_validated_and_unclaimed_capture_disappears() {
        let home = tempfile::tempdir().unwrap();
        let file = image_file(home.path()).unwrap();
        let path = file.path().to_owned();
        image::RgbImage::new(8, 8).save(&path).unwrap();
        let bytes = read_png(std::fs::File::open(&path).unwrap()).unwrap();
        assert!(bytes.len() > 8);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                file.as_file().metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        file.as_file().set_len(MAX_PNG + 1).unwrap();
        assert_eq!(
            read_png(std::fs::File::open(&path).unwrap()),
            Err(TOO_LARGE)
        );
        file.as_file().set_len(8).unwrap();
        assert_eq!(
            read_png(std::fs::File::open(&path).unwrap()),
            Err(CAPTURE_FAILED)
        );
        drop(file);
        assert!(!path.exists());
    }
}
