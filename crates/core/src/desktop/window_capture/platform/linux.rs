use super::*;
use crate::sys::cmd;

const X11_REQUIRED: &str = "ウィンドウを添えるには X11 と xprop が必要です";
const X11_CAPTURE_FAILED: &str = "ウィンドウの画像を取得できませんでした。ImageMagick の import と画面へのアクセスを確認してください";

pub(in crate::desktop::window_capture) fn list() -> Result<Vec<Window>, &'static str> {
    if std::env::var_os("DISPLAY").is_none() {
        return Err(X11_REQUIRED);
    }
    let root = output(
        cmd("xprop").args([
            "-root",
            "_NET_CLIENT_LIST_STACKING",
            "_NET_CLIENT_LIST",
            "_NET_ACTIVE_WINDOW",
        ]),
        X11_REQUIRED,
    )?;
    let root = String::from_utf8_lossy(&root);
    let (ids, front) = root_windows(&root).ok_or(LIST_FAILED)?;
    let mut windows = Vec::new();
    for id in ids {
        let properties = output(
            cmd("xprop").args([
                "-id",
                &format!("0x{id:x}"),
                "-notype",
                "_NET_WM_NAME",
                "WM_NAME",
                "WM_CLASS",
                "_NET_WM_PID",
                "_NET_WM_STATE",
            ]),
            LIST_FAILED,
        );
        if let Ok(properties) = properties {
            if let Some(window) =
                window_properties(id, Some(id) == front, &String::from_utf8_lossy(&properties))
                    .map(|(window, _)| window)
            {
                windows.push(window);
            }
        }
    }
    Ok(windows)
}

fn root_windows(root: &str) -> Option<(Vec<u64>, Option<u64>)> {
    let ids = |name: &str| {
        let (_, values) = root
            .lines()
            .find(|line| line.starts_with(name))?
            .split_once('#')?;
        Some(
            values
                .split(',')
                .filter_map(|id| u64::from_str_radix(id.trim().strip_prefix("0x")?, 16).ok()),
        )
    };
    let front = ids("_NET_ACTIVE_WINDOW(").and_then(|mut ids| ids.next());
    let windows = ids("_NET_CLIENT_LIST_STACKING(").or_else(|| ids("_NET_CLIENT_LIST("))?;
    let mut windows = windows.collect::<Vec<_>>();
    windows.reverse(); // X11 stacking order starts at the bottom.
    Some((windows, front))
}

fn window_properties(id: u64, front: bool, properties: &str) -> Option<(Window, Vec<String>)> {
    let value = |name: &str| {
        properties.lines().find_map(|line| {
            let (key, value) = line.split_once(" = ")?;
            (key == name).then_some(value)
        })
    };
    if value("_NET_WM_STATE").is_some_and(|state| state.contains("_NET_WM_STATE_HIDDEN")) {
        return None;
    }
    let quoted = regex::Regex::new(r#""((?:[^"\\]|\\.)*)""#).expect("xprop string pattern");
    let strings = |name: &str| {
        quoted
            .captures_iter(value(name).unwrap_or_default())
            .map(|capture| capture[1].replace(r#"\\"#, "\\").replace(r#"\""#, "\""))
            .collect::<Vec<_>>()
    };
    let title = strings("_NET_WM_NAME")
        .into_iter()
        .next()
        .filter(|title| !title.is_empty())
        .or_else(|| strings("WM_NAME").into_iter().next())
        .unwrap_or_default();
    let class = strings("WM_CLASS");
    let app = class.iter().rev().map(|part| part.trim())
        .find(|part| !part.is_empty())
        .unwrap_or_default()
        .to_owned();
    let pid = value("_NET_WM_PID")
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_default();
    if title.is_empty() && app.is_empty() {
        return None;
    }
    Some((Window { id, pid, app, title, front }, class))
}

fn image_command(window: &Window, path: &Path) -> std::process::Command {
    let mut command = cmd("import");
    command
        .args([
            "-limit",
            "area",
            "16MP",
            "-limit",
            "disk",
            "0",
            "-window",
            &format!("0x{:x}", window.id),
            "-resize",
            "4096x4096>",
        ])
        .arg(path);
    command
}

pub(in crate::desktop::window_capture) fn image(window: &Window, path: &Path) -> Result<(), &'static str> {
    output(&mut image_command(window, path), X11_CAPTURE_FAILED)?;
    Ok(())
}

pub(in crate::desktop::window_capture) fn control_image(
    window: &Window,
    path: &Path,
    check: Check<'_>,
) -> Result<(), &'static str> {
    control_command(&mut image_command(window, path), check, X11_CAPTURE_FAILED)?;
    Ok(())
}

fn text_command(window: &Window) -> Option<std::process::Command> {
    if window.pid == 0 || window.title.is_empty() {
        return None;
    }
    // Use the OS Python binding for the desktop's accessibility bus.
    let mut command = cmd("/usr/bin/python3");
    command.args([
        "-c",
        include_str!("atspi.py"),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_order_and_front_come_from_different_properties() {
        let root = "_NET_CLIENT_LIST_STACKING(WINDOW): window id # 0x1, 0x20\n_NET_ACTIVE_WINDOW(WINDOW): window id # 0x1\n";
        assert_eq!(root_windows(root), Some((vec![32, 1], Some(1))));
        assert_eq!(
            root_windows("_NET_CLIENT_LIST(WINDOW): window id #"),
            Some((vec![], None))
        );
        assert_eq!(
            root_windows("_NET_CLIENT_LIST:  no such atom on any window."),
            None
        );
    }

    #[test]
    fn keeps_utf8_titles_classes_and_pid_and_skips_hidden_windows() {
        let properties = r#"_NET_WM_NAME = "設計 \"メモ\""
WM_NAME = "fallback"
WM_CLASS = "browser", "Browser"
_NET_WM_PID = 948"#;
        assert_eq!(
            window_properties(32, true, properties),
            Some((
                Window {
                    id: 32,
                    pid: 948,
                    app: "Browser".into(),
                    title: "設計 \"メモ\"".into(),
                    front: true,
                },
                vec!["browser".into(), "Browser".into()],
            ))
        );
        assert_eq!(
            window_properties(
                32,
                false,
                &format!("{properties}\n_NET_WM_STATE = _NET_WM_STATE_HIDDEN")
            ),
            None
        );
    }
}

pub(in crate::desktop::window_capture) fn control_windows(
    check: Check<'_>,
) -> Result<Vec<Target>, &'static str> {
    let root = control_command(
        cmd("xprop").args([
            "-root",
            "_NET_CLIENT_LIST_STACKING",
            "_NET_CLIENT_LIST",
            "_NET_ACTIVE_WINDOW",
        ]),
        check,
        app_control::UNAVAILABLE,
    )?;
    let (ids, front) = root_windows(&root).ok_or(LIST_FAILED)?;
    let mut windows = Vec::new();
    for id in ids {
        check()?;
        if let Some(target) = control_window(id, Some(id) == front, check) {
            windows.push(target);
        }
    }
    check()?;
    Ok(windows)
}

fn control_window(id: u64, front: bool, check: Check<'_>) -> Option<Target> {
    let id_arg = format!("0x{id:x}");
    let properties = control_command(
        cmd("xprop").args([
            "-id",
            &id_arg,
            "-notype",
            "_NET_WM_NAME",
            "WM_NAME",
            "WM_CLASS",
            "_NET_WM_PID",
            "_NET_WM_STATE",
        ]),
        check,
        LIST_FAILED,
    )
    .ok()?;
    let (mut window, class) = window_properties(id, front, &properties)?;
    let exe = std::fs::read_link(format!("/proc/{}/exe", window.pid)).ok()?;
    let app_id = control_app_id(exe.to_str()?, &class)?;
    if let Some(instance) = class.first().map(|part| part.trim()) {
        if !instance.is_empty() && instance.to_lowercase() != window.app.to_lowercase() {
            window.app = format!("{} ({instance})", window.app);
        }
    }
    let geometry =
        control_command(cmd("xwininfo").args(["-id", &id_arg]), check, LIST_FAILED).ok()?;
    let bounds = x11_bounds(&geometry)?;
    Some(Target::new(window, &app_id, bounds))
}

fn control_app_id(exe: &str, class: &[String]) -> Option<String> {
    // An executable alone cannot identify apps hosted by a shared runtime.
    let parts = class.iter().map(|part| part.trim().to_lowercase());
    if class.iter().all(|part| part.trim().is_empty())
        || class.iter().any(|part| part.contains('\0'))
    {
        return None;
    }
    Some(
        std::iter::once(exe.to_owned())
            .chain(parts)
            .collect::<Vec<_>>()
            .join("\0"),
    )
}

fn x11_bounds(geometry: &str) -> Option<Bounds> {
    let value = |key: &str| {
        geometry
            .lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .and_then(|value| value.trim().parse::<i32>().ok())
    };
    Some(Bounds {
        x: value("Absolute upper-left X:")?,
        y: value("Absolute upper-left Y:")?,
        width: u32::try_from(value("Width:")?).ok()?,
        height: u32::try_from(value("Height:")?).ok()?,
    })
}

pub(in crate::desktop::window_capture) fn control_target(
    window: &Window,
    check: Check<'_>,
) -> Option<Target> {
    control_window(window.id, window.front, check)
        .filter(|current| current.window().pid == window.pid)
}

pub(in crate::desktop::window_capture) fn control_act(
    target: &Target,
    action: &Action,
    check: Check<'_>,
) -> Result<(), &'static str> {
    run_x11_action(
        target.window().id,
        action,
        check,
        || Ok(verify_target(target, check)?.bounds),
        |command, check| control_command(command, check, app_control::ACTION_FAILED),
    )
}

fn run_x11_action(
    id: u64,
    action: &Action,
    check: Check<'_>,
    bounds: impl Fn() -> Result<Bounds, &'static str>,
    run: impl Fn(&mut std::process::Command, Check<'_>) -> Result<String, &'static str>,
) -> Result<(), &'static str> {
    use app_control::{Button, ACTION_FAILED, NOT_FRONT};
    use std::io::Write as _;

    let id = id.to_string();
    let xdotool = |args: &[&str]| run(cmd("xdotool").args(args), check);
    let send_input = |command: &mut std::process::Command| {
        check()?;
        // Let xdotool release pressed keys and buttons before honoring takeover.
        let result = run(command, &|| Ok(()));
        check()?;
        result
    };
    let front = || {
        for query in ["getactivewindow", "getwindowfocus"] {
            if xdotool(&[query])?.trim() != id {
                return Err(NOT_FRONT);
            }
        }
        Ok(())
    };
    let ready = |current: Bounds, expected: Option<(i32, i32)>| {
        check()?;
        let pointer = xdotool(&["getmouselocation", "--shell"])?;
        let field = |name| pointer.lines().find_map(|line| line.strip_prefix(name));
        let coordinate = |name| field(name)?.parse::<i32>().ok();
        let point = coordinate("X=").zip(coordinate("Y="));
        let inside = |(x, y): (i32, i32)| {
            let x = i64::from(x) - i64::from(current.x);
            let y = i64::from(y) - i64::from(current.y);
            (0..i64::from(current.width)).contains(&x)
                && (0..i64::from(current.height)).contains(&y)
        };
        if field("WINDOW=") != Some(id.as_str())
            || !point.is_some_and(inside)
            || expected.is_some_and(|expected| point != Some(expected))
        {
            return Err(NOT_FRONT);
        }
        front()?;
        check()
    };
    let hit = |x: u32, y: u32| {
        let point = bounds()?.point(x, y)?;
        front()?;
        xdotool(&[
            "mousemove",
            "--sync",
            "--",
            &point.0.to_string(),
            &point.1.to_string(),
        ])?;
        let current = bounds()?;
        if current.point(x, y)? != point {
            return Err(WINDOW_CHANGED);
        }
        ready(current, Some(point))
    };
    match action {
        Action::Click { x, y, button } => {
            hit(*x, *y)?;
            let args: &[&str] = match button {
                Button::Left => &["click", "1"],
                Button::Right => &["click", "3"],
                Button::Double => &["click", "--repeat", "2", "--delay", "0", "1"],
            };
            send_input(cmd("xdotool").args(args))?;
        }
        Action::Scroll { x, y, dx, dy } => {
            for (delta, positive, negative) in [(*dy, "5", "4"), (*dx, "7", "6")] {
                for _ in 0..delta.unsigned_abs() {
                    hit(*x, *y)?;
                    send_input(cmd("xdotool").args([
                        "click",
                        if delta > 0 { positive } else { negative },
                    ]))?;
                }
            }
        }
        Action::Key { key } => {
            let translated = match key.as_str() {
                "Enter" => "Return".to_owned(),
                "Backspace" => "BackSpace".to_owned(),
                "Space" => "space".to_owned(),
                "PageUp" => "Page_Up".to_owned(),
                "PageDown" => "Page_Down".to_owned(),
                key => match key.split_once('+') {
                    Some(("Ctrl", key)) => format!("ctrl+{}", key.to_lowercase()),
                    Some(_) => return Err(app_control::BAD_INPUT),
                    None => key.to_owned(),
                },
            };
            ready(bounds()?, None)?;
            send_input(cmd("xdotool").args(["key", "--delay", "0", &translated]))?;
        }
        Action::Text { text } => {
            const CHUNK_CHARS: usize = 16;
            let mut text = text.chars().peekable();
            while text.peek().is_some() {
                check()?;
                let chunk: String = text.by_ref().take(CHUNK_CHARS).collect();
                let mut input = tempfile::NamedTempFile::new().map_err(|_| ACTION_FAILED)?;
                input
                    .write_all(chunk.as_bytes())
                    .map_err(|_| ACTION_FAILED)?;
                ready(bounds()?, None)?;
                send_input(cmd("xdotool")
                    .args(["type", "--delay", "12", "--file"])
                    .arg(input.path()))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn bounds_use_client_origin_and_size() {
    let geometry = "  Absolute upper-left X:  -1200\n  Absolute upper-left Y:  30\n  Relative upper-left X:  4\n  Width: 900\n  Height: 800";
    assert_eq!(
        x11_bounds(geometry).unwrap(),
        Bounds {
            x: -1200,
            y: 30,
            width: 900,
            height: 800
        }
    );
}

#[cfg(test)]
mod control_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const BOUNDS: Bounds = Bounds {
        x: 0,
        y: 0,
        width: 100,
        height: 100,
    };

    #[test]
    fn linux_permissions_distinguish_apps_sharing_an_executable() {
        use app_control::{Controller, Driver};

        struct Desktop(Vec<Target>);
        impl Driver for Desktop {
            fn windows(&self, _: Check<'_>) -> Result<Vec<Target>, &'static str> {
                Ok(self.0.clone())
            }
            fn act(&self, _: &Target, _: &Action, _: Check<'_>) -> Result<(), &'static str> {
                Ok(())
            }
            fn observe(&self, _: &Target, _: Check<'_>) -> Result<Observation, &'static str> {
                unreachable!()
            }
        }
        let exe = "/usr/bin/python3";
        let target = |id, properties: &str| {
            let (mut window, class) = window_properties(id, true, properties).unwrap();
            window.pid = u32::MAX;
            Target::new(window, &control_app_id(exe, &class).unwrap(), BOUNDS)
        };
        let editor = target(1, r#"WM_CLASS = "editor", "Editor""#);
        let notes = target(2, r#"WM_CLASS = "notes", "Notes""#);
        assert_eq!(editor.app_id, "/usr/bin/python3\0editor\0editor");
        assert_ne!(editor.app_id, notes.app_id);
        assert!(control_app_id(exe, &[]).is_none());
        let vault = target(3, r#"WM_CLASS = "keepassxc", "Qt""#);
        assert!(vault.protected());

        let home = tempfile::tempdir().unwrap();
        let control = Controller::new(home.path(), Desktop(vec![editor.clone(), notes.clone()]));
        let action = Action::Key {
            key: "Enter".into(),
        };
        control.allow(&editor).unwrap();
        assert!(control
            .run(1, u32::MAX, Some(&action), false, &|| true)
            .is_ok());
        assert_eq!(
            control
                .run(2, u32::MAX, Some(&action), false, &|| true)
                .err(),
            Some(app_control::DENIED)
        );
    }

    #[test]
    fn x11_input_uses_xtest_and_rechecks_each_text_chunk() {
        let sent_text = RefCell::new(Vec::new());
        let focus_lost = Cell::new(false);
        let run = |command: &mut std::process::Command, _: Check<'_>| {
            let args: Vec<_> = command.get_args().collect();
            assert!(!args.iter().any(|arg| *arg == "--window"));
            let output = match args[0].to_str().unwrap() {
                "getactivewindow" => "42",
                "getwindowfocus" if focus_lost.get() && !sent_text.borrow().is_empty() => "43",
                "getwindowfocus" => "42",
                "getmouselocation" => "X=10\nY=20\nWINDOW=42\n",
                "type" => {
                    assert_eq!(&args[1..4], &["--delay", "12", "--file"]);
                    sent_text
                        .borrow_mut()
                        .push(std::fs::read_to_string(args[4]).unwrap());
                    ""
                }
                _ => "",
            };
            Ok(output.into())
        };
        let bounds = || Ok(BOUNDS);
        for action in [
            Action::Click {
                x: 10,
                y: 20,
                button: app_control::Button::Double,
            },
            Action::Scroll {
                x: 10,
                y: 20,
                dx: -1,
                dy: 1,
            },
            Action::Key {
                key: "Enter".into(),
            },
        ] {
            run_x11_action(42, &action, &|| Ok(()), bounds, run).unwrap();
        }

        let text = "界".repeat(35);
        let action = Action::Text { text: text.clone() };
        run_x11_action(42, &action, &|| Ok(()), bounds, run).unwrap();
        assert_eq!(sent_text.borrow().concat(), text);
        assert_eq!(
            sent_text
                .borrow()
                .iter()
                .map(|part| part.chars().count())
                .collect::<Vec<_>>(),
            [16, 16, 3]
        );

        for lose_focus in [false, true] {
            sent_text.borrow_mut().clear();
            focus_lost.set(lose_focus);
            let check = || {
                if !lose_focus && !sent_text.borrow().is_empty() {
                    return Err(app_control::PAUSED);
                }
                Ok(())
            };
            assert_eq!(
                run_x11_action(42, &action, &check, bounds, run),
                Err(if lose_focus {
                    app_control::NOT_FRONT
                } else {
                    app_control::PAUSED
                }),
            );
            assert_eq!(sent_text.borrow().len(), 1);
        }
    }

    #[test]
    fn x11_takeover_waits_for_input_to_finish() {
        for (action, input) in [
            (
                Action::Click {
                    x: 10,
                    y: 20,
                    button: app_control::Button::Left,
                },
                "click",
            ),
            (
                Action::Scroll {
                    x: 10,
                    y: 20,
                    dx: 0,
                    dy: 2,
                },
                "click",
            ),
            (
                Action::Key {
                    key: "Ctrl+A".into(),
                },
                "key",
            ),
            (
                Action::Text {
                    text: "界".repeat(17),
                },
                "type",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let finished = dir.path().join("finished");
            let takeover = Cell::new(false);
            let check = || {
                if takeover.get() {
                    assert!(
                        finished.is_file(),
                        "input must finish before checking takeover"
                    );
                    return Err(app_control::INTERRUPTED);
                }
                Ok(())
            };
            let run = |command: &mut std::process::Command, check: Check<'_>| {
                let subcommand = command.get_args().next().unwrap().to_str().unwrap();
                let output = match subcommand {
                    "getactivewindow" | "getwindowfocus" => "42",
                    "getmouselocation" => "X=10\nY=20\nWINDOW=42\n",
                    "mousemove" => "",
                    subcommand => {
                        assert_eq!(subcommand, input);
                        assert!(!takeover.replace(true), "only one input may be sent");
                        return control_command(
                            cmd("sh")
                                .args(["-c", "printf done > \"$1\"", "sh"])
                                .arg(&finished),
                            check,
                            app_control::ACTION_FAILED,
                        );
                    }
                };
                check()?;
                Ok(output.into())
            };

            assert_eq!(
                run_x11_action(42, &action, &check, || Ok(BOUNDS), run),
                Err(app_control::INTERRUPTED),
            );
            assert_eq!(std::fs::read_to_string(finished).unwrap(), "done");
        }
    }
}
