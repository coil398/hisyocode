use super::*;
use crate::sys::cmd;

const X11_REQUIRED: &str = "ウィンドウを添えるには X11 と xprop が必要です";
const X11_CAPTURE_FAILED: &str = "ウィンドウの画像を取得できませんでした。ImageMagick の import と画面へのアクセスを確認してください";

pub(in crate::window_capture) fn list() -> Result<Vec<Window>, &'static str> {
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

fn window_properties(id: u64, front: bool, properties: &str) -> Option<Window> {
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
    let app = strings("WM_CLASS").pop().unwrap_or_default();
    let pid = value("_NET_WM_PID")
        .and_then(|pid| pid.parse().ok())
        .unwrap_or_default();
    if title.is_empty() && app.is_empty() {
        return None;
    }
    Some(Window {
        id,
        pid,
        app,
        title,
        front,
    })
}

pub(in crate::window_capture) fn image(window: &Window, path: &Path) -> Result<(), &'static str> {
    output(
        cmd("import")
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
            .arg(path),
        X11_CAPTURE_FAILED,
    )?;
    Ok(())
}

pub(in crate::window_capture) fn text(window: &Window) -> Option<Vec<TextRow>> {
    if window.pid == 0 || window.title.is_empty() {
        return Some(Vec::new());
    }
    // Use the OS Python binding for the desktop's accessibility bus.
    text_output(cmd("/usr/bin/python3").args([
        "-c",
        include_str!("atspi.py"),
        &window.pid.to_string(),
        &window.title,
    ]))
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
            Some(Window {
                id: 32,
                pid: 948,
                app: "Browser".into(),
                title: "設計 \"メモ\"".into(),
                front: true,
            })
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
