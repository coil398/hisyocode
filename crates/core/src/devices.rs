//! iOS シミュレーターと Android エミュレーターの一覧・起動・画面取得・操作。
//! 道具が入っていない環境では一覧が空になる。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::sys::cmd;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Platform {
    Ios,
    Android,
}

impl Platform {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ios => "iOS",
            Self::Android => "Android",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub platform: Platform,
    /// iOS は UDID、Android は AVD 名。
    pub id: String,
    pub name: String,
    /// 起動中の Android エミュレーターの adb シリアル。
    pub serial: Option<String>,
    pub booted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenSize {
    pub width: u32,
    pub height: u32,
}

/// 端末の操作。座標は画面全体に対する 0.0〜1.0 の割合。
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    Tap { x: f64, y: f64 },
    Text(String),
    Home,
    Back,
}

fn executable(path: &Path) -> bool {
    path.is_file()
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_owned() }
}

/// Android SDK の置き場所候補。
fn sdk_roots(env: impl Fn(&str) -> Option<OsString>, home: Option<PathBuf>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|key| env(key))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(local) = env("LOCALAPPDATA").filter(|value| !value.is_empty()) {
        roots.push(PathBuf::from(local).join("Android").join("Sdk"));
    }
    if let Some(home) = home {
        roots.push(home.join("Library").join("Android").join("sdk"));
        roots.push(home.join("Android").join("Sdk"));
    }
    roots
}

fn sdk_tool(name: &str, subdir: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty()).map(PathBuf::from)
        .or_else(dirs::home_dir);
    let exe = exe_name(name);
    sdk_roots(|key| std::env::var_os(key), home)
        .into_iter()
        .map(|root| root.join(subdir).join(&exe))
        .find(|path| executable(path))
}

fn on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let exe = exe_name(name);
    std::env::split_paths(&paths).map(|dir| dir.join(&exe)).find(|path| executable(path))
}

fn adb() -> Option<PathBuf> {
    on_path("adb").or_else(|| sdk_tool("adb", "platform-tools"))
}

fn emulator() -> Option<PathBuf> {
    on_path("emulator").or_else(|| sdk_tool("emulator", "emulator"))
}

fn ios_available() -> bool {
    cfg!(target_os = "macos") && on_path("xcrun").is_some()
}

/// 入っている道具で扱える種類が一つでもあるか。
pub fn available() -> bool {
    ios_available() || adb().is_some() || emulator().is_some()
}

fn run(program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = cmd(program).args(args).stdin(Stdio::null()).output().map_err(|error| error.to_string())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let message = stderr.trim();
        return Err(if message.is_empty() { "コマンドが失敗しました".into() } else { message.lines().last().unwrap_or(message).to_owned() });
    }
    Ok(out.stdout)
}

pub fn parse_simctl(json: &str) -> Result<Vec<Device>, String> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|error| error.to_string())?;
    let runtimes = value.get("devices").and_then(|devices| devices.as_object()).ok_or("simctl の出力を読めません")?;
    let mut devices = Vec::new();
    for (runtime, list) in runtimes {
        if !runtime.contains("iOS") {
            continue;
        }
        for item in list.as_array().into_iter().flatten() {
            if item.get("isAvailable").and_then(|available| available.as_bool()) == Some(false) {
                continue;
            }
            let (Some(id), Some(name)) = (
                item.get("udid").and_then(|id| id.as_str()),
                item.get("name").and_then(|name| name.as_str()),
            ) else { continue };
            devices.push(Device {
                platform: Platform::Ios,
                id: id.to_owned(),
                name: name.to_owned(),
                serial: None,
                booted: item.get("state").and_then(|state| state.as_str()) == Some("Booted"),
            });
        }
    }
    Ok(devices)
}

/// `adb devices` から起動中のエミュレーターのシリアルを取る。
pub fn parse_adb_emulators(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let serial = parts.next()?;
            (serial.starts_with("emulator-") && parts.next() == Some("device")).then(|| serial.to_owned())
        })
        .collect()
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).lines().next().unwrap_or("").trim().to_owned()
}

fn android_devices() -> Result<Vec<Device>, String> {
    let adb = adb();
    let running: Vec<(String, String)> = match &adb {
        Some(adb) => {
            let text = run(adb, &["devices"]).map(|out| String::from_utf8_lossy(&out).into_owned()).unwrap_or_default();
            parse_adb_emulators(&text)
                .into_iter()
                .filter_map(|serial| {
                    let name = run(adb, &["-s", &serial, "emu", "avd", "name"]).ok().map(|out| first_line(&out))?;
                    Some((serial, name))
                })
                .collect()
        }
        None => Vec::new(),
    };
    let avds = match emulator() {
        Some(emulator) => String::from_utf8_lossy(&run(emulator, &["-list-avds"])?).lines()
            .map(str::trim).filter(|line| !line.is_empty() && !line.starts_with("INFO")).map(str::to_owned).collect(),
        None => Vec::new(),
    };
    let mut names: Vec<String> = avds;
    for (_, name) in &running {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    Ok(names
        .into_iter()
        .map(|name| {
            let serial = running.iter().find(|(_, running)| *running == name).map(|(serial, _)| serial.clone());
            Device { platform: Platform::Android, id: name.clone(), name, booted: serial.is_some(), serial }
        })
        .collect())
}

/// 使える端末の一覧。道具が無い種類は含めない。
pub fn list() -> Result<Vec<Device>, String> {
    let mut devices = Vec::new();
    let mut first_error = None;
    if ios_available() {
        match run("xcrun", &["simctl", "list", "devices", "-j"]).and_then(|out| parse_simctl(&String::from_utf8_lossy(&out))) {
            Ok(list) => devices.extend(list),
            Err(error) => first_error = Some(error),
        }
    }
    match android_devices() {
        Ok(list) => devices.extend(list),
        Err(error) => first_error = first_error.or(Some(error)),
    }
    if devices.is_empty() {
        if let Some(error) = first_error {
            return Err(error);
        }
    }
    Ok(devices)
}

pub fn boot(device: &Device) -> Result<(), String> {
    match device.platform {
        Platform::Ios => {
            if !device.booted {
                run("xcrun", &["simctl", "boot", &device.id])?;
            }
            Ok(())
        }
        Platform::Android => {
            if device.booted {
                return Ok(());
            }
            let emulator = emulator().ok_or("emulator が見つかりませんでした")?;
            cmd(emulator)
                .args(["-avd", &device.id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| error.to_string())?;
            Ok(())
        }
    }
}

pub fn png_size(bytes: &[u8]) -> Option<ScreenSize> {
    if bytes.len() < 24 || bytes[..8] != [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a] {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some(ScreenSize { width, height })
}

/// 画面の PNG。
pub fn screenshot(device: &Device) -> Result<Vec<u8>, String> {
    let bytes = match device.platform {
        Platform::Ios => {
            let path = std::env::temp_dir().join(format!("hisyocode-sim-{}-{}.png", std::process::id(), device.id));
            let path_text = path.to_string_lossy().into_owned();
            let result = run("xcrun", &["simctl", "io", &device.id, "screenshot", "--type=png", &path_text])
                .and_then(|_| std::fs::read(&path).map_err(|error| error.to_string()));
            let _ = std::fs::remove_file(&path);
            result?
        }
        Platform::Android => {
            let serial = device.serial.as_deref().ok_or("エミュレーターが起動していません")?;
            let adb = adb().ok_or("adb が見つかりませんでした")?;
            run(adb, &["-s", serial, "exec-out", "screencap", "-p"])?
        }
    };
    png_size(&bytes).ok_or("画面を読み取れませんでした")?;
    Ok(bytes)
}

/// `adb shell input text` に渡せる形にする。空白は `%s`。`%` と先頭の `#` は送れない。
pub fn android_text_arg(text: &str) -> Result<String, String> {
    let mut out = String::new();
    if text.starts_with('#') {
        return Err("この文字は送れません".into());
    }
    for ch in text.chars() {
        match ch {
            ' ' => out.push_str("%s"),
            ch if ch.is_ascii_alphanumeric() => out.push(ch),
            '.' | ',' | '_' | '-' | '@' | ':' | '/' | '=' | '+' | '?' | '#' => out.push(ch),
            _ => return Err("この文字は送れません".into()),
        }
    }
    Ok(out)
}

fn ios_points(udid: &str) -> Result<ScreenSize, String> {
    let out = run("idb", &["describe", "--udid", udid, "--json"]).map_err(|error| {
        if error.contains("No such file") || error.contains("program not found") || error.contains("not found") {
            "idb が見つかりませんでした".to_owned()
        } else {
            error
        }
    })?;
    parse_idb_points(&String::from_utf8_lossy(&out))
}

pub fn parse_idb_points(json: &str) -> Result<ScreenSize, String> {
    let value: serde_json::Value = serde_json::from_str(json).map_err(|error| error.to_string())?;
    let dims = value.get("screen_dimensions").ok_or("画面の大きさを読めません")?;
    let width = dims.get("width_points").and_then(|v| v.as_f64()).ok_or("画面の大きさを読めません")?;
    let height = dims.get("height_points").and_then(|v| v.as_f64()).ok_or("画面の大きさを読めません")?;
    Ok(ScreenSize { width: width.round() as u32, height: height.round() as u32 })
}

fn idb(args: &[&str]) -> Result<(), String> {
    if on_path("idb").is_none() {
        return Err("idb が見つかりませんでした".into());
    }
    run("idb", args).map(|_| ())
}

/// タップ・文字入力・ホーム・戻る。`screen` は直前に取った画面の大きさ。
pub fn send(device: &Device, input: &Input, screen: ScreenSize) -> Result<(), String> {
    match device.platform {
        Platform::Android => {
            let serial = device.serial.as_deref().ok_or("エミュレーターが起動していません")?;
            let adb = adb().ok_or("adb が見つかりませんでした")?;
            let mut args: Vec<String> = vec!["-s".into(), serial.into(), "shell".into(), "input".into()];
            match input {
                Input::Tap { x, y } => {
                    args.extend([
                        "tap".into(),
                        ((x.clamp(0., 1.) * f64::from(screen.width)) as u32).to_string(),
                        ((y.clamp(0., 1.) * f64::from(screen.height)) as u32).to_string(),
                    ]);
                }
                Input::Text(text) => args.extend(["text".into(), android_text_arg(text)?]),
                Input::Home => args.extend(["keyevent".into(), "3".into()]),
                Input::Back => args.extend(["keyevent".into(), "4".into()]),
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run(adb, &refs).map(|_| ())
        }
        Platform::Ios => match input {
            Input::Tap { x, y } => {
                let points = ios_points(&device.id)?;
                let px = (x.clamp(0., 1.) * f64::from(points.width)).round().to_string();
                let py = (y.clamp(0., 1.) * f64::from(points.height)).round().to_string();
                idb(&["ui", "tap", "--udid", &device.id, &px, &py])
            }
            Input::Text(text) => idb(&["ui", "text", "--udid", &device.id, text]),
            Input::Home => idb(&["ui", "button", "--udid", &device.id, "HOME"]),
            Input::Back => Err("iOS に戻るボタンはありません".into()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simctl_lists_available_ios_devices() {
        let json = r#"{"devices":{
            "com.apple.CoreSimulator.SimRuntime.iOS-17-0":[
                {"udid":"A","name":"iPhone 15","state":"Booted","isAvailable":true},
                {"udid":"B","name":"iPhone SE","state":"Shutdown","isAvailable":true},
                {"udid":"C","name":"Old","state":"Shutdown","isAvailable":false}],
            "com.apple.CoreSimulator.SimRuntime.watchOS-10-0":[
                {"udid":"W","name":"Watch","state":"Shutdown","isAvailable":true}]}}"#;
        let devices = parse_simctl(json).unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices[0].booted && devices[0].id == "A");
        assert!(!devices[1].booted);
        assert!(parse_simctl("{}").is_err());
    }

    #[test]
    fn adb_devices_keeps_only_ready_emulators() {
        let text = "List of devices attached\nemulator-5554\tdevice\nemulator-5556\toffline\nR58M\tdevice\n";
        assert_eq!(parse_adb_emulators(text), vec!["emulator-5554".to_owned()]);
    }

    #[test]
    fn android_text_escapes_spaces_and_rejects_unsendable_characters() {
        assert_eq!(android_text_arg("a b").unwrap(), "a%sb");
        assert!(android_text_arg("50%").is_err());
        assert!(android_text_arg("#tag").is_err());
        assert_eq!(android_text_arg("a#b").unwrap(), "a#b");
        assert!(android_text_arg("日本語").is_err());
        assert!(android_text_arg("a;b").is_err());
    }

    #[test]
    fn png_size_reads_the_header() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        png.extend(1080u32.to_be_bytes());
        png.extend(2400u32.to_be_bytes());
        assert_eq!(png_size(&png), Some(ScreenSize { width: 1080, height: 2400 }));
        assert_eq!(png_size(b"nope"), None);
    }

    #[test]
    fn idb_describe_gives_point_size() {
        let json = r#"{"screen_dimensions":{"width":1170,"height":2532,"density":3.0,"width_points":390,"height_points":844}}"#;
        assert_eq!(parse_idb_points(json).unwrap(), ScreenSize { width: 390, height: 844 });
    }

    #[test]
    fn sdk_roots_follow_env_then_home() {
        let roots = sdk_roots(
            |key| (key == "ANDROID_HOME").then(|| OsString::from("/sdk")),
            Some(PathBuf::from("/home/u")),
        );
        assert_eq!(roots[0], PathBuf::from("/sdk"));
        assert!(roots.contains(&PathBuf::from("/home/u/Library/Android/sdk")));
        assert!(roots.contains(&PathBuf::from("/home/u/Android/Sdk")));
    }
}
