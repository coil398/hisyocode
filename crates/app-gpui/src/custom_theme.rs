//! 独自テーマ。`~/.hisyocode/themes/<名前>.json` に保存し、VS Code のテーマも取り込む。
//! 保存前に文字・枠のコントラスト（WCAG 2.1 AA）を確かめ、足りなければ保存しない。

use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde_json::{Map, Value};

use crate::theme::{mix_u32, Theme, ThemePreset};

const MAX_THEMES: usize = 100;

/// 登録済みの独自テーマ。`ThemePreset::Custom` の番号で引く。
#[derive(Clone, Copy)]
pub struct Custom {
    pub id: &'static str,
    pub name: &'static str,
    pub dark: Option<Theme>,
    pub light: Option<Theme>,
}

/// 色の選択肢。アクセント色を差し替えた独自テーマを作る。
pub const ACCENTS: [(&str, u32); 8] = [
    ("青", 0x4F8CF7),
    ("水色", 0x2FB3D1),
    ("緑", 0x3FAE74),
    ("黄", 0xD9A92B),
    ("橙", 0xE0803A),
    ("赤", 0xE0545C),
    ("桃", 0xE060A0),
    ("紫", 0x9B73E0),
];

fn dir() -> PathBuf {
    hisyocode_core::sys::home_dir().join(".hisyocode").join("themes")
}

fn registry() -> &'static RwLock<Vec<Custom>> {
    static REGISTRY: OnceLock<RwLock<Vec<Custom>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(load_dir(&dir())))
}

pub fn get(index: u8) -> Option<Custom> {
    registry().read().ok()?.get(usize::from(index)).copied()
}

pub fn find(id: &str) -> Option<u8> {
    let list = registry().read().ok()?;
    list.iter().position(|custom| custom.id.eq_ignore_ascii_case(id)).and_then(|index| u8::try_from(index).ok())
}

pub fn all() -> Vec<ThemePreset> {
    let count = registry().read().map_or(0, |list| list.len());
    (0..count).filter_map(|index| u8::try_from(index).ok()).map(ThemePreset::Custom).collect()
}

const TOKENS: [&str; 19] = [
    "bg_rail", "bg_canvas", "bg_elevated", "fg_primary", "fg_secondary", "fg_muted", "card", "log", "line",
    "line_strong", "ring", "accent", "on_accent", "success", "warn", "danger", "info", "idle", "done",
];

fn values(theme: &Theme) -> [u32; 19] {
    [
        theme.bg[0], theme.bg[1], theme.bg[2], theme.fg[0], theme.fg[1], theme.fg[2], theme.card, theme.log,
        theme.line, theme.line_strong, theme.ring, theme.accent, theme.on_accent, theme.success, theme.warn,
        theme.danger, theme.info, theme.idle, theme.done,
    ]
}

fn theme_of(values: [u32; 19]) -> Theme {
    let [bg0, bg1, bg2, fg0, fg1, fg2, card, log, line, line_strong, ring, accent, on_accent, success, warn, danger, info, idle, done] =
        values;
    Theme {
        bg: [bg0, bg1, bg2],
        fg: [fg0, fg1, fg2],
        card,
        log,
        line,
        line_strong,
        ring,
        accent,
        on_accent,
        success,
        warn,
        danger,
        info,
        idle,
        done,
    }
}

fn to_json(theme: &Theme) -> Value {
    Value::Object(
        TOKENS
            .iter()
            .zip(values(theme))
            .map(|(name, color)| ((*name).to_owned(), Value::String(format!("#{color:06X}"))))
            .collect(),
    )
}

fn from_json(value: &Value) -> Option<Theme> {
    let map = value.as_object()?;
    let mut out = [0; 19];
    for (slot, name) in out.iter_mut().zip(TOKENS) {
        *slot = parse_color(map.get(name)?.as_str()?)?;
    }
    Some(theme_of(out))
}

/// `#RGB`・`#RRGGBB`・`#RRGGBBAA`（透明度は無視）。
fn parse_color(text: &str) -> Option<u32> {
    let hex = text.trim().strip_prefix('#')?;
    if !hex.is_ascii() {
        return None;
    }
    match hex.len() {
        3 => {
            let [r, g, b] = [0, 1, 2].map(|i| u32::from_str_radix(&hex[i..=i], 16).ok());
            let (r, g, b) = (r?, g?, b?);
            Some((r * 17) << 16 | (g * 17) << 8 | b * 17)
        }
        6 | 8 => u32::from_str_radix(&hex[..6], 16).ok(),
        _ => None,
    }
}

fn load_dir(dir: &Path) -> Vec<Custom> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    files
        .iter()
        .filter_map(|path| {
            let value: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
            let name = value.get("name")?.as_str()?;
            valid_name(name).ok()?;
            let (dark, light) = (value.get("dark").and_then(from_json), value.get("light").and_then(from_json));
            (dark.is_some() || light.is_some()).then(|| entry(name, dark, light))
        })
        .take(MAX_THEMES)
        .collect()
}

fn entry(name: &str, dark: Option<Theme>, light: Option<Theme>) -> Custom {
    // 名前は登録のたびに 1 度だけ確保する。一覧は終了まで残る。
    let name: &'static str = Box::leak(name.to_owned().into_boxed_str());
    let id: &'static str = Box::leak(format!("custom:{name}").into_boxed_str());
    Custom { id, name, dark, light }
}

fn valid_name(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 30 || name.chars().any(|c| c.is_control() || "/\\:".contains(c)) {
        return Err("テーマの名前は 30 文字までで、/ \\ : は使えません".into());
    }
    Ok(())
}

/// 名前ごとに別のファイルにする。記号を置き換えた結果が同じ名前どうしを、名前の FNV-1a で分ける。
fn file_name(name: &str) -> String {
    let name = name.to_lowercase();
    let stem: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
    format!("{stem}-{hash:016x}.json")
}

fn explain(issues: &[String]) -> String {
    match issues {
        [] => String::new(),
        [first] => first.clone(),
        [first, rest @ ..] => format!("{first}（ほか {} 件）", rest.len()),
    }
}

/// 検証して `dir` に保存する。同じ名前なら、指定したモードだけ差し替える。
fn store(dir: &Path, name: &str, light: bool, theme: Theme) -> Result<Custom, String> {
    let name = name.trim();
    valid_name(name)?;
    let issues = theme.contrast_issues();
    if !issues.is_empty() {
        return Err(format!("テーマを保存できませんでした。{}", explain(&issues)));
    }
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let path = dir.join(file_name(name));
    let existing: Option<Value> = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str(&text).ok());
    let mut file = Map::new();
    file.insert("name".into(), Value::String(name.to_owned()));
    for (key, mode_light) in [("dark", false), ("light", true)] {
        let value = if mode_light == light {
            Some(to_json(&theme))
        } else {
            existing.as_ref().and_then(|value| value.get(key)).filter(|value| from_json(value).is_some()).cloned()
        };
        if let Some(value) = value {
            file.insert(key.into(), value);
        }
    }
    let bytes = serde_json::to_vec_pretty(&Value::Object(file)).map_err(|error| error.to_string())?;
    std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
    let value: Value = serde_json::from_slice(&std::fs::read(&path).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    Ok(entry(name, value.get("dark").and_then(from_json), value.get("light").and_then(from_json)))
}

fn register(custom: Custom) -> Result<ThemePreset, String> {
    let mut list = registry().write().map_err(|_| "テーマの一覧を更新できませんでした".to_owned())?;
    let index = match list.iter().position(|existing| existing.id.eq_ignore_ascii_case(custom.id)) {
        Some(index) => {
            list[index] = custom;
            index
        }
        None if list.len() >= MAX_THEMES => return Err(format!("テーマは {MAX_THEMES} 個までです")),
        None => {
            list.push(custom);
            list.len() - 1
        }
    };
    Ok(ThemePreset::Custom(u8::try_from(index).map_err(|_| "テーマが多すぎます".to_owned())?))
}

/// 保存して一覧に加える。
pub fn save(name: &str, light: bool, theme: Theme) -> Result<ThemePreset, String> {
    register(store(&dir(), name, light, theme)?)
}

/// 色が足りるまで文字側へ寄せる。寄せても足りないときはそのまま返す。
fn nudge(color: u32, toward: u32, ok: impl Fn(u32) -> bool) -> u32 {
    (0..=100).step_by(5).map(|pct| mix_u32(toward, color, pct)).find(|candidate| ok(*candidate)).unwrap_or(color)
}

fn best_text_on(background: u32) -> u32 {
    if Theme::contrast(0x000000, background) >= Theme::contrast(0xFFFFFF, background) { 0x000000 } else { 0xFFFFFF }
}

fn surfaces(theme: &Theme) -> [u32; 5] {
    [theme.bg[0], theme.bg[1], theme.bg[2], theme.card, theme.log]
}

/// `base` のアクセント色を差し替える。面に対して足りない分は文字側へ寄せる。
fn with_accent(base: Theme, accent: u32) -> Theme {
    let surfaces = surfaces(&base);
    let accent = nudge(accent, base.fg[0], |color| {
        surfaces.iter().all(|surface| Theme::contrast(color, *surface) >= 4.5)
            && Theme::contrast(best_text_on(color), color) >= 4.5
    });
    Theme { accent, ring: accent, on_accent: best_text_on(accent), ..base }
}

/// 今のカラーセットのアクセント色だけを変えた独自テーマを、ダーク・ライト両方で作る。
pub fn create_accent(base: ThemePreset, label: &str, accent: u32) -> Result<ThemePreset, String> {
    let base_label = base.label();
    let original = ACCENTS.iter().find_map(|(accent_label, _)| base_label.strip_suffix(&format!("・{accent_label}"))).unwrap_or(base_label);
    let name = format!("{original}・{label}");
    let mut saved = None;
    for light in [false, true] {
        saved = Some(store(&dir(), &name, light, with_accent(base.theme(light), accent))?);
    }
    register(saved.ok_or_else(|| "テーマを作れませんでした".to_owned())?)
}

/// VS Code のテーマ（JSON）を取り込む。
pub fn import(path: &Path) -> Result<ThemePreset, String> {
    let text = std::fs::read_to_string(path).map_err(|_| "テーマのファイルを読めませんでした".to_owned())?;
    let fallback = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or("取り込み");
    let (name, light, theme) = parse_vscode(&text, fallback)?;
    save(&name, light, theme)
}

/// コメントと末尾のカンマを除く（VS Code のテーマは JSONC）。
fn strip_jsonc(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut in_string) = (0, false);
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            out.push(c);
            if c == '\\' && i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 1;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
            continue;
        } else if c == ',' {
            let next = chars[i + 1..].iter().find(|c| !c.is_whitespace());
            if !matches!(next, Some('}' | ']')) {
                out.push(c);
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// 面と文字は VS Code の値をそのまま使い、状態色・枠・補助文字は基準を満たすまで寄せて作る。
fn parse_vscode(text: &str, fallback_name: &str) -> Result<(String, bool, Theme), String> {
    let value: Value = serde_json::from_str(&strip_jsonc(text)).map_err(|_| "テーマのファイルを読めませんでした".to_owned())?;
    let colors = value.get("colors").and_then(Value::as_object).ok_or("VS Code のテーマではありません")?;
    let color = |keys: &[&str]| keys.iter().find_map(|key| colors.get(*key).and_then(Value::as_str).and_then(parse_color));
    let canvas = color(&["editor.background"]).ok_or("背景の色（editor.background）がありません")?;
    let fg0 = color(&["editor.foreground", "foreground"]).ok_or("文字の色（editor.foreground）がありません")?;
    let light = match value.get("type").and_then(Value::as_str) {
        Some("light" | "hc-light") => true,
        Some("dark" | "hc-black") => false,
        _ => Theme::contrast(canvas, 0xFFFFFF) < Theme::contrast(canvas, 0x000000),
    };
    let extreme = if light { 0x000000 } else { 0xFFFFFF };
    let rail = color(&["sideBar.background", "activityBar.background"]).unwrap_or_else(|| mix_u32(extreme, canvas, 4));
    let elevated = color(&["input.background", "list.hoverBackground"]).unwrap_or_else(|| mix_u32(fg0, canvas, 10));
    let card = color(&["editorWidget.background", "sideBar.background"]).unwrap_or_else(|| mix_u32(fg0, canvas, 5));
    let log = color(&["terminal.background"]).unwrap_or_else(|| mix_u32(extreme, canvas, 6));
    let planes = [rail, canvas, elevated, card, log];
    let reach = |color: u32, minimum: f64| {
        nudge(color, fg0, |candidate| planes.iter().all(|plane| Theme::contrast(candidate, *plane) >= minimum))
    };
    let fg1 = reach(color(&["descriptionForeground"]).unwrap_or_else(|| mix_u32(fg0, canvas, 78)), 4.5);
    let fg2 = reach(mix_u32(fg0, canvas, 64), 4.5);
    let accent = reach(color(&["button.background", "focusBorder", "textLink.foreground"]).unwrap_or(fg1), 4.5);
    let status = |keys: &[&str], default: u32| reach(color(keys).unwrap_or(default), 4.5);
    let theme = Theme {
        bg: [rail, canvas, elevated],
        fg: [fg0, fg1, fg2],
        card,
        log,
        line: color(&["panel.border", "editorGroup.border", "sideBar.border"]).unwrap_or_else(|| mix_u32(fg0, canvas, 14)),
        line_strong: reach(mix_u32(fg0, canvas, 45), 3.0),
        ring: accent,
        accent,
        on_accent: best_text_on(accent),
        success: status(&["terminal.ansiGreen"], 0x3FAE74),
        warn: status(&["terminal.ansiYellow"], 0xD9A92B),
        danger: status(&["errorForeground", "terminal.ansiRed"], 0xE0545C),
        info: status(&["terminal.ansiCyan", "terminal.ansiBlue"], 0x2FB3D1),
        idle: fg1,
        done: status(&["terminal.ansiBlue", "textLink.foreground"], 0x4F8CF7),
    };
    let issues = theme.contrast_issues();
    if !issues.is_empty() {
        return Err(format!("テーマを保存できませんでした。{}", explain(&issues)));
    }
    let name = value.get("name").and_then(Value::as_str).filter(|name| valid_name(name).is_ok()).unwrap_or(fallback_name);
    Ok((name.trim().to_owned(), light, theme))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DARK: &str = r##"{
        // コメント
        "name": "Night Owl",
        "type": "dark",
        "colors": {
            "editor.background": "#011627",
            "editor.foreground": "#d6deeb",
            "sideBar.background": "#010e1a",
            "button.background": "#7e57c2cc",
            "terminal.ansiGreen": "#22da6e",
        },
    }"##;

    #[test]
    fn imports_a_vscode_theme_that_meets_the_contrast_rules() {
        let (name, light, theme) = parse_vscode(DARK, "x").unwrap();
        assert_eq!(name, "Night Owl");
        assert!(!light);
        assert_eq!(theme.bg[1], 0x011627);
        assert_eq!(theme.fg[0], 0xD6DEEB);
        assert!(theme.contrast_issues().is_empty());
    }

    #[test]
    fn rejects_a_theme_whose_text_is_unreadable() {
        let text = r##"{"type":"dark","colors":{"editor.background":"#202020","editor.foreground":"#262626"}}"##;
        let error = parse_vscode(text, "x").unwrap_err();
        assert!(error.contains("コントラスト"), "{error}");
        assert!(parse_vscode("{}", "x").is_err());
    }

    #[test]
    fn accent_keeps_contrast_in_both_modes() {
        for preset in ThemePreset::ALL {
            for light in [false, true] {
                for (label, accent) in ACCENTS {
                    let theme = with_accent(preset.theme(light), accent);
                    assert!(theme.contrast_issues().is_empty(), "{} {light} {label}: {:?}", preset.id(), theme.contrast_issues());
                }
            }
        }
    }

    #[test]
    fn stores_each_mode_and_reloads_them() {
        let dir = tempfile::tempdir().unwrap();
        let dark = with_accent(ThemePreset::Default.theme(false), ACCENTS[0].1);
        let light = with_accent(ThemePreset::Default.theme(true), ACCENTS[2].1);
        store(dir.path(), "テスト", false, dark).unwrap();
        store(dir.path(), "テスト", true, light).unwrap();
        let loaded = load_dir(dir.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "テスト");
        assert_eq!(loaded[0].dark, Some(dark));
        assert_eq!(loaded[0].light, Some(light));
    }

    #[test]
    fn similar_names_use_separate_files() {
        assert_ne!(file_name("A B"), file_name("A_B"));
        assert_eq!(file_name("Abc"), file_name("abc"));
        let dir = tempfile::tempdir().unwrap();
        let theme = with_accent(ThemePreset::Default.theme(false), ACCENTS[0].1);
        store(dir.path(), "A B", false, theme).unwrap();
        store(dir.path(), "A_B", false, theme).unwrap();
        assert_eq!(load_dir(dir.path()).len(), 2);
    }

    #[test]
    fn refuses_to_store_low_contrast_and_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        let bad = Theme { fg: [0x202020, 0x202020, 0x202020], ..ThemePreset::Default.theme(false) };
        assert!(store(dir.path(), "a", false, bad).is_err());
        assert!(load_dir(dir.path()).is_empty());
        assert!(store(dir.path(), "a/b", false, ThemePreset::Default.theme(false)).is_err());
    }

    #[test]
    fn short_hex_colors_parse() {
        assert_eq!(parse_color("#fa0"), Some(0xFFAA00));
        assert_eq!(parse_color("#102030ff"), Some(0x102030));
        assert_eq!(parse_color("red"), None);
    }
}
