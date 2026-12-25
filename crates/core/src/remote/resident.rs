//! hisyocode-server をユーザー常駐にする。既定は未登録。自動では登録しない。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const SERVICE_NAME: &str = "hisyocode-server";
pub const LAUNCH_LABEL: &str = "com.hisyocode.server";
pub const DEFAULT_BIND: &str = "127.0.0.1:17475";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    SystemdUser,
    LaunchAgent,
    WslSystemd,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::SystemdUser => "systemd --user",
            Self::LaunchAgent => "launchd",
            Self::WslSystemd => "WSL systemd --user",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    pub program: PathBuf,
    pub bind: String,
    pub pairing_file: PathBuf,
}

impl Spec {
    pub fn new(program: PathBuf, bind: String, pairing_file: PathBuf) -> Self {
        Self {
            program,
            bind,
            pairing_file,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub registered: bool,
    pub applied: bool,
    pub kind: Option<Kind>,
    pub path: Option<PathBuf>,
    pub message: String,
}

impl Status {
    pub fn unregistered() -> Self {
        Self {
            registered: false,
            applied: false,
            kind: None,
            path: None,
            message: "未登録".into(),
        }
    }

    pub fn label(&self) -> String {
        if !self.registered {
            return "常駐: 未登録".into();
        }
        let state = if self.applied { "有効" } else { "停止中" };
        match self.kind {
            Some(kind) => format!("常駐: {state}（{}）", kind.label()),
            None => format!("常駐: {state}"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<Kind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    #[serde(default)]
    applied: bool,
}

pub fn detect() -> Option<Kind> {
    detect_with(current_os(), is_wsl(), systemd_available())
}

pub fn detect_with(os: Os, wsl: bool, systemd: bool) -> Option<Kind> {
    match os {
        Os::Mac => Some(Kind::LaunchAgent),
        Os::Windows => None,
        Os::Linux if wsl && systemd => Some(Kind::WslSystemd),
        Os::Linux if wsl => None,
        Os::Linux => Some(Kind::SystemdUser),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Linux,
    Mac,
    Windows,
}

pub fn current_os() -> Os {
    if cfg!(target_os = "macos") {
        Os::Mac
    } else if cfg!(windows) {
        Os::Windows
    } else {
        Os::Linux
    }
}

pub fn is_wsl() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() {
        return true;
    }
    if cfg!(windows) || cfg!(target_os = "macos") {
        return false;
    }
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.to_lowercase().contains("microsoft"))
        .unwrap_or(false)
}

pub fn systemd_available() -> bool {
    Path::new("/run/systemd/system").exists()
        || std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .map(|dir| Path::new(&dir).join("systemd/private").exists())
            .unwrap_or(false)
}

/// 実ホストへの有効化を行うか。試験では `HISYOCODE_RESIDENT_APPLY=0` にする。既定は行う。
pub fn apply_enabled() -> bool {
    match std::env::var("HISYOCODE_RESIDENT_APPLY") {
        Ok(value) => {
            let v = value.trim().to_ascii_lowercase();
            !matches!(v.as_str(), "0" | "false" | "off" | "no")
        }
        Err(_) => true,
    }
}

pub fn state_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/resident/state.json")
}

pub fn unit_path(home: &Path, kind: Kind) -> PathBuf {
    match kind {
        Kind::SystemdUser | Kind::WslSystemd => config_home(home)
            .join("systemd/user")
            .join(format!("{SERVICE_NAME}.service")),
        Kind::LaunchAgent => home.join("Library/LaunchAgents").join(format!("{LAUNCH_LABEL}.plist")),
    }
}

fn config_home(home: &Path) -> PathBuf {
    if apply_enabled() {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
            return PathBuf::from(xdg);
        }
    }
    home.join(".config")
}

fn render(kind: Kind, spec: &Spec) -> String {
    match kind {
        Kind::SystemdUser | Kind::WslSystemd => render_systemd(spec),
        Kind::LaunchAgent => render_launchd(spec),
    }
}

pub fn render_systemd(spec: &Spec) -> String {
    let exec = format!(
        "{} --bind {} --pairing-file {}",
        systemd_quote(&spec.program.display().to_string()),
        systemd_quote(&spec.bind),
        systemd_quote(&spec.pairing_file.display().to_string())
    );
    format!(
        "[Unit]\n\
         Description=hisyocode-server\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

pub const DESKTOP_LABEL: &str = "com.hisyocode.desktop-background";

pub fn render_launchd(spec: &Spec) -> String {
    render_launchd_unit(LAUNCH_LABEL, vec![
        spec.program.display().to_string(), "--bind".into(), spec.bind.clone(),
        "--pairing-file".into(), spec.pairing_file.display().to_string(),
    ])
}

pub fn desktop_installed(home: &Path) -> bool {
    desktop_unit(home).is_file()
}

#[cfg(target_os = "macos")]
fn desktop_unit(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{DESKTOP_LABEL}.plist"))
}

#[cfg(not(target_os = "macos"))]
fn desktop_unit(home: &Path) -> PathBuf {
    home.join(".hisyocode/resident/desktop-enabled")
}

#[cfg(not(target_os = "macos"))]
pub fn desktop_generation(home: &Path) -> Option<String> {
    fs::read_to_string(desktop_unit(home)).ok()
}

#[cfg(target_os = "macos")]
pub fn install_desktop(home: &Path, program: &Path) -> Result<(), String> {
    if !program.is_file() {
        return Err("バックグラウンドサーバーを起動できません".into());
    }
    let path = desktop_unit(home);
    if desktop_installed(home) {
        if apply_enabled() && crate::text::links::background_remote_at(home)?.is_none() {
            // A successful exit leaves the job loaded. Use its installed app
            // path again, without interrupting any process launchd has started.
            let service = format!("{}/{DESKTOP_LABEL}", launch_domain());
            return run("launchctl", &["kickstart", &service]);
        }
        return Ok(());
    }
    let mut args = vec![program.display().to_string(), "--desktop-background".into()];
    // launchd starts with a short system PATH; use the same provider CLI locations
    // as the desktop that enables this service.
    if let Ok(path) = std::env::var("PATH") {
        if !path.is_empty() {
            args.splice(..0, ["/usr/bin/env".into(), format!("PATH={path}")]);
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&path, render_launchd_unit(DESKTOP_LABEL, args)).map_err(|e| e.to_string())?;
    if apply_enabled() {
        if let Err(error) = launchctl_load(&path) {
            let _ = fs::remove_file(path);
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn install_desktop(home: &Path, program: &Path) -> Result<(), String> {
    if desktop_installed(home) {
        return start_desktop(home, program);
    }
    let path = desktop_unit(home);
    let dir = path.parent().unwrap();
    crate::events::ensure_dir(dir)?;
    let generation = crate::text::links::token()?;
    crate::events::save_atomic(dir, &path, generation.as_bytes())?;
    if let Err(error) = start_desktop(home, program) {
        remove_if_present(&path)?;
        return Err(error);
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn start_desktop(home: &Path, program: &Path) -> Result<(), String> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    if !apply_enabled() || crate::text::links::background_remote_at(home)?.is_some() {
        return Ok(());
    }
    let generation = desktop_generation(home).ok_or("バックグラウンド起動の設定を読めません")?;
    let unit = desktop_unit(home);
    let dir = unit.parent().unwrap();
    #[cfg(windows)]
    let program = {
        // Windows keeps a running executable mapped. The updater can replace
        // the installed server while this private copy keeps serving threads.
        for entry in fs::read_dir(dir).map_err(|error| error.to_string())?.flatten() {
            let name = entry.file_name();
            if name.to_str().is_some_and(|name| name.starts_with("desktop-server-") && name.ends_with(".exe")) {
                let _ = fs::remove_file(entry.path());
            }
        }
        let image = tempfile::Builder::new().prefix("desktop-server-").suffix(".exe")
            .tempfile_in(dir).map_err(|error| error.to_string())?.into_temp_path();
        fs::copy(program, &image).map_err(|error| error.to_string())?;
        image
    };
    #[cfg(windows)]
    let executable: &Path = program.as_ref();
    #[cfg(not(windows))]
    let executable = program;
    let log = fs::OpenOptions::new().create(true).append(true)
        .open(dir.join("desktop-server.log")).map_err(|error| error.to_string())?;
    let mut command = crate::sys::cmd(executable);
    command.arg("--desktop-background")
        .env("HOME", home)
        .env("HISYOCODE_DESKTOP_GENERATION", generation)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // setsid is async-signal-safe and detaches the child from the GUI's terminal.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            return Err(format!("バックグラウンドサーバーを起動できませんでした（{status}）"));
        }
        if crate::text::links::background_remote_at(home).ok().flatten().is_some() {
            crate::dlog::kv("desktop_background.started", &[
                ("pid", &child.id().to_string()), ("ms", &started.elapsed().as_millis().to_string()),
            ]);
            std::thread::spawn(move || {
                let result = child.wait();
                crate::dlog::kv("desktop_background.exited", &[("result", &format!("{result:?}"))]);
                #[cfg(windows)]
                drop(program);
            });
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("バックグラウンドサーバーの起動を確認できませんでした".into())
}

pub fn remove_desktop(home: &Path) -> Result<(), String> {
    let path = desktop_unit(home);
    #[cfg(target_os = "macos")]
    if desktop_installed(home) && apply_enabled() {
        launchctl_unload(&path)?;
    }
    remove_if_present(&path)?;
    crate::text::links::clear_background_remote(home)
}

fn render_launchd_unit(label: &str, args: Vec<String>) -> String {
    let args = args
        .iter()
        .map(|a| format!("    <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args}
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
</dict>
</plist>
"#,
        label = xml_escape(label),
        args = args
    )
}

fn systemd_quote(value: &str) -> String {
    if value.is_empty()
        || value.chars().any(|c| c.is_whitespace() || c == '"' || c == '\\')
    {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn load_state(home: &Path) -> State {
    let Ok(raw) = fs::read_to_string(state_path(home)) else {
        return State::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_state(home: &Path, state: &State) -> Result<(), String> {
    let path = state_path(home);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(path, serde_json::to_string_pretty(state).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

pub fn status(home: &Path) -> Status {
    let state = load_state(home);
    let Some(kind) = state.kind else {
        return Status::unregistered();
    };
    let path = state.path.unwrap_or_else(|| unit_path(home, kind));
    if !path.exists() {
        return Status::unregistered();
    }
    let mut out = Status {
        registered: true,
        applied: state.applied,
        kind: Some(kind),
        path: Some(path),
        message: String::new(),
    };
    out.message = out.label();
    out
}

/// 設定ファイルを書き、`apply_enabled` のときだけホストへ登録する。自動では呼ばない。
pub fn install(home: &Path, spec: &Spec) -> Result<Status, String> {
    let kind = detect().ok_or("この環境ではサーバーを常駐できません")?;
    install_kind(home, spec, kind)
}

pub fn install_kind(home: &Path, spec: &Spec, kind: Kind) -> Result<Status, String> {
    if spec.program.as_os_str().is_empty() {
        return Err("hisyocode-server が見つかりません".into());
    }
    if spec.bind.trim().is_empty() {
        return Err("待ち受けを入力してください".into());
    }
    let text = render(kind, spec);
    let path = unit_path(home, kind);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(&path, text).map_err(|e| e.to_string())?;
    let mut applied = false;
    if apply_enabled() {
        enable(kind, &path)?;
        applied = true;
    }
    save_state(
        home,
        &State {
            kind: Some(kind),
            path: Some(path.clone()),
            applied,
        },
    )?;
    let mut status = status(home);
    if !applied {
        status.message = format!("{}。ホストへの有効化はしていません", status.label());
    }
    Ok(status)
}

/// ホスト登録を外し、書いたファイルを消す。
pub fn remove(home: &Path) -> Result<Status, String> {
    remove_with(home, apply_enabled(), disable)
}

fn remove_with(home: &Path, apply: bool, disable: impl FnOnce(Kind, &Path) -> Result<(), String>) -> Result<Status, String> {
    let state = load_state(home);
    if let (Some(kind), Some(path)) = (state.kind, state.path) {
        if apply && state.applied && path.try_exists().map_err(|e| e.to_string())? {
            disable(kind, &path)?;
        }
        remove_if_present(&path)?;
    }
    remove_if_present(&state_path(home))?;
    Ok(Status::unregistered())
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.map_err(|e| e.to_string()),
    }
}

fn enable(kind: Kind, path: &Path) -> Result<(), String> {
    match kind {
        Kind::SystemdUser | Kind::WslSystemd => {
            run("systemctl", &["--user", "daemon-reload"])?;
            run("systemctl", &["--user", "enable", "--now", SERVICE_NAME])
        }
        Kind::LaunchAgent => launchctl_load(path),
    }
}

fn disable(kind: Kind, path: &Path) -> Result<(), String> {
    match kind {
        Kind::SystemdUser | Kind::WslSystemd => {
            run("systemctl", &["--user", "disable", "--now", SERVICE_NAME])
        }
        Kind::LaunchAgent => launchctl_unload(path),
    }
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let out = crate::sys::cmd(program)
        .args(args)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                format!("{program} がありません")
            } else {
                e.to_string()
            }
        })?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("{program} に失敗しました")
        } else {
            err
        })
    }
}

fn launch_domain() -> String {
    #[cfg(unix)]
    {
        format!("gui/{}", unsafe { libc::getuid() })
    }
    #[cfg(not(unix))]
    {
        "gui/0".into()
    }
}

fn launchctl_load(path: &Path) -> Result<(), String> {
    let domain = launch_domain();
    if run(
        "launchctl",
        &["bootstrap", &domain, &path.display().to_string()],
    )
    .is_ok()
    {
        return Ok(());
    }
    run(
        "launchctl",
        &["load", "-w", &path.display().to_string()],
    )
}

fn launchctl_unload(path: &Path) -> Result<(), String> {
    let domain = launch_domain();
    if run(
        "launchctl",
        &["bootout", &domain, &path.display().to_string()],
    )
    .is_ok()
    {
        return Ok(());
    }
    run(
        "launchctl",
        &["unload", "-w", &path.display().to_string()],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> Spec {
        Spec {
            program: PathBuf::from("/opt/hisyocode/hisyocode-server"),
            bind: DEFAULT_BIND.into(),
            pairing_file: PathBuf::from("/home/u/.hisyocode/pairing"),
        }
    }

    #[test]
    fn systemd_unit_has_exec_restart_and_user_target() {
        let text = render_systemd(&spec());
        assert!(text.contains("ExecStart=/opt/hisyocode/hisyocode-server --bind 127.0.0.1:17475 --pairing-file /home/u/.hisyocode/pairing"), "{text}");
        assert!(text.contains("Restart=on-failure"));
        assert!(text.contains("WantedBy=default.target"));
        assert!(!text.contains("multi-user.target"));
        let spaced = Spec {
            program: PathBuf::from("/opt/hisyocode tools/hisyocode-server"),
            ..spec()
        };
        let text = render_systemd(&spaced);
        assert!(text.contains("ExecStart=\"/opt/hisyocode tools/hisyocode-server\""), "{text}");
    }

    #[test]
    fn launchd_plist_has_label_args_and_keepalive() {
        let text = render_launchd(&Spec {
            program: PathBuf::from("/opt/hisyocode/hisyocode-server"),
            bind: DEFAULT_BIND.into(),
            pairing_file: PathBuf::from("/Users/u/.hisyocode/pairing"),
        });
        assert!(text.contains("<string>com.hisyocode.server</string>"));
        assert!(text.contains("<string>/opt/hisyocode/hisyocode-server</string>"));
        assert!(text.contains("<string>--bind</string>"));
        assert!(text.contains("<string>127.0.0.1:17475</string>"));
        assert!(text.contains("<string>/Users/u/.hisyocode/pairing</string>"));
        assert!(text.contains("<key>RunAtLoad</key>"));
        assert!(text.contains("<key>SuccessfulExit</key>"));
        let amp = Spec {
            program: PathBuf::from("/opt/a&b/hisyocode-server"),
            bind: DEFAULT_BIND.into(),
            pairing_file: PathBuf::from("/Users/u/.hisyocode/pairing"),
        };
        assert!(render_launchd(&amp).contains("/opt/a&amp;b/hisyocode-server"));
    }

    #[test]
    fn detect_picks_wsl_variant() {
        assert_eq!(detect_with(Os::Mac, false, false), Some(Kind::LaunchAgent));
        assert_eq!(detect_with(Os::Windows, false, false), None);
        assert_eq!(detect_with(Os::Linux, false, true), Some(Kind::SystemdUser));
        assert_eq!(detect_with(Os::Linux, true, true), Some(Kind::WslSystemd));
        assert_eq!(detect_with(Os::Linux, true, false), None);
    }

    #[test]
    fn failed_disable_preserves_registration_and_missing_unit_allows_removal() {
        let home = tempfile::tempdir().unwrap();
        let unit = home.path().join(SERVICE_NAME);
        fs::write(&unit, "unit").unwrap();
        save_state(home.path(), &State {
            kind: Some(Kind::WslSystemd), path: Some(unit.clone()), applied: true,
        }).unwrap();
        let result = remove_with(home.path(), true, |_, _| Err("bus unavailable".into()));
        assert_eq!(result.unwrap_err(), "bus unavailable");
        assert!(status(home.path()).registered);
        assert!(unit.is_file());
        fs::remove_file(&unit).unwrap();
        let result = remove_with(home.path(), true, |_, _| panic!("unit is absent"));
        assert!(!result.unwrap().registered);
        assert!(!state_path(home.path()).exists());
    }

    #[test]
    fn install_writes_files_without_applying_and_remove_clears() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().to_path_buf();
        let prev = std::env::var_os("HISYOCODE_RESIDENT_APPLY");
        unsafe { std::env::set_var("HISYOCODE_RESIDENT_APPLY", "0") };
        assert!(!apply_enabled());
        assert_eq!(status(&home).message, "未登録");
        let got = install_kind(&home, &spec(), Kind::SystemdUser).unwrap();
        assert!(got.registered);
        assert!(!got.applied);
        let path = unit_path(&home, Kind::SystemdUser);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("ExecStart=/opt/hisyocode/hisyocode-server"));
        assert!(status(&home).label().contains("停止中"));
        let cleared = remove(&home).unwrap();
        assert!(!cleared.registered);
        assert!(!path.exists());
        assert_eq!(status(&home).message, "未登録");
        match &prev {
            Some(v) => unsafe { std::env::set_var("HISYOCODE_RESIDENT_APPLY", v) },
            None => unsafe { std::env::remove_var("HISYOCODE_RESIDENT_APPLY") },
        }
        let _ = fs::remove_dir_all(&home);
    }
}
