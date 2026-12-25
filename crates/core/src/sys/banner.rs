#[cfg(unix)]
use super::*;

#[cfg(target_os = "macos")]
pub(crate) const BANNER_COMMAND: &str = "osascript";

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) const BANNER_COMMAND: &str = "notify-send";

#[cfg(target_os = "macos")]
const CLICK_PROGRAM: &str = "alerter";

#[cfg(target_os = "macos")]
const CLICK_RESULT: &str = "@CONTENTCLICKED";

#[cfg(all(unix, not(target_os = "macos")))]
const CLICK_PROGRAM: &str = BANNER_COMMAND;

#[cfg(all(unix, not(target_os = "macos")))]
const CLICK_RESULT: &str = "default";

#[cfg(target_os = "macos")]
fn sound_for(kind: &str) -> Option<String> {
    let chosen = crate::desktop::notify::sound();
    match chosen.as_str() {
        "none" => None,
        "" => Some(
            match kind {
                "permit" | "question" => "Glass",
                "error" => "Basso",
                "whip" => "Purr",
                "update" => "Submarine",
                "done" => "Tink",
                _ => "Pop",
            }
            .into(),
        ),
        name => Some(name.into()),
    }
}

#[cfg(target_os = "macos")]
pub fn banner(kind: &str, subtitle: &str, body: &str) -> Result<(), String> {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let sound = sound_for(kind)
        .map(|name| format!(r#" sound name "{name}""#))
        .unwrap_or_default();
    let script = format!(
        r#"display notification "{}" with title "{}" subtitle "{}"{}"#,
        esc(body),
        esc("HISYOCODE"),
        esc(subtitle),
        sound
    );
    run_banner_command(BANNER_COMMAND, &["-e", &script])
}

#[cfg(all(unix, not(target_os = "macos")))]
fn banner_args(subtitle: &str, body: &str, with_action: bool) -> Vec<String> {
    let mut args = Vec::new();
    match crate::desktop::notify::sound().as_str() {
        "" => {}
        "none" => args.extend(["-h".to_owned(), "boolean:suppress-sound:true".to_owned()]),
        name => args.extend(["-h".to_owned(), format!("string:sound-name:{name}")]),
    }
    if with_action {
        args.extend(["--action=default=開く".to_owned(), "--wait".to_owned()]);
    }
    args.extend(["--".to_owned(), subtitle.to_owned(), body.to_owned()]);
    args
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn banner(_kind: &str, subtitle: &str, body: &str) -> Result<(), String> {
    let args = banner_args(subtitle, body, false);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    run_banner_command(BANNER_COMMAND, &args)
}

/// 押せる通知を出せるか。Linux は notify-send の `--action`、macOS は .app 起動なら通知センター、そうでなければ alerter が要る。
#[cfg(unix)]
fn click_supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        if !has_bin(CLICK_PROGRAM) {
            return false;
        }
        #[cfg(target_os = "macos")]
        return true;
        #[cfg(not(target_os = "macos"))]
        cmd(CLICK_PROGRAM)
            .arg("--help")
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("--action"))
    })
}

#[cfg(unix)]
fn click_args(kind: &str, subtitle: &str, body: &str) -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        let mut args = vec![
            "-title".to_owned(),
            "HISYOCODE".to_owned(),
            "-subtitle".to_owned(),
            subtitle.to_owned(),
            "-message".to_owned(),
            body.to_owned(),
            "-timeout".to_owned(),
            "60".to_owned(),
        ];
        if let Some(name) = sound_for(kind) {
            args.extend(["-sound".to_owned(), name]);
        }
        args
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = kind;
        banner_args(subtitle, body, true)
    }
}

/// 通知を押したら `activate` を呼ぶ。押せる通知を出せない環境では表示だけ。
#[cfg(unix)]
pub(crate) fn banner_with_activation(
    kind: &str,
    subtitle: &str,
    body: &str,
    activate: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if crate::desktop::mac_notify::available() {
        return crate::desktop::mac_notify::post(subtitle, body, sound_for(kind), Some(Box::new(activate)));
    }
    if !click_supported() {
        return banner(kind, subtitle, body);
    }
    run_clickable_command(CLICK_PROGRAM, &click_args(kind, subtitle, body), CLICK_RESULT, activate)
}

#[cfg(unix)]
const CLICK_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

#[cfg(unix)]
fn run_clickable_command(
    program: &str,
    args: &[String],
    click: &'static str,
    activate: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    let mut child = cmd(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => format!("{program} が見つかりません"),
            _ => format!("{program} を起動できません（{error}）"),
        })?;
    let (sent, result) = std::sync::mpsc::channel();
    let program = program.to_owned();
    std::thread::Builder::new()
        .name("os-notification".into())
        .spawn(move || {
            // 通知サーバーが通知を残し続けても、待つのは一定時間まで。
            let deadline = std::time::Instant::now() + CLICK_WAIT;
            while matches!(child.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let outcome = child
                .wait_with_output()
                .map_err(|error| format!("{program} を待てません（{error}）"))
                .and_then(|output| {
                    if !output.status.success() {
                        return Err(banner_failure(&program, &output));
                    }
                    Ok(String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|line| line.trim() == click))
                });
            if matches!(outcome, Ok(true)) {
                activate();
            }
            let _ = sent.send(outcome.map(|_| ()));
        })
        .map_err(|error| format!("通知を起動できません（{error}）"))?;
    // 出せなかったときだけ直ちに分かる。押されるまで待ち続けない。
    result.recv_timeout(std::time::Duration::from_millis(400)).unwrap_or(Ok(()))
}

#[cfg(unix)]
pub(super) fn run_banner_command(program: &str, args: &[&str]) -> Result<(), String> {
    let output = cmd(program)
        .args(args)
        .stdout(Stdio::null())
        .output()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => format!("{program} が見つかりません"),
            _ => format!("{program} を起動できません（{error}）"),
        })?;
    if output.status.success() {
        return Ok(());
    }
    Err(banner_failure(program, &output))
}

#[cfg(unix)]
fn banner_failure(program: &str, output: &std::process::Output) -> String {
    let status = output.status.code().map_or_else(
        || "中断".to_owned(),
        |code| format!("終了コード {code}"),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut reason = format!("{program} で送れませんでした（{status}）");
    if let Some(detail) = stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
        reason.push_str(" · ");
        reason.extend(detail.chars().take(100));
    }
    reason
}

#[cfg(windows)]
pub fn banner(_kind: &str, subtitle: &str, body: &str) -> Result<(), String> {
    banner_with_activation(_kind, subtitle, body, || {})
}

#[cfg(windows)]
pub(crate) fn banner_with_activation(
    _kind: &str,
    subtitle: &str,
    body: &str,
    activate: impl FnOnce() + Send + 'static,
) -> Result<(), String> {
    use windows_sys::Win32::UI::{
        Shell::{
            Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIIF_INFO, NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME,
            NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONHIDE, NIN_BALLOONTIMEOUT,
            NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, LoadIconW, SetTimer,
            IDI_APPLICATION, MSG, WM_APP, WM_TIMER, WS_POPUP,
        },
    };
    use windows_sys::w;

    fn text_wide<const N: usize>(text: &str) -> [u16; N] {
        let mut dest = [0; N];
        let mut used = 0;
        for ch in text.chars().take_while(|ch| *ch != '\0') {
            if used + ch.len_utf16() >= N {
                break;
            }
            ch.encode_utf16(&mut dest[used..]);
            used += ch.len_utf16();
        }
        dest
    }

    const CALLBACK: u32 = WM_APP + 1;
    let title = format!("HISYOCODE · {subtitle}");
    let body = body.to_owned();
    let silent = crate::desktop::notify::sound() == "none";
    // 送信結果を返し、クリックは通知スレッドで待つ。
    let (submitted, result) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new().name("os-notification".into()).spawn(move || {
        let clicked = unsafe {
            let null = std::ptr::null_mut();
            let hwnd = CreateWindowExW(
                0, w!("STATIC"), w!(""), WS_POPUP, 0, 0, 0, 0, null, null, null, std::ptr::null(),
            );
            if hwnd.is_null() {
                let error = std::io::Error::last_os_error();
                crate::dlog::err("notify.window", &error.to_string());
                let _ = submitted.send(Err(format!("通知ウィンドウを作れない（{error}）")));
                return;
            }
            let mut icon = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uFlags: NIF_ICON | NIF_MESSAGE,
                uCallbackMessage: CALLBACK,
                hIcon: LoadIconW(null, IDI_APPLICATION),
                ..Default::default()
            };
            let added = Shell_NotifyIconW(NIM_ADD, &icon) != 0;
            let mut clicked = false;
            if added {
                icon.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                Shell_NotifyIconW(NIM_SETVERSION, &icon);
                icon.uFlags = NIF_INFO;
                icon.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME
                    | if silent { NIIF_NOSOUND } else { 0 };
                icon.szInfoTitle = text_wide(&title);
                icon.szInfo = text_wide(&body);
                if SetTimer(hwnd, 1, 60_000, None) != 0 && Shell_NotifyIconW(NIM_MODIFY, &icon) != 0 {
                    let _ = submitted.send(Ok(()));
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, hwnd, 0, 0) > 0 {
                        if message.message == WM_TIMER {
                            break;
                        }
                        if message.message == CALLBACK {
                            match (message.lParam as u32) & 0xffff {
                                NIN_BALLOONUSERCLICK => {
                                    clicked = true;
                                    break;
                                }
                                NIN_BALLOONHIDE | NIN_BALLOONTIMEOUT => break,
                                _ => {}
                            }
                        }
                        DispatchMessageW(&message);
                    }
                } else {
                    crate::dlog::err("notify.show", "notification unavailable");
                    let _ = submitted.send(Err("通知を送れません".into()));
                }
                Shell_NotifyIconW(NIM_DELETE, &icon);
            } else {
                crate::dlog::err("notify.add", "notification area unavailable");
                let _ = submitted.send(Err("通知領域が使えません".into()));
            }
            DestroyWindow(hwnd);
            clicked
        };
        if clicked {
            activate();
        }
    });
    if let Err(error) = worker {
        crate::dlog::err("notify.start", &error.to_string());
        return Err(format!("通知を起動できません（{error}）"));
    }
    result.recv().map_err(|_| "通知処理が中断された".to_owned())?
}
