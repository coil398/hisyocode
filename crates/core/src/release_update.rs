//! GitHub の配布版を検証し、今のインストール先で入れ替える。
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const LATEST: &str = "https://api.github.com/repos/coil398/hisyocode/releases/latest";
pub const UNSUPPORTED: &str = "この OS の配布版はまだない";
const UPDATE_STAGING_PREFIX: &str = ".hisyocode-update-";
const MACOS_BUNDLE_MISSING: &str = "Hisyocode.app から起動して更新";
#[cfg(target_os = "macos")]
const MACOS_BUNDLE: &str = "Hisyocode.app";
#[cfg(target_os = "macos")]
const MACOS_UPDATE_STAGING: &str = "HISYOCODE_UPDATE_STAGING";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Windows,
    Linux,
    MacosArm,
    MacosIntel,
}

impl Platform {
    fn current() -> Option<Self> {
        Self::from_target(std::env::consts::OS, std::env::consts::ARCH)
    }

    fn from_target(os: &str, arch: &str) -> Option<Self> {
        match (os, arch) {
            ("windows", "x86_64") => Some(Self::Windows),
            ("linux", "x86_64") => Some(Self::Linux),
            ("macos", "aarch64") => Some(Self::MacosArm),
            ("macos", "x86_64") => Some(Self::MacosIntel),
            _ => None,
        }
    }

    fn asset(self) -> &'static str {
        match self {
            Self::Windows => "hisyocode-windows-x86_64.zip",
            Self::Linux => "hisyocode-linux-x86_64.tar.gz",
            Self::MacosArm => "hisyocode-macos-aarch64.zip",
            Self::MacosIntel => "hisyocode-macos-x86_64.zip",
        }
    }

    fn binaries(self) -> [&'static str; 2] {
        match self {
            Self::Windows => ["hisyocode-server.exe", "hisyocode.exe"],
            _ => ["hisyocode-server", "hisyocode"],
        }
    }

    fn is_macos(self) -> bool {
        matches!(self, Self::MacosArm | Self::MacosIntel)
    }
}

fn macos_bundle(exe: &Path) -> Option<&Path> {
    let bin = exe.parent()?;
    let contents = bin.parent()?;
    let bundle = contents.parent()?;
    (exe.is_absolute()
        && exe.file_name()? == "hisyocode"
        && bin.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()?.eq_ignore_ascii_case("app"))
    .then_some(bundle)
}

#[derive(Clone, Debug, Deserialize)]
pub struct Release {
    tag_name: String,
    pub html_url: String,
    assets: Vec<Asset>,
}

#[derive(Clone, Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

impl Release {
    pub fn version(&self) -> &str {
        self.tag_name.strip_prefix('v').unwrap_or(&self.tag_name)
    }

    fn asset_url(&self, name: &str) -> Result<&str, String> {
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .map(|asset| asset.browser_download_url.as_str())
            .ok_or_else(|| format!("配布ファイルが見つからない（{name}）"))
    }
}

fn newer(current: &str, tag: &str) -> Result<bool, String> {
    let version = tag
        .strip_prefix('v')
        .ok_or("バージョンを読めない")?;
    let parse = |value: &str| Version::parse(value).map_err(|e| e.to_string());
    Ok(parse(version)?.cmp_precedence(&parse(current)?).is_gt())
}

/// ビルド成果物のパスで判定する。アプリを起動したカレントフォルダとは独立。
pub fn development() -> bool {
    std::env::current_exe().is_ok_and(|exe| {
        if cfg!(target_os = "macos") && macos_bundle(&exe).is_some() {
            return false;
        }
        exe.ancestors()
            .any(|dir| dir.join(".git").exists() && dir.join("crates/core/Cargo.toml").is_file())
            || exe.components().any(|part| part.as_os_str() == "target")
    })
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(concat!("hisyocode/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())
}

fn get(client: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    let started = Instant::now();
    let response = client
        .get(url)
        .send()
        .map_err(|e| e.without_url().to_string())?;
    crate::dlog::kv(
        "release_update.get",
        &[
            ("host", response.url().host_str().unwrap_or_default()),
            ("status", response.status().as_str()),
            ("ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    response
        .error_for_status()
        .and_then(|r| r.bytes())
        .map(|bytes| bytes.to_vec())
        .map_err(|e| e.without_url().to_string())
}

pub fn check() -> Result<Option<Release>, String> {
    let platform = Platform::current().ok_or(UNSUPPORTED)?;
    if platform.is_macos() {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        macos_bundle(&exe).ok_or(MACOS_BUNDLE_MISSING)?;
    }
    let release: Release =
        serde_json::from_slice(&get(&client()?, LATEST)?).map_err(|e| e.to_string())?;
    let current = env!("CARGO_PKG_VERSION");
    let available = newer(current, &release.tag_name)?;
    crate::dlog::kv(
        "release_update.check",
        &[
            ("current", current),
            ("latest", release.version()),
            ("available", if available { "yes" } else { "no" }),
        ],
    );
    if available {
        release.asset_url(platform.asset())?;
        release.asset_url("SHA256SUMS.txt")?;
    }
    Ok(available.then_some(release))
}

fn verify(bytes: &[u8], sums: &str, asset: &str) -> Result<(), String> {
    let expected = sums
        .lines()
        .find_map(|line| {
            let (hash, name) = line.trim().split_once(char::is_whitespace)?;
            (name.trim_start().trim_start_matches('*') == asset).then_some(hash)
        })
        .ok_or("SHA-256 が見つからない")?;
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err("SHA-256 が一致しない".into())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Downloading,
    Verifying,
    Extracting,
    Installing,
}

pub fn install(release: &Release, mut progress: impl FnMut(Progress)) -> Result<(), String> {
    let platform = Platform::current().ok_or(UNSUPPORTED)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let client = client()?;
    let started = Instant::now();
    progress(Progress::Downloading);
    let bytes = get(&client, release.asset_url(platform.asset())?)?;
    let sums = get(&client, release.asset_url("SHA256SUMS.txt")?)?;
    let sums = std::str::from_utf8(&sums).map_err(|e| e.to_string())?;
    let result = apply(platform, &exe, bytes, sums, progress, restart);
    crate::dlog::kv(
        "release_update.install",
        &[
            ("version", release.version()),
            ("asset", platform.asset()),
            ("ms", &started.elapsed().as_millis().to_string()),
            ("result", result.as_ref().err().map_or("ok", String::as_str)),
        ],
    );
    result
}

fn apply(
    platform: Platform,
    exe: &Path,
    bytes: Vec<u8>,
    sums: &str,
    mut progress: impl FnMut(Progress),
    restart: impl FnOnce(&Path, Option<&Path>) -> io::Result<()>,
) -> Result<(), String> {
    progress(Progress::Verifying);
    verify(&bytes, sums, platform.asset())?;
    let dest = if platform.is_macos() {
        macos_bundle(exe).ok_or(MACOS_BUNDLE_MISSING)?
    } else {
        exe
    };
    let install_dir = dest.parent().ok_or("インストール先が見つからない")?;
    // 同じファイルシステム上で rename できるよう、入れ替え先の隣に展開する。
    let staged = tempfile::Builder::new()
        .prefix(UPDATE_STAGING_PREFIX)
        .tempdir_in(install_dir)
        .map_err(|e| e.to_string())?;
    progress(Progress::Extracting);
    extract(platform, bytes, staged.path()).map_err(|e| format!("展開できない（{e}）"))?;
    progress(Progress::Installing);
    #[cfg(target_os = "macos")]
    if platform.is_macos() {
        return replace_macos_bundle(platform, dest, staged, |staging| {
            restart(exe, Some(staging))
        });
    }
    let staged_path = staged.path().to_owned();
    replace(platform, exe, &staged_path, || {
        staged
            .close()
            .map_err(|e| io::Error::other(format!("展開先を削除できない（{e}）")))?;
        restart(exe, None)
    })
}

fn extract(platform: Platform, bytes: Vec<u8>, dir: &Path) -> io::Result<()> {
    #[cfg(any(windows, target_os = "linux"))]
    let names = platform.binaries();
    match platform {
        #[cfg(windows)]
        Platform::Windows => futures_lite::future::block_on(async {
            let zip = async_zip::base::read::mem::ZipFileReader::new(bytes)
                .await
                .map_err(io::Error::other)?;
            for (index, entry) in zip.file().entries().iter().enumerate() {
                let path = entry.filename().as_str().map_err(io::Error::other)?;
                if let Some(name) = archive_binary(Path::new(path), &names) {
                    let mut contents = Vec::new();
                    let mut reader = zip
                        .reader_with_entry(index)
                        .await
                        .map_err(io::Error::other)?;
                    reader
                        .read_to_end_checked(&mut contents)
                        .await
                        .map_err(io::Error::other)?;
                    let mut file = fs::File::create_new(dir.join(name))?;
                    io::Write::write_all(&mut file, &contents)?;
                }
            }
            Ok(())
        }),
        #[cfg(target_os = "linux")]
        Platform::Linux => {
            use async_std::prelude::*;
            use std::io::Read as _;
            use std::os::unix::fs::PermissionsExt;
            let mut tar = Vec::new();
            flate2::read::GzDecoder::new(&bytes[..]).read_to_end(&mut tar)?;
            async_std::task::block_on(async {
                let mut entries =
                    zed_async_tar::Archive::new(async_std::io::Cursor::new(tar)).entries()?;
                while let Some(entry) = entries.next().await {
                    let mut entry = entry?;
                    if !entry.header().entry_type().is_file() {
                        continue;
                    }
                    if let Some(name) = archive_binary(Path::new(entry.path()?.as_os_str()), &names)
                    {
                        let path = dir.join(name);
                        let mut file = async_std::fs::OpenOptions::new()
                            .create_new(true)
                            .write(true)
                            .open(&path)
                            .await?;
                        async_std::io::copy(&mut entry, &mut file).await?;
                        file.flush().await?;
                        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
                    }
                }
                Ok(())
            })
        }
        #[cfg(target_os = "macos")]
        Platform::MacosArm | Platform::MacosIntel => {
            let archive = dir.join("release.zip");
            fs::write(&archive, bytes)?;
            let output = crate::sys::cmd("/usr/bin/ditto")
                .args(["-x", "-k"])
                .arg(&archive)
                .arg(dir)
                .output()?;
            if !output.status.success() {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&output.stderr).trim(),
                ));
            }
            fs::remove_file(archive)
        }
        _ => Err(io::Error::other(UNSUPPORTED)),
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn archive_binary(path: &Path, names: &[&'static str; 2]) -> Option<&'static str> {
    let mut components = path
        .components()
        .filter(|part| *part != std::path::Component::CurDir);
    let std::path::Component::Normal(name) = components.next()? else {
        return None;
    };
    if components.next().is_some() {
        return None;
    }
    names.iter().copied().find(|expected| name == *expected)
}

fn backup_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".old");
    name.into()
}

fn replace(
    platform: Platform,
    exe: &Path,
    staged: &Path,
    restart: impl FnOnce() -> io::Result<()>,
) -> Result<(), String> {
    let [server, app] = platform.binaries();
    let dir = exe.parent().ok_or("インストール先が見つからない")?;
    let files = [
        (staged.join(server), dir.join(server)),
        (staged.join(app), exe.to_path_buf()),
    ];
    // 配布物を両方確認してから現在のファイルを動かす。
    for (source, dest) in &files {
        if !source.is_file() || source.metadata().is_ok_and(|meta| meta.len() == 0) {
            return Err(format!(
                "配布ファイルが見つからない（{}）",
                source.display()
            ));
        }
        let backup = backup_path(dest);
        if backup.exists() && fs::remove_file(&backup).is_err() {
            return Err(format!(
                "前の更新のバックアップを確認（{}）",
                dest.display()
            ));
        }
    }
    let mut backups = Vec::new();
    let result = (|| {
        for (source, dest) in &files {
            let backup = backup_path(dest);
            if dest.try_exists()? {
                if platform == Platform::Windows {
                    fs::rename(dest, &backup)?;
                } else {
                    fs::hard_link(dest, &backup)?;
                }
                backups.push((dest, Some(backup), false));
            } else {
                backups.push((dest, None, false));
            }
            fs::rename(source, dest)?;
            if let Some((_, _, replaced)) = backups.last_mut() {
                *replaced = true;
            }
        }
        restart()
    })();
    if let Err(error) = result {
        let mut failures = Vec::new();
        for (dest, backup, replaced) in backups.into_iter().rev() {
            let result = if let Some(backup) = backup {
                if platform == Platform::Linux && !replaced {
                    fs::remove_file(backup)
                } else {
                    fs::rename(backup, dest)
                }
            } else if replaced {
                fs::remove_file(dest)
            } else {
                Ok(())
            };
            if let Err(restore) = result {
                failures.push(format!("{}: {restore}", dest.display()));
            }
        }
        if !failures.is_empty() {
            return Err(format!(
                "更新に失敗（{error}）。復元できないファイル {}",
                failures.join(", ")
            ));
        }
        return Err(format!("更新に失敗（{error}）"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn replace_macos_bundle(
    platform: Platform,
    dest: &Path,
    staged: tempfile::TempDir,
    restart: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let source = staged.path().join(MACOS_BUNDLE);
    let contents = source.join("Contents");
    if !contents.join("Info.plist").is_file() {
        return Err("配布ファイルに Info.plist がない".into());
    }
    for binary in platform.binaries() {
        let path = contents.join("MacOS").join(binary);
        if !path.metadata().is_ok_and(|meta| {
            meta.is_file() && meta.len() > 0 && meta.permissions().mode() & 0o111 != 0
        }) {
            return Err(format!("配布ファイルを実行できない（{binary}）"));
        }
    }
    swap_macos_bundles(&source, dest).map_err(|e| format!("アプリを入れ替えられない（{e}）"))?;
    crate::dlog::kv(
        "release_update.restart",
        &[("bundle", &dest.to_string_lossy())],
    );
    // 入れ替え前の .app は、新しいプロセスが起動するまで展開先に残す。
    if let Err(error) = restart(staged.path()) {
        if let Err(restore) = swap_macos_bundles(&source, dest) {
            let backup = staged.keep().join(MACOS_BUNDLE);
            return Err(format!(
                "再起動に失敗（{error}）。復元できない（{restore}）。バックアップ {}",
                backup.display()
            ));
        }
        return Err(format!("再起動に失敗（{error}）"));
    }
    staged.keep();
    Ok(())
}

#[cfg(target_os = "macos")]
fn swap_macos_bundles(source: &Path, dest: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let source = CString::new(source.as_os_str().as_bytes())?;
    let dest = CString::new(dest.as_os_str().as_bytes())?;
    // 両方の C 文字列は呼び出し中有効。RENAME_SWAP は 2 つのパスを一度に交換する。
    if unsafe { libc::renamex_np(source.as_ptr(), dest.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn restart(exe: &Path, _staging: Option<&Path>) -> io::Result<()> {
    let mut cmd = crate::sys::cmd(exe);
    cmd.args(std::env::args_os().skip(1));
    #[cfg(target_os = "macos")]
    if let Some(name) = _staging.and_then(Path::file_name) {
        cmd.env(MACOS_UPDATE_STAGING, name);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec())
    }
    #[cfg(windows)]
    {
        cmd.env("HISYOCODE_UPDATE_PARENT", std::process::id().to_string())
            .spawn()?;
        std::process::exit(0);
    }
}

#[cfg(windows)]
fn wait_for_previous_app() {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };
    let Ok(pid) = std::env::var("HISYOCODE_UPDATE_PARENT")
        .unwrap_or_default()
        .parse()
    else {
        return;
    };
    // 新しいプロセスが先に起動したときも、古い exe が解放されてから掃除する。
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            WaitForSingleObject(handle, 5_000);
            CloseHandle(handle);
        }
    }
}

/// 更新で exe のアイコンが変わっても、タスクバーとスタートメニューのショートカットは
/// 古い絵を覚えているので、Explorer に読み直させる。
#[cfg(windows)]
fn refresh_shell_icons() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNE_UPDATEITEM, SHCNF_IDLIST, SHCNF_PATHW,
    };
    let mut items: Vec<std::path::PathBuf> = std::env::current_exe().into_iter().collect();
    if let Some(appdata) = std::env::var_os("APPDATA").map(std::path::PathBuf::from) {
        items.push(appdata.join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar\hisyocode.lnk"));
        items.push(appdata.join(r"Microsoft\Windows\Start Menu\Programs\hisyocode.lnk"));
    }
    for item in items.iter().filter(|item| item.exists()) {
        let wide: Vec<u16> = item.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe { SHChangeNotify(SHCNE_UPDATEITEM as i32, SHCNF_PATHW, wide.as_ptr().cast(), std::ptr::null()) };
    }
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
}

pub fn cleanup_backups() {
    #[cfg(windows)]
    if std::env::var_os("HISYOCODE_UPDATE_PARENT").is_some() {
        wait_for_previous_app();
        refresh_shell_icons();
    }
    let (Some(platform), Ok(exe)) = (Platform::current(), std::env::current_exe()) else {
        return;
    };
    #[cfg(target_os = "macos")]
    if platform.is_macos() {
        if let Some(staging) =
            std::env::var_os(MACOS_UPDATE_STAGING).and_then(|name| macos_staging_path(&exe, &name))
        {
            if let Err(error) = fs::remove_dir_all(staging) {
                if error.kind() != io::ErrorKind::NotFound {
                    crate::dlog::err("release_update.cleanup", &error.to_string());
                }
            }
        }
        return;
    }
    let Some(dir) = exe.parent() else { return };
    let [server, _] = platform.binaries();
    for dest in [dir.join(server), exe] {
        if dest.is_file() {
            let backup = backup_path(&dest);
            if let Err(error) = fs::remove_file(backup) {
                if error.kind() != io::ErrorKind::NotFound {
                    crate::dlog::err("release_update.cleanup", &error.to_string());
                }
            }
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_staging_path(exe: &Path, name: &std::ffi::OsStr) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.file_name()? != name || !name.to_str()?.starts_with(UPDATE_STAGING_PREFIX) {
        return None;
    }
    Some(macos_bundle(exe)?.parent()?.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_versions() {
        assert!(newer("0.8.45", "v0.10.0").unwrap());
        assert!(!newer("0.8.45", "v0.8.45").unwrap());
        assert!(!newer("0.8.45", "v0.8.44").unwrap());
        assert!(!newer("1.0.0", "v1.0.0-rc.1").unwrap());
        assert!(newer("0.8.45", "latest").is_err());
    }

    #[test]
    fn selects_the_platform_asset() {
        assert_eq!(Platform::Linux.asset(), "hisyocode-linux-x86_64.tar.gz");
        assert_eq!(Platform::Windows.asset(), "hisyocode-windows-x86_64.zip");
        assert_eq!(
            Platform::from_target("macos", "aarch64").map(Platform::asset),
            Some("hisyocode-macos-aarch64.zip")
        );
        assert_eq!(
            Platform::from_target("macos", "x86_64").map(Platform::asset),
            Some("hisyocode-macos-x86_64.zip")
        );
        assert_eq!(Platform::from_target("macos", "x86"), None);
    }

    #[test]
    fn macos_uses_the_running_bundle_and_its_sibling_staging_dir() {
        let install = tempfile::tempdir().unwrap();
        let bundle = install.path().join("My Hisyocode.app");
        let exe = bundle.join("Contents/MacOS/hisyocode");
        assert_eq!(macos_bundle(&exe), Some(bundle.as_path()));
        for path in [
            "target/debug/hisyocode",
            "Hisyocode.app/Contents/MacOS/hisyocode-server",
            "Hisyocode/Contents/MacOS/hisyocode",
        ] {
            assert_eq!(macos_bundle(&install.path().join(path)), None, "{path}");
        }
        assert_eq!(
            macos_bundle(Path::new("Hisyocode.app/Contents/MacOS/hisyocode")),
            None
        );
        let name = ".hisyocode-update-abc";
        assert_eq!(
            macos_staging_path(&exe, name.as_ref()),
            Some(bundle.with_file_name(name))
        );
        for name in ["../.hisyocode-update-abc", "data"] {
            assert_eq!(macos_staging_path(&exe, name.as_ref()), None);
        }
        assert_eq!(
            macos_staging_path(&exe, install.path().join(name).as_os_str()),
            None
        );
    }

    #[test]
    fn verifies_sha256_for_the_selected_asset() {
        let sums = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  pkg.zip\n";
        assert!(verify(b"abc", sums, "pkg.zip").is_ok());
        assert!(verify(b"bad", sums, "pkg.zip").is_err());
        assert!(verify(b"abc", sums, "other.zip").is_err());
    }

    fn replacement(platform: Platform) {
        let install = tempfile::tempdir().unwrap();
        let staged = tempfile::tempdir_in(install.path()).unwrap();
        let [server, app] = platform.binaries();
        let exe = install.path().join(app);
        for name in [server, app] {
            fs::write(install.path().join(name), b"old executable").unwrap();
            fs::write(staged.path().join(name), b"new executable").unwrap();
        }
        let replace_then_fail = || {
            for name in [server, app] {
                let dest = install.path().join(name);
                assert_eq!(fs::read(&dest).unwrap(), b"new executable");
                assert_eq!(fs::read(backup_path(&dest)).unwrap(), b"old executable");
            }
            Err(io::Error::other("restart failed"))
        };
        assert!(replace(platform, &exe, staged.path(), replace_then_fail).is_err());
        for name in [server, app] {
            let dest = install.path().join(name);
            assert_eq!(fs::read(&dest).unwrap(), b"old executable");
            assert!(!backup_path(&dest).exists());
            fs::write(staged.path().join(name), b"new executable").unwrap();
        }
        replace(platform, &exe, staged.path(), || Ok(())).unwrap();
        for name in [server, app] {
            assert_eq!(
                fs::read(install.path().join(name)).unwrap(),
                b"new executable"
            );
        }
    }

    #[test]
    fn windows_rename_and_rollback() {
        replacement(Platform::Windows);
    }

    #[test]
    fn linux_replace_and_rollback() {
        replacement(Platform::Linux);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_installs_a_local_fake_release() {
        use std::io::Write;
        let fixture = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let platform = Platform::Linux;
        let names = platform.binaries();
        let archive = async_std::task::block_on(async {
            let mut tar = zed_async_tar::Builder::new(Vec::new());
            for name in names {
                let contents = b"new executable";
                let mut header = zed_async_tar::Header::new_gnu();
                header.set_mode(0o755);
                header.set_size(contents.len() as u64);
                header.set_cksum();
                tar.append_data(&mut header, name, &contents[..])
                    .await
                    .unwrap();
            }
            let mut gzip =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            gzip.write_all(&tar.into_inner().await.unwrap()).unwrap();
            gzip.finish().unwrap()
        });
        let sums_path = fixture.path().join("SHA256SUMS.txt");
        let asset_path = fixture.path().join(platform.asset());
        fs::write(
            &sums_path,
            format!("{:x}  {}", Sha256::digest(&archive), platform.asset()),
        )
        .unwrap();
        fs::write(&asset_path, archive).unwrap();
        for name in names {
            fs::write(install.path().join(name), b"old executable").unwrap();
        }
        let mut stages = Vec::new();
        apply(
            platform,
            &install.path().join(names[1]),
            fs::read(asset_path).unwrap(),
            &fs::read_to_string(sums_path).unwrap(),
            |stage| stages.push(stage),
            |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            stages,
            [
                Progress::Verifying,
                Progress::Extracting,
                Progress::Installing
            ]
        );
        for name in names {
            assert_eq!(
                fs::read(install.path().join(name)).unwrap(),
                b"new executable"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_installs_a_bundle_and_restores_it_if_restart_fails() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let platform = Platform::current().unwrap();
        let packaged = fixture.path().join(MACOS_BUNDLE);
        let installed = install.path().join("My Hisyocode.app");
        for (bundle, contents) in [(&packaged, b"new"), (&installed, b"old")] {
            fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
            fs::write(bundle.join("Contents/Info.plist"), contents).unwrap();
            for binary in platform.binaries() {
                let path = bundle.join("Contents/MacOS").join(binary);
                fs::write(&path, contents).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let zip = fixture.path().join(platform.asset());
        assert!(crate::sys::cmd("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(&packaged)
            .arg(&zip)
            .status()
            .unwrap()
            .success());
        let archive = fs::read(zip).unwrap();
        let sums = format!("{:x}  {}", Sha256::digest(&archive), platform.asset());
        let exe = installed.join("Contents/MacOS/hisyocode");

        let result = apply(
            platform,
            &exe,
            archive.clone(),
            &sums,
            |_| {},
            |path, staging| {
                assert_eq!(path, exe);
                assert_eq!(fs::read(path).unwrap(), b"new");
                assert_eq!(
                    fs::read(installed.join("Contents/Info.plist")).unwrap(),
                    b"new"
                );
                let backup = staging.unwrap().join(MACOS_BUNDLE);
                assert_eq!(
                    fs::read(backup.join("Contents/Info.plist")).unwrap(),
                    b"old"
                );
                Err(io::Error::other("restart failed"))
            },
        );
        assert!(result.unwrap_err().contains("restart failed"));
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert_eq!(fs::read_dir(install.path()).unwrap().count(), 1);

        apply(
            platform,
            &exe,
            archive,
            &sums,
            |_| {},
            |path, _| {
                assert_eq!(fs::read(path).unwrap(), b"new");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
    }
}
