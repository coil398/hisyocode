//! OS ごとの差(シェル・ファイルを開く・通知・音声など)をここにまとめる。

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt as _;
use std::process::Stdio;

mod banner;
mod net;
mod speech;

#[cfg(unix)]
#[cfg(test)]
use banner::run_banner_command;
#[cfg(all(unix, not(target_os = "macos")))]
pub use banner::banner;
#[cfg(target_os = "macos")]
pub use banner::banner;
#[cfg(windows)]
pub use banner::banner;
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use banner::BANNER_COMMAND;
#[cfg(target_os = "macos")]
pub(crate) use banner::BANNER_COMMAND;
#[cfg(unix)]
pub(crate) use banner::banner_with_activation;
#[cfg(windows)]
pub(crate) use banner::banner_with_activation;
pub use net::tailscale_bin;
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub use net::listen_ips;
#[cfg(target_os = "linux")]
pub use net::listen_ips;
#[cfg(target_os = "macos")]
pub use net::listen_ips;
#[cfg(windows)]
pub use net::{listen_ips, tcp_peer_owned_by};
#[cfg(windows)]
use speech::windows_speech;
#[cfg(all(unix, not(target_os = "macos")))]
pub use speech::speak;
#[cfg(target_os = "macos")]
pub use speech::{announce_to_voiceover, speak};
#[cfg(target_os = "windows")]
pub use speech::speak;
#[cfg(unix)]
pub(crate) use speech::SpeechOutput;

/// 呼び出しスレッドのシグナルマスクを空にする。
#[cfg(unix)]
pub(crate) fn clear_signal_mask() -> std::io::Result<()> {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    if unsafe { libc::sigemptyset(set.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let error = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, set.as_ptr(), std::ptr::null_mut()) };
    if error != 0 {
        return Err(std::io::Error::from_raw_os_error(error));
    }
    Ok(())
}

/// 指定時刻のローカル時刻と UTC の差（秒）。
#[cfg(unix)]
pub fn local_utc_offset(at_ms: u64) -> Option<i32> {
    let seconds = libc::time_t::try_from(at_ms / 1_000).ok()?;
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    // localtime_r は成功時に呼び出し元のバッファを初期化する。
    unsafe {
        if libc::localtime_r(&seconds, local.as_mut_ptr()).is_null() {
            return None;
        }
        i32::try_from(local.assume_init().tm_gmtoff).ok()
    }
}

/// 指定時刻のローカル時刻と UTC の差（秒）。
#[cfg(windows)]
pub fn local_utc_offset(at_ms: u64) -> Option<i32> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, GetDynamicTimeZoneInformation, SystemTimeToFileTime,
        SystemTimeToTzSpecificLocalTimeEx, DYNAMIC_TIME_ZONE_INFORMATION, TIME_ZONE_ID_INVALID,
    };
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    const TICKS_PER_SECOND: i128 = 10_000_000;
    const ZONE_TTL: Duration = Duration::from_secs(60);
    static CACHED_ZONE: Mutex<Option<(Instant, DYNAMIC_TIME_ZONE_INFORMATION)>> = Mutex::new(None);

    let ticks = at_ms.checked_mul(10_000)?.checked_add(EPOCH_TICKS)?;
    let zone = {
        let mut cached = CACHED_ZONE.lock().unwrap();
        match *cached {
            Some((at, zone)) if at.elapsed() < ZONE_TTL => zone,
            _ => {
                let mut zone = DYNAMIC_TIME_ZONE_INFORMATION::default();
                if unsafe { GetDynamicTimeZoneInformation(&mut zone) } == TIME_ZONE_ID_INVALID {
                    return None;
                }
                *cached = Some((Instant::now(), zone));
                zone
            }
        }
    };
    let utc_file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    let mut local_file = FILETIME::default();
    // ローカルの年月日時分秒を UTC として戻し、元の値との差を取る。
    unsafe {
        if FileTimeToSystemTime(&utc_file, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTimeEx(&zone, &utc, &mut local) == 0
            || SystemTimeToFileTime(&local, &mut local_file) == 0
        {
            return None;
        }
    }
    let local_ticks =
        (u64::from(local_file.dwHighDateTime) << 32) | u64::from(local_file.dwLowDateTime);
    i32::try_from((i128::from(local_ticks) - i128::from(ticks)) / TICKS_PER_SECOND).ok()
}

fn local_seconds(at_ms: u64) -> i64 {
    (at_ms / 1_000) as i64 + i64::from(local_utc_offset(at_ms).unwrap_or(0))
}

fn date_from_seconds(seconds: i64) -> String {
    // 0000-03-01 起点の400年周期で計算し、1月と2月は前年の末尾に置く。
    let days = seconds.div_euclid(86_400) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 { march_month + 3 } else { march_month - 9 };
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Parse a calendar date as days since 1970-01-01, without applying a time zone.
pub(crate) fn civil_day(date: &str) -> Option<i64> {
    let (year, rest) = date.split_at_checked(4)?;
    let (month, day) = rest.strip_prefix('-')?.split_once('-')?;
    let (year, month, day): (i64, i64, i64) = (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) { return None; }
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let march_month = if month > 2 { month - 3 } else { month + 9 };
    let days = era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100
        + (153 * march_month + 2) / 5 + day - 1 - 719_468;
    (date_from_seconds(days * 86_400) == date).then_some(days)
}

fn clock_from_seconds(seconds: i64) -> String {
    let time = seconds.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", time / 3600, time / 60 % 60, time % 60)
}

pub fn local_date(at_ms: u64) -> String {
    date_from_seconds(local_seconds(at_ms))
}

pub fn local_clock(at_ms: u64) -> String {
    clock_from_seconds(local_seconds(at_ms))
}

pub(crate) fn utc_timestamp(at_ms: u64) -> String {
    let seconds = (at_ms / 1_000) as i64;
    format!("{}T{}Z", date_from_seconds(seconds), clock_from_seconds(seconds))
}

#[test]
fn utc_timestamp_crosses_leap_day_at_midnight() {
    assert_eq!(utc_timestamp(951_868_799_999), "2000-02-29T23:59:59Z");
    assert_eq!(utc_timestamp(951_868_800_000), "2000-03-01T00:00:00Z");
}

/// 子プロセス生成は必ずこれを通す。
/// Windows の GUI サブシステム exe からコンソール系子プロセスをそのまま spawn すると
/// 毎回コンソールウィンドウが開いてしまうため CREATE_NO_WINDOW を必ず付ける。
pub fn cmd(prog: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(prog);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

#[cfg(all(test, windows))]
#[test]
fn ssh_tcp_connection_checks_the_listener_process() {
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let _accepted = listener.accept().unwrap();
    assert!(tcp_peer_owned_by(&stream, std::process::id()).unwrap());
    assert!(!tcp_peer_owned_by(&stream, 0).unwrap());
}

#[cfg(target_os = "linux")]
mod speech_dispatcher;

#[cfg(unix)]
impl SpeechOutput {
    pub(crate) fn start(text: &str, _language: &str, _cancellable: bool) -> Result<Option<Self>, &'static str> {
        #[cfg(target_os = "linux")]
        if _cancellable {
            return speech_dispatcher::Playback::start(text, _language)
                .map(|playback| Some(Self::Dispatcher(playback))).map_err(|_| "dispatcher_unavailable");
        }
        #[cfg(not(target_os = "macos"))]
        let mut command = cmd("spd-say");
        #[cfg(not(target_os = "macos"))]
        command.args(["--wait", "--language", _language, "--", text]);
        #[cfg(target_os = "macos")]
        let mut command = cmd("/usr/bin/say");
        #[cfg(target_os = "macos")]
        command.args(["--", text]);
        match command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
        {
            Ok(child) => Ok(Some(Self::Process(child))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err("spawn_failed"),
        }
    }

    pub(crate) fn finished(&mut self) -> Option<&'static str> {
        match self {
            Self::Process(child) => match child.try_wait() {
                Ok(Some(status)) => Some(if status.success() { "sent" } else { "failed" }),
                Ok(None) => None,
                Err(_) => Some("wait_failed"),
            },
            #[cfg(target_os = "linux")]
            Self::Dispatcher(playback) => playback.finished(),
        }
    }
}

#[cfg(unix)]
impl Drop for SpeechOutput {
    fn drop(&mut self) {
        match self {
            Self::Process(child) => {
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            #[cfg(target_os = "linux")]
            Self::Dispatcher(_) => {}
        }
    }
}

#[cfg(windows)]
pub(crate) use windows_speech::SpeechOutput;

/// 1970 年からのミリ秒。
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// ユーザーホーム。環境変数があればそれを使う（テストの一時 HOME を含む）。
/// 未設定なら dirs に倒す。Windows の `dirs` 6 は Known Folder だけを見ます。
pub fn home_dir() -> std::path::PathBuf {
    #[cfg(test)]
    {
        let home = env_home().expect("tests require a temporary HOME");
        assert!(crate::test_home::isolated(&home), "HOME escaped the test sandbox");
        home
    }
    #[cfg(not(test))]
    env_home().unwrap_or_else(|| dirs::home_dir().unwrap_or_default())
}

fn env_home() -> Option<std::path::PathBuf> {
    let from_home = std::env::var_os("HOME").filter(|value| !value.is_empty());
    if let Some(value) = from_home {
        return Some(std::path::PathBuf::from(value));
    }
    #[cfg(windows)]
    {
        let from_profile = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty());
        if let Some(value) = from_profile {
            return Some(std::path::PathBuf::from(value));
        }
    }
    None
}

pub(crate) fn wsl_mirrored_networking() -> bool {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .and_then(|profile| {
                std::fs::read_to_string(Path::new(&profile).join(".wslconfig")).ok()
            })
            .is_some_and(|config| wslconfig_is_mirrored(&config))
    }
    #[cfg(not(windows))]
    false
}

#[cfg(any(windows, test))]
fn wslconfig_is_mirrored(config: &str) -> bool {
    let mut wsl2 = false;
    let mut mirrored = false;
    for line in config.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
            wsl2 = section.trim().eq_ignore_ascii_case("wsl2");
        } else if wsl2 {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("networkingMode") {
                    mirrored = value.trim().eq_ignore_ascii_case("mirrored");
                }
            }
        }
    }
    mirrored
}

#[test]
fn wslconfig_reads_networking_mode_in_wsl2_only() {
    assert!(wslconfig_is_mirrored("\u{feff} [ WSL2 ]\r\n NetworkingMode = MiRrOrEd \r\n[experimental]\nnetworkingMode=nat"));
    assert!(!wslconfig_is_mirrored("[wsl2]\nnetworkingMode=nat\n[experimental]\nnetworkingMode=mirrored"));
    assert!(!wslconfig_is_mirrored("[wsl2]\n# networkingMode=mirrored"));
    assert!(!wslconfig_is_mirrored("networkingMode=mirrored"));
}

pub(crate) fn cursor_config_dirs(home: &Path) -> Vec<std::path::PathBuf> {
    let use_env = home == home_dir();
    let configured = |name| {
        use_env.then(|| std::env::var_os(name)).flatten()
            .map(std::path::PathBuf::from).filter(|path| path.is_absolute())
    };
    let base = if cfg!(windows) {
        configured("APPDATA").unwrap_or_else(|| home.join("AppData/Roaming"))
    } else if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        configured("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"))
    };
    #[cfg(not(target_os = "linux"))]
    let windows = None;
    #[cfg(target_os = "linux")]
    let windows = (use_env && std::env::var_os("WSL_DISTRO_NAME").is_some())
        .then(|| configured("APPDATA").or_else(wsl_windows_appdata))
        .flatten();
    std::iter::once(base).chain(windows).collect()
}

#[cfg(target_os = "linux")]
fn wsl_windows_appdata() -> Option<std::path::PathBuf> {
    use std::sync::OnceLock;

    static APPDATA: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    APPDATA.get_or_init(|| {
        let output = cmd("cmd.exe").args(["/d", "/u", "/c", "set", "APPDATA"]).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = crate::agent::location::decode_wsl_text(&output.stdout);
        let (_, path) = text.lines().filter_map(|line| line.split_once('='))
            .find(|(key, _)| key.eq_ignore_ascii_case("APPDATA"))?;
        let output = cmd("wslpath").args(["-u", path]).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let path = std::path::PathBuf::from(std::str::from_utf8(&output.stdout).ok()?.trim_end());
        path.is_absolute().then_some(path)
    }).clone()
}

#[cfg(unix)]
fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.is_file()
        && p.metadata()
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn executable(p: &Path) -> bool {
    p.is_file()
}

/// PATH 上に実行可能なコマンドがあるか。
pub fn has_bin(bin: &str) -> bool {
    #[cfg(windows)]
    {
        return crate::providers::provider_login::program_path(bin).is_some();
    }
    #[cfg(not(windows))]
    {
        if bin.contains('/') || bin.contains('\\') {
            return executable(Path::new(bin));
        }
        let Some(paths) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&paths).any(|d| executable(&d.join(bin)))
    }
}

#[cfg(target_os = "macos")]
pub fn login_shell() -> Command {
    let mut c = cmd("/bin/zsh");
    c.arg("-lc");
    c
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn login_shell() -> Command {
    if has_bin("bash") {
        let mut c = cmd("bash");
        c.arg("-lc");
        c
    } else {
        let mut c = cmd("sh");
        c.arg("-c");
        c
    }
}

#[cfg(target_os = "windows")]
pub fn login_shell() -> Command {
    let mut c = cmd("cmd");
    c.arg("/c");
    c
}

/// シェル経由でコマンドを実行し、stdout(両端 trim)を返す。
/// 失敗時は stderr(空なら stdout)を Err で返す。
pub fn shell(cmd: &str, cwd: Option<&Path>) -> Result<String, String> {
    let mut c = login_shell();
    c.arg(cmd);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let out = c.output().map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(stdout)
}

#[cfg(target_os = "macos")]
pub(crate) fn opener(arg: &OsStr) -> Command {
    let mut c = cmd("open");
    c.arg(arg);
    c
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn opener(arg: &OsStr) -> Command {
    if has_bin("xdg-open") {
        let mut c = cmd("xdg-open");
        c.arg(arg);
        c
    } else {
        let mut c = cmd("gio");
        c.arg("open").arg(arg);
        c
    }
}

#[cfg(unix)]
fn open_impl(arg: &OsStr) -> Result<(), String> {
    opener(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(windows)]
fn open_impl(arg: &OsStr) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NO_CONSOLE, SHELLEXECUTEINFOW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let target: Vec<u16> = arg.encode_wide().chain(Some(0)).collect();
    let mut request = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NO_CONSOLE,
        lpFile: target.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // 既定のブラウザ・ビューアへの引き渡しは Win32 に任せる。
    unsafe {
        let com = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let result = if ShellExecuteExW(&mut request) != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().to_string())
        };
        if com >= 0 {
            CoUninitialize();
        }
        result
    }
}

/// ファイルやフォルダを OS 標準のアプリで開く。
pub fn open_path(path: &Path) -> Result<(), String> {
    open_impl(path.as_os_str())
}

/// ディレクトリをファイルマネージャで開く。macOS のバンドルを起動しない。
pub fn open_directory(path: &Path) -> Result<(), String> {
    let path = path.canonicalize().map_err(|_| "フォルダがありません".to_string())?;
    if !path.is_dir() {
        return Err("フォルダではありません".into());
    }
    #[cfg(target_os = "macos")]
    {
        let status = cmd("open").args(["-a", "Finder"]).arg(&path)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .status().map_err(|_| "フォルダを開けませんでした".to_string())?;
        if !status.success() {
            return Err("フォルダを開けませんでした".into());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    open_path(&path)
}

/// URL を既定のブラウザで開く。
pub fn open_url(url: &str) -> Result<(), String> {
    open_impl(OsStr::new(url))
}

/// ファイルマネージャで対象を表示する。
pub fn reveal(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        cmd("open")
            .args(["-R", &path.to_string_lossy()])
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        match path.parent() {
            Some(parent) if path.is_file() => open_path(parent),
            _ => open_path(path),
        }
    }
}

#[cfg(target_os = "macos")]
pub fn pick_folder(prompt: &str) -> Result<Option<String>, String> {
    let script = format!(
        "try\nPOSIX path of (choose folder with prompt \"{}\")\non error\n\"\"\nend try",
        prompt.replace('"', "\\\"")
    );
    let out = cmd("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Ok(None);
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        Ok(None)
    } else {
        Ok(Some(s.trim_end_matches('/').to_string()))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn pick_folder(prompt: &str) -> Result<Option<String>, String> {
    if has_bin("zenity") {
        let out = cmd("zenity")
            .args(["--file-selection", "--directory", "--title", prompt])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Ok(None);
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok(if s.is_empty() { None } else { Some(s) });
    }
    if has_bin("kdialog") {
        let home = home_dir().to_string_lossy().into_owned();
        let out = cmd("kdialog")
            .args(["--getexistingdirectory", &home, "--title", prompt])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Ok(None);
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok(if s.is_empty() { None } else { Some(s) });
    }
    Err("フォルダ選択はこの環境では使えません".into())
}

#[cfg(target_os = "windows")]
pub fn pick_folder(prompt: &str) -> Result<Option<String>, String> {
    use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows_sys::Win32::UI::Shell::{BROWSEINFOW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, SHBrowseForFolderW, SHGetPathFromIDListEx};

    let title: Vec<_> = prompt.encode_utf16().chain([0]).collect();
    let mut name = [0; 260];
    let mut path = [0; 32768];
    let browse = BROWSEINFOW {
        lpszTitle: title.as_ptr(),
        pszDisplayName: name.as_mut_ptr(),
        ulFlags: BIF_NEWDIALOGSTYLE | BIF_RETURNONLYFSDIRS,
        ..Default::default()
    };
    // The dialog requires an STA. The title and output buffers live through the call.
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        if hr < 0 {
            return Err(format!("フォルダ選択を開けません ({hr:#x})"));
        }
        let folder = SHBrowseForFolderW(&browse);
        let result = if folder.is_null() {
            Ok(None)
        } else {
            let found = SHGetPathFromIDListEx(folder, path.as_mut_ptr(), path.len() as u32, 0);
            CoTaskMemFree(folder.cast());
            if found == 0 {
                Err("フォルダの場所を取得できません".into())
            } else {
                let len = path.iter().position(|&unit| unit == 0).unwrap_or(path.len());
                Ok(Some(String::from_utf16_lossy(&path[..len])))
            }
        };
        CoUninitialize();
        result
    }
}

#[cfg(target_os = "macos")]
fn window_bounds() -> Result<String, String> {
    let script = r#"
tell application "System Events"
  set names to {"hisyocode"}
  repeat with n in names
    if exists process n then
      tell process n
        if (count of windows) > 0 then
          set pos to position of window 1
          set sz to size of window 1
          return ((item 1 of pos) as text) & "," & ((item 2 of pos) as text) & "," & ((item 1 of sz) as text) & "," & ((item 2 of sz) as text)
        end if
      end tell
    end if
  end repeat
end tell
return ""
"#;
    let out = cmd("osascript")
        .args(["-e", script])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("窓がありません".into());
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() || !s.contains(',') {
        return Err("窓がありません".into());
    }
    Ok(s)
}

/// 前面のウィンドウ(取れなければ画面全体)の PNG を返す。
#[cfg(target_os = "macos")]
pub fn screenshot() -> Result<Vec<u8>, String> {
    let path = std::env::temp_dir().join(format!("hisyocode-shot-{}.png", std::process::id()));
    let mut cmd = cmd("screencapture");
    cmd.args(["-x", "-t", "png"]);
    if let Ok(b) = window_bounds() {
        if !b.is_empty() {
            cmd.arg("-R").arg(b);
        }
    }
    cmd.arg(&path);
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let _ = std::fs::remove_file(&path);
        return Err(if err.trim().is_empty() {
            "画面が撮れません".into()
        } else {
            err.trim().into()
        });
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&path);
    if bytes.is_empty() {
        return Err("画面を取得できませんでした".into());
    }
    Ok(bytes)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn screenshot() -> Result<Vec<u8>, String> {
    let path = std::env::temp_dir().join(format!("hisyocode-shot-{}.png", std::process::id()));
    let p = path.to_string_lossy().to_string();
    let tries: [(&str, Vec<String>); 5] = [
        ("gnome-screenshot", vec!["-f".into(), p.clone()]),
        ("spectacle", vec!["-b".into(), "-n".into(), "-o".into(), p.clone()]),
        ("scrot", vec![p.clone()]),
        ("import", vec!["-window".into(), "root".into(), p.clone()]),
        ("grim", vec![p.clone()]),
    ];
    for (bin, args) in tries {
        if !has_bin(bin) {
            continue;
        }
        let _ = std::fs::remove_file(&path);
        let ok = cmd(bin)
            .args(&args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            if let Ok(b) = std::fs::read(&path) {
                let _ = std::fs::remove_file(&path);
                if !b.is_empty() {
                    return Ok(b);
                }
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    Err("画面が撮れません".into())
}

#[cfg(target_os = "windows")]
pub fn screenshot() -> Result<Vec<u8>, String> {
    Err("画面が撮れません".into())
}

#[cfg(all(unix, test))]
#[test]
fn banner_command_distinguishes_missing_spawn_failure_and_nonzero_exit() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("notify-test");
    let path = program.to_str().unwrap();
    assert_eq!(run_banner_command(path, &[]), Err(format!("{path} が見つかりません")));
    std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
    assert!(run_banner_command(path, &[])
        .unwrap_err()
        .contains("起動できません"));
    assert_eq!(
        run_banner_command(
            "/bin/sh",
            &["-c", "printf '\\n通知サービスがない\\n詳細\\n' >&2; exit 3"],
        ),
        Err("/bin/sh で送れませんでした（終了コード 3） · 通知サービスがない".into()),
    );
    assert_eq!(
        run_banner_command("/bin/sh", &["-c", "exit 4"]),
        Err("/bin/sh で送れませんでした（終了コード 4）".into()),
    );
    assert_eq!(run_banner_command("/bin/sh", &["-c", "exit 0"]), Ok(()));
}

/// 持っている間は PC をスリープさせない。手放すか、アプリが終わると戻る。
pub struct KeepAwake(KeepAwakeInner);

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct KeepAwakeInner(std::process::Child);

#[cfg(windows)]
struct KeepAwakeInner {
    release: std::sync::mpsc::Sender<()>,
}

impl KeepAwake {
    #[cfg(target_os = "linux")]
    pub fn acquire() -> Result<Self, String> {
        let pid = std::process::id().to_string();
        // アプリが終わると tail も終わり、systemd-inhibit が手放す。
        let child = cmd("systemd-inhibit")
            .args(["--what=sleep:idle", "--who=hisyocode", "--why=AI が作業中", "--mode=block"])
            .args(["tail", "--pid", &pid, "-f", "/dev/null"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|error| format!("systemd-inhibit を起動できません: {error}"))?;
        Ok(Self(KeepAwakeInner(child)))
    }

    #[cfg(target_os = "macos")]
    pub fn acquire() -> Result<Self, String> {
        let pid = std::process::id().to_string();
        let child = cmd("caffeinate")
            .args(["-i", "-s", "-w", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("caffeinate を起動できません: {error}"))?;
        Ok(Self(KeepAwakeInner(child)))
    }

    /// 実行状態は呼んだスレッドごとに持つので、専用スレッドで保つ。
    #[cfg(windows)]
    pub fn acquire() -> Result<Self, String> {
        use windows_sys::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
        };
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (ready, started) = std::sync::mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || {
                // 引数だけを渡す Win32 呼び出し。
                let held = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) } != 0;
                let _ = ready.send(held);
                if held {
                    let _ = wait.recv();
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                }
            })
            .map_err(|error| format!("スリープ抑止のスレッドを起動できません: {error}"))?;
        match started.recv() {
            Ok(true) => Ok(Self(KeepAwakeInner { release })),
            _ => Err("スリープを抑止できません".into()),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub fn acquire() -> Result<Self, String> {
        Err("この OS ではスリープを抑止できません".into())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for KeepAwake {
    fn drop(&mut self) {
        // tail も含めてグループごと止める。
        unsafe { libc::kill(-(self.0 .0.id() as i32), libc::SIGKILL) };
        let _ = self.0 .0.kill();
        let _ = self.0 .0.wait();
    }
}

#[cfg(windows)]
impl Drop for KeepAwake {
    fn drop(&mut self) {
        let _ = self.0.release.send(());
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
struct KeepAwakeInner;

/// マシンのホスト名。取れなければ "hisyocode"。
pub fn host_name() -> String {
    let s = cmd("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if s.is_empty() {
        "hisyocode".into()
    } else {
        s.trim_end_matches(".local").into()
    }
}

#[cfg(target_os = "macos")]
pub fn computer_name() -> String {
    for args in [
        ["--get", "ComputerName"].as_slice(),
        ["--get", "LocalHostName"].as_slice(),
    ] {
        if let Ok(out) = cmd("scutil").args(args.iter()).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    host_name()
}

#[cfg(not(target_os = "macos"))]
pub fn computer_name() -> String {
    host_name()
}

/// OS のキーチェーン相当からパスワードを読む。ないOSでは None。
#[cfg(target_os = "macos")]
pub fn keychain_password(service: &str) -> Option<String> {
    let out = cmd("security")
        .args(["find-generic-password", "-s", service, "-w"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn keychain_password(service: &str) -> Option<String> {
    if !has_bin("secret-tool") {
        return None;
    }
    let out = cmd("secret-tool")
        .args(["lookup", "service", service])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

#[cfg(target_os = "windows")]
pub fn keychain_password(_service: &str) -> Option<String> {
    None
}

/// `path` があるボリュームの空き容量（バイト）。取得できなければ None。
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
        };
        (ok != 0).then_some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PidState {
    Alive,
    Dead,
    Unknown,
}

pub fn pid_state(pid: u32) -> PidState {
    if pid == 0 {
        return PidState::Dead;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return PidState::Dead;
        };
        if pid <= 0 {
            return PidState::Dead;
        }
        if unsafe { libc::kill(pid, 0) } == 0 {
            return PidState::Alive;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => PidState::Alive,
            Some(libc::ESRCH) => PidState::Dead,
            _ => PidState::Unknown,
        }
    }
    #[cfg(windows)]
    {
        let output = cmd("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output();
        match output {
            Ok(output) => parse_windows_tasklist_pid_state(pid, output.status.success(), &output.stdout),
            Err(_) => PidState::Unknown,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        PidState::Unknown
    }
}

#[cfg(any(windows, test))]
fn parse_windows_tasklist_pid_state(pid: u32, status_success: bool, stdout: &[u8]) -> PidState {
    if !status_success || stdout.is_empty() {
        PidState::Unknown
    } else if String::from_utf8_lossy(stdout).contains(&format!(",\"{pid}\"")) {
        PidState::Alive
    } else {
        PidState::Dead
    }
}

#[cfg(test)]
#[test]
fn tasklist_pid_state_distinguishes_failure_no_match_and_alive() {
    let row = b"\"hisyocode.exe\",\"123\",\"Console\",\"1\",\"22,000 K\"\r\n";
    assert_eq!(parse_windows_tasklist_pid_state(123, false, row), PidState::Unknown);
    assert_eq!(parse_windows_tasklist_pid_state(123, true, b""), PidState::Unknown);
    assert_eq!(parse_windows_tasklist_pid_state(123, true, b"INFO: No tasks match the specified criteria."), PidState::Dead);
    assert_eq!(parse_windows_tasklist_pid_state(123, true, row), PidState::Alive);
}

#[cfg(all(test, unix))]
#[test]
fn unix_pid_state_recognizes_current_process_and_invalid_pids() {
    assert_eq!(pid_state(std::process::id()), PidState::Alive);
    assert_eq!(pid_state(0), PidState::Dead);
    assert_eq!(pid_state(u32::MAX), PidState::Dead);
}

/// Mac で起動するエージェントの PATH。アプリの PATH の後ろに、端末のシェルだけで入るフォルダ
/// （mise や asdf など）を足す。シェルの起動は数秒かかるので、常駐サーバーが開始時に別スレッドで一度呼ぶ。
/// 取得中に呼ぶと、終わるまで待つ。
pub fn agent_path() -> Option<String> {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        use std::time::{Duration, Instant};
        static SHELL: std::sync::Mutex<Option<(Instant, Option<String>)>> = std::sync::Mutex::new(None);
        const RETRY_AFTER: Duration = Duration::from_secs(600);
        let mut cached = SHELL.lock().unwrap_or_else(|error| error.into_inner());
        if !cached.as_ref().is_some_and(|(at, path)| path.is_some() || at.elapsed() < RETRY_AFTER) {
            let started = Instant::now();
            let path = shell_path(&std::env::var_os("SHELL").unwrap_or_else(|| "/bin/zsh".into()));
            crate::dlog::kv("agent.shell_path", &[
                ("found", if path.is_some() { "1" } else { "0" }),
                ("ms", &started.elapsed().as_millis().to_string()),
            ]);
            *cached = Some((Instant::now(), path));
        }
        let shell = cached.as_ref()?.1.clone()?;
        Some(join_path_lists(&std::env::var("PATH").unwrap_or_default(), &shell))
    }
    #[cfg(not(all(target_os = "macos", not(test))))]
    None
}

/// ログインした対話シェルの PATH。設定ファイルが何か表示しても、目印の間だけを読む。
#[cfg(any(target_os = "macos", all(test, unix)))]
fn shell_path(shell: &std::ffi::OsStr) -> Option<String> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;

    const MARK: &str = "__HISYOCODE_PATH__";
    let mut command = cmd(shell);
    command.args(["-lic", &format!("echo {MARK}; /usr/bin/printenv PATH; echo {MARK}")])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    // 対話シェルが、起動元の端末を取り合って止まらないようにする。
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 { return Err(std::io::Error::last_os_error()) }
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut text, mut buffer) = (Vec::new(), [0; 4096]);
        while let Ok(read @ 1..) = stdout.read(&mut buffer) {
            text.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&text);
            if let Some((path, _)) = text.split_once(MARK).and_then(|(_, rest)| rest.split_once(MARK)) {
                let _ = tx.send(path.trim().to_owned());
                return;
            }
        }
    });
    let path = rx.recv_timeout(std::time::Duration::from_secs(10)).ok().filter(|path| !path.is_empty());
    // 目印を読めなかったときに、設定ファイルが起動した途中のコマンドも残さない。
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); }
    let _ = child.wait();
    path
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn join_path_lists(first: &str, second: &str) -> String {
    let mut dirs: Vec<&str> = Vec::new();
    for dir in first.split(':').chain(second.split(':')).filter(|dir| !dir.is_empty()) {
        if !dirs.contains(&dir) { dirs.push(dir); }
    }
    dirs.join(":")
}

#[cfg(all(test, unix))]
#[test]
fn shell_path_ignores_other_output_and_adds_only_new_folders() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let shell = dir.path().join("shell");
    // 設定ファイルが表示し、端末を待つ子を残すシェル。
    std::fs::write(&shell, "#!/bin/sh\necho welcome\nsleep 30 &\nexport PATH=/usr/bin:/bin:/tools/mise\n\
        eval \"$2\"\necho bye\nsleep 30\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let started = std::time::Instant::now();
    let path = shell_path(shell.as_os_str()).unwrap();
    assert_eq!(path, "/usr/bin:/bin:/tools/mise");
    assert!(started.elapsed() < std::time::Duration::from_secs(8));
    assert_eq!(join_path_lists("/bin:/opt/homebrew/bin", &path), "/bin:/opt/homebrew/bin:/usr/bin:/tools/mise");
}

/// pid が生きているか。送信プロセスの追跡スレッドがアプリ再起動で
/// 死んだとき、結果を "fired" のまま放置しないために使う。
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        if Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
        return cmd("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    // 非 Unix は pid を見ず true だった。死んだ送信は fired のまま残る。
    #[cfg(windows)]
    {
        return cmd("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!(",\"{pid}\"")))
            .unwrap_or(false);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
#[test]
fn crate_processes_use_the_shared_constructor() {
    let needle = ["Command", "::", "new("].concat();
    let constructor = format!("letmutc={needle}prog);");
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut constructors = 0;
    let mut violations = Vec::new();
    for entry in std::fs::read_dir(core.parent().unwrap()).unwrap() {
        let src = entry.unwrap().path().join("src");
        if !src.is_dir() {
            continue;
        }
        for source in crate::test_sources::production(&src) {
            let path = source.path.display();
            let compact: String = source.text.chars().filter(|ch| !ch.is_whitespace()).collect();
            // `sys::cmd` stays in `sys`, whichever of its files holds it.
            let shared = if source.path.starts_with(core.join("src/sys")) || source.path == core.join("src/sys.rs") {
                compact.matches(&constructor).count()
            } else {
                0
            };
            constructors += shared;
            if compact.matches(&needle).count() != shared {
                violations.push(format!("{path}: use sys::cmd"));
            }
            let lower = compact.to_ascii_lowercase();
            for launcher in [
                "wt.exe",
                "powershell",
                "x-terminal-emulator",
                "gnome-terminal",
                "start-process",
                "launch_terminal",
                r#""xfce4-terminal""#,
                r#""konsole""#,
                r#""alacritty""#,
                r#""xterm""#,
                r#"tellapplication\"terminal\""#,
            ] {
                if lower.contains(launcher) {
                    violations.push(format!("{path}: {launcher}"));
                }
            }
            // The program and its arguments may be set in separate statements.
            if lower.contains(r#""start""#)
                && (lower.contains(r#""cmd""#) || lower.contains(r#""cmd.exe""#)
                    || lower.contains(r#""/c","start""#))
            {
                violations.push(format!("{path}: cmd /c start"));
            }
        }
    }
    assert!(violations.is_empty(), "unsupported process launch: {}", violations.join(", "));
    assert_eq!(constructors, 1, "sys::cmd is the only place that creates a process");
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn keep_awake_releases_its_process_group_on_drop() {
    if !has_bin("systemd-inhibit") {
        return;
    }
    let awake = KeepAwake::acquire().unwrap();
    let group = awake.0 .0.id() as i32;
    drop(awake);
    // 回収済みなら、そのグループにもう誰もいない。
    assert_eq!(unsafe { libc::kill(-group, 0) }, -1);
}

/// Fill a buffer from the operating system's cryptographic random source.
#[cfg(unix)]
pub fn read_entropy(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

#[cfg(windows)]
pub fn read_entropy(buf: &mut [u8]) -> std::io::Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn SystemFunction036(random_buffer: *mut u8, random_buffer_length: u32) -> u8;
    }
    let len = u32::try_from(buf.len()).map_err(std::io::Error::other)?;
    // SAFETY: the mutable buffer is valid for len bytes.
    if unsafe { SystemFunction036(buf.as_mut_ptr(), len) } == 0 {
        return Err(std::io::Error::other("OS entropy unavailable"));
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn read_entropy(_buf: &mut [u8]) -> std::io::Result<()> {
    Err(std::io::Error::other("OS entropy unavailable"))
}
