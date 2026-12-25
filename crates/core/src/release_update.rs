//! GitHub の配布版を検証し、今のインストール先で入れ替える。
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// OS ごとに配布物がそろわない版もあるので、最新の 1 件ではなく一覧から選ぶ。
const RELEASES: &str = "https://api.github.com/repos/coil398/hisyocode/releases?per_page=30";
#[cfg(target_os = "macos")]
pub const UNSUPPORTED: &str = "この Mac ではアプリ内で更新できません";
#[cfg(not(target_os = "macos"))]
pub const UNSUPPORTED: &str = "この環境はアプリ内で更新できません";
/// 古い配布は `.txt` 付き、新しい配布は拡張子なしで公開している。
const SUMS: [&str; 2] = ["SHA256SUMS", "SHA256SUMS.txt"];

/// 配布版を入れ替えられる OS と CPU か。macOS は .app から起動したときだけ。
/// パッケージマネージャーで入れた版は、そちらで更新する。
pub fn supported() -> bool {
    Platform::current().is_some_and(|platform| {
        !platform.is_macos()
            || running_exe().and_then(|exe| mac_bundle(&exe)).is_some()
    }) && managed().is_none()
}

/// このアプリを入れたパッケージマネージャー。パスから判断する。
pub fn managed() -> Option<&'static str> {
    let exe = std::env::current_exe().ok()?;
    managed_by(&fs::canonicalize(&exe).unwrap_or(exe))
}

fn managed_by(exe: &Path) -> Option<&'static str> {
    let path = exe.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let has = |part: &str| path.contains(part);
    if has("/cellar/") || has("/linuxbrew/") || has("/homebrew/") {
        Some("Homebrew")
    } else if has("/nix/store/") {
        Some("Nix")
    } else if has("/scoop/apps/") {
        Some("Scoop")
    } else if has("/winget/packages/") {
        Some("WinGet")
    } else if path.starts_with("/usr/bin/") || path.starts_with("/usr/lib/") {
        Some("パッケージマネージャー")
    } else {
        None
    }
}

/// 配信先。先行版は正式版より新しい先行リリースも対象にする。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    #[default]
    Stable,
    Beta,
}

/// 新しい版が見つかったときの扱い。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Apply {
    #[default]
    Notify,
    Auto,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub channel: Channel,
    #[serde(default)]
    pub apply: Apply,
}

fn prefs_path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("update.json")
}

pub fn load_prefs(home: &Path) -> Prefs {
    fs::read_to_string(prefs_path(home))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_prefs(home: &Path, prefs: Prefs) -> Result<(), String> {
    let dir = home.join(".hisyocode");
    crate::events::ensure_dir(&dir).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(&prefs).map_err(|error| error.to_string())?;
    crate::events::save_atomic(&dir, &prefs_path(home), &bytes).map_err(|error| error.to_string())
}

/// 実行中の本体のパス。`~/.local/bin` のリンクから起動しても、リンク先の本体を返す。
fn running_exe() -> Option<PathBuf> {
    std::env::current_exe().ok().map(resolve)
}

/// unix ではリンクを解決する。Windows は `\\?\` 付きになるので解決しない。
fn resolve(exe: PathBuf) -> PathBuf {
    if cfg!(unix) { fs::canonicalize(&exe).unwrap_or(exe) } else { exe }
}

/// `…/hisyocode.app/Contents/MacOS/hisyocode` からバンドルの場所を返す。
fn mac_bundle(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && bundle.extension()? == "app")
        .then(|| bundle.to_path_buf())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    Windows,
    WindowsArm,
    Linux,
    LinuxArm,
    MacOs,
    MacOsIntel,
}

impl Platform {
    fn current() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", "x86_64") => Some(Self::Windows),
            ("windows", "aarch64") => Some(Self::WindowsArm),
            ("linux", "x86_64") => Some(Self::Linux),
            ("linux", "aarch64") => Some(Self::LinuxArm),
            ("macos", "aarch64") => Some(Self::MacOs),
            ("macos", "x86_64") => Some(Self::MacOsIntel),
            _ => None,
        }
    }

    fn asset(self) -> &'static str {
        match self {
            Self::Windows => "hisyocode-windows-x86_64.zip",
            Self::WindowsArm => "hisyocode-windows-arm64.zip",
            Self::Linux => "hisyocode-linux-x86_64.tar.gz",
            Self::LinuxArm => "hisyocode-linux-arm64.tar.gz",
            Self::MacOs => "hisyocode-macos-arm64.zip",
            Self::MacOsIntel => "hisyocode-macos-x86_64.zip",
        }
    }

    fn is_macos(self) -> bool {
        matches!(self, Self::MacOs | Self::MacOsIntel)
    }

    fn is_windows(self) -> bool {
        matches!(self, Self::Windows | Self::WindowsArm)
    }

    fn is_linux(self) -> bool {
        matches!(self, Self::Linux | Self::LinuxArm)
    }

    fn binaries(self) -> [&'static str; 2] {
        if self.is_windows() {
            ["hisyocode-server.exe", "hisyocode.exe"]
        } else {
            ["hisyocode-server", "hisyocode"]
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Release {
    tag_name: String,
    pub html_url: String,
    assets: Vec<Asset>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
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
            .ok_or_else(|| format!("配布ファイルが見つかりません（{name}）"))
    }

    fn sums_url(&self) -> Result<&str, String> {
        SUMS.iter()
            .find_map(|name| self.asset_url(name).ok())
            .ok_or_else(|| format!("配布ファイルが見つかりません（{}）", SUMS[0]))
    }
}

/// この OS の配布物と SHA-256 がそろった、配信先でいちばん新しい版。
fn pick(releases: Vec<Release>, asset: &str, channel: Channel) -> Option<Release> {
    releases
        .into_iter()
        .filter(|release| !release.draft && (channel == Channel::Beta || !release.prerelease))
        .filter(|release| release.asset_url(asset).is_ok() && release.sums_url().is_ok())
        .filter_map(|release| Some((Version::parse(release.tag_name.strip_prefix('v')?).ok()?, release)))
        .max_by(|(a, _), (b, _)| a.cmp_precedence(b))
        .map(|(_, release)| release)
}

/// `version` が `than` より古いか。読めない版は古いとみなさない。
pub fn is_older(version: &str, than: &str) -> bool {
    match (Version::parse(version), Version::parse(than)) {
        (Ok(version), Ok(than)) => version.cmp_precedence(&than).is_lt(),
        _ => false,
    }
}

fn newer(current: &str, tag: &str) -> Result<bool, String> {
    let version = tag
        .strip_prefix('v')
        .ok_or("バージョンを読めません")?;
    let parse = |value: &str| Version::parse(value).map_err(|e| e.to_string());
    Ok(parse(version)?.cmp_precedence(&parse(current)?).is_gt())
}

/// ビルド成果物のパスで判定する。アプリを起動したカレントフォルダとは独立。
pub fn development() -> bool {
    std::env::current_exe().is_ok_and(|exe| {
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

pub fn check(channel: Channel) -> Result<Option<Release>, String> {
    let platform = Platform::current().ok_or(UNSUPPORTED)?;
    let releases: Vec<Release> =
        serde_json::from_slice(&get(&client()?, RELEASES)?).map_err(|e| e.to_string())?;
    let current = env!("CARGO_PKG_VERSION");
    let Some(release) = pick(releases, platform.asset(), channel) else {
        crate::dlog::kv("release_update.check", &[("current", current), ("latest", "none"), ("available", "no")]);
        return Ok(None);
    };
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
        release.sums_url()?;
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
        .ok_or("SHA-256 が見つかりません")?;
    let actual = format!("{:x}", Sha256::digest(bytes));
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err("SHA-256 が一致しません".into())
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
    let exe = running_exe().ok_or(UNSUPPORTED)?;
    let client = client()?;
    let started = Instant::now();
    progress(Progress::Downloading);
    let bytes = get(&client, release.asset_url(platform.asset())?)?;
    let sums = get(&client, release.sums_url()?)?;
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
    restart: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), String> {
    progress(Progress::Verifying);
    verify(&bytes, sums, platform.asset())?;
    #[cfg(target_os = "macos")]
    if platform.is_macos() {
        return apply_bundle(exe, bytes, progress, restart);
    }
    let install_dir = exe.parent().ok_or("インストール先が見つかりません")?;
    // 同じファイルシステム上で rename できるよう、入れ替え先の隣に展開する。
    let staged = tempfile::Builder::new()
        .prefix(".hisyocode-update-")
        .tempdir_in(install_dir)
        .map_err(|e| e.to_string())?;
    progress(Progress::Extracting);
    extract(platform, bytes, staged.path()).map_err(|e| format!("展開できません（{e}）"))?;
    progress(Progress::Installing);
    let staged_path = staged.path().to_owned();
    replace(platform, exe, &staged_path, || {
        staged
            .close()
            .map_err(|e| io::Error::other(format!("展開先を削除できません（{e}）")))?;
        restart(exe)
    })
}

/// macOS は .app をまるごと入れ替える。展開は ditto に任せ、実行権限と属性を保つ。
#[cfg(target_os = "macos")]
fn apply_bundle(
    exe: &Path,
    bytes: Vec<u8>,
    mut progress: impl FnMut(Progress),
    restart: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<(), String> {
    let bundle = mac_bundle(exe).ok_or("アプリ（.app）から起動していません")?;
    // シンボリックリンク経由で起動していても、実体の .app を入れ替える。
    let bundle = fs::canonicalize(&bundle).unwrap_or(bundle);
    let parent = bundle.parent().ok_or("インストール先が見つかりません")?;
    let staged = tempfile::Builder::new()
        .prefix(".hisyocode-update-")
        .tempdir_in(parent)
        .map_err(|e| format!("インストール先に書き込めません（{e}）"))?;
    progress(Progress::Extracting);
    let archive = staged.path().join("update.zip");
    let unpacked = staged.path().join("app");
    fs::write(&archive, bytes).map_err(|e| format!("展開できません（{e}）"))?;
    let status = crate::sys::cmd("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&archive)
        .arg(&unpacked)
        .status()
        .map_err(|e| format!("展開できません（{e}）"))?;
    if !status.success() {
        return Err(format!("展開できません（ditto {status}）"));
    }
    let app = unpacked.join("hisyocode.app");
    for name in Platform::MacOs.binaries() {
        let path = app.join("Contents/MacOS").join(name);
        if path.metadata().is_ok_and(|meta| meta.len() == 0) || !path.is_file() {
            return Err(format!("配布ファイルが見つかりません（{name}）"));
        }
    }
    same_signer(&bundle, &app)?;
    progress(Progress::Installing);
    let backup = backup_path(&bundle);
    if backup.exists() && fs::remove_dir_all(&backup).is_err() {
        return Err(format!("前の更新のバックアップを確認（{}）", backup.display()));
    }
    fs::rename(&bundle, &backup).map_err(|e| format!("更新に失敗（{e}）"))?;
    let result = fs::rename(&app, &bundle)
        .and_then(|()| staged.close().map_err(|e| io::Error::other(format!("展開先を削除できません（{e}）"))))
        .and_then(|()| restart(exe));
    if let Err(error) = result {
        let restored = (!bundle.exists() || fs::remove_dir_all(&bundle).is_ok()) && fs::rename(&backup, &bundle).is_ok();
        return Err(if restored {
            format!("更新に失敗（{error}）")
        } else {
            format!("更新に失敗しました（{error}）。復元できないファイル {}", backup.display())
        });
    }
    Ok(())
}

/// `codesign -d -r-` の出力から指定要件を取り出す。仮署名の `# designated => cdhash …` は
/// 中身が変わるたびに変わるので、守る要件がないものとして None を返す。
#[cfg(target_os = "macos")]
fn designated_requirement(bundle: &Path) -> Option<String> {
    let output = crate::sys::cmd("/usr/bin/codesign").args(["-d", "-r-"]).arg(bundle).output().ok()?;
    let text = [output.stdout, output.stderr].concat();
    String::from_utf8_lossy(&text)
        .lines()
        .find_map(|line| line.strip_prefix("designated => "))
        .map(str::to_owned)
}

/// macOS のアクセシビリティなどの許可は、許可したときの指定要件に結び付く。
/// 新しい .app が今の .app の指定要件を満たさないまま入れ替えると許可が外れるので、入れ替えない。
#[cfg(target_os = "macos")]
fn same_signer(current: &Path, new: &Path) -> Result<(), String> {
    let verify = |requirement: Option<&str>| {
        let mut cmd = crate::sys::cmd("/usr/bin/codesign");
        cmd.args(["--verify", "--deep", "--strict"]);
        if let Some(requirement) = requirement {
            cmd.arg("-R").arg(format!("={requirement}"));
        }
        cmd.arg(new).output().map(|output| output.status.success()).unwrap_or(false)
    };
    if !verify(None) {
        return Err("新しい版の署名を確認できないため、更新を中止しました".into());
    }
    let requirement = designated_requirement(current);
    let result = match &requirement {
        Some(requirement) if !verify(Some(requirement)) => {
            Err("新しい版の署名が今の版と違うため、更新を中止しました。入れ替えるとアクセシビリティなどの許可が外れます".to_string())
        }
        _ => Ok(()),
    };
    crate::dlog::kv(
        "release_update.signature",
        &[
            ("current", requirement.as_deref().unwrap_or("adhoc")),
            ("new", designated_requirement(new).as_deref().unwrap_or("adhoc")),
            ("result", if result.is_ok() { "same" } else { "different" }),
        ],
    );
    result
}

#[cfg_attr(target_os = "macos", allow(unused_variables))]
fn extract(platform: Platform, bytes: Vec<u8>, dir: &Path) -> io::Result<()> {
    #[cfg(any(windows, target_os = "linux"))]
    let names = platform.binaries();
    match platform {
        #[cfg(windows)]
        Platform::Windows | Platform::WindowsArm => futures_lite::future::block_on(async {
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
        Platform::Linux | Platform::LinuxArm => {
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
        #[allow(unreachable_patterns)]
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
    let dir = exe.parent().ok_or("インストール先が見つかりません")?;
    let files = [
        (staged.join(server), dir.join(server)),
        (staged.join(app), exe.to_path_buf()),
    ];
    // 配布物を両方確認してから現在のファイルを動かす。
    for (source, dest) in &files {
        if !source.is_file() || source.metadata().is_ok_and(|meta| meta.len() == 0) {
            return Err(format!(
                "配布ファイルが見つかりません（{}）",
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
                if platform.is_windows() {
                    fs::rename(dest, &backup)?
                } else {
                    fs::hard_link(dest, &backup)?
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
                if platform.is_linux() && !replaced {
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
                "更新に失敗しました（{error}）。復元できないファイル {}",
                failures.join(", ")
            ));
        }
        return Err(format!("更新に失敗（{error}）"));
    }
    Ok(())
}

fn restart(exe: &Path) -> io::Result<()> {
    let mut cmd = crate::sys::cmd(exe);
    cmd.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // worker のシグナルマスクは exec 後のアプリにも引き継がれる。
        crate::sys::clear_signal_mask()?;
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
    if let Some(backup) = platform.is_macos().then(|| mac_bundle(&exe)).flatten().map(|bundle| backup_path(&bundle)) {
        if let Err(error) = fs::remove_dir_all(backup) {
            if error.kind() != io::ErrorKind::NotFound {
                crate::dlog::err("release_update.cleanup", &error.to_string());
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_are_found_with_or_without_the_txt_extension() {
        let release = |name: &str| Release {
            tag_name: "v1.0.0".into(),
            html_url: String::new(),
            assets: vec![Asset { name: name.into(), browser_download_url: format!("https://example.com/{name}") }],
            draft: false,
            prerelease: false,
        };
        for name in SUMS {
            assert_eq!(release(name).sums_url().unwrap(), format!("https://example.com/{name}"));
        }
        assert!(release("other").sums_url().is_err());
    }

    #[test]
    fn picks_the_newest_release_with_this_platforms_files() {
        let release = |tag: &str, names: &[&str], prerelease| Release {
            tag_name: tag.into(),
            html_url: String::new(),
            assets: names.iter().map(|name| Asset { name: (*name).into(), browser_download_url: String::new() }).collect(),
            draft: false,
            prerelease,
        };
        let all = [Platform::Windows.asset(), Platform::Linux.asset(), "SHA256SUMS"];
        let releases = vec![
            release("v0.9.12", &[Platform::MacOs.asset(), "SHA256SUMS"], true),
            release("v0.9.11", &[Platform::MacOs.asset(), "SHA256SUMS"], false),
            release("v0.9.10", &[Platform::MacOs.asset()], false),
            release("v0.9.9", &all, false),
        ];
        let stable = |asset| pick(releases.clone(), asset, Channel::Stable);
        assert_eq!(stable(Platform::MacOs.asset()).unwrap().version(), "0.9.11");
        assert_eq!(stable(Platform::Linux.asset()).unwrap().version(), "0.9.9");
        assert!(pick(releases[..3].to_vec(), Platform::Windows.asset(), Channel::Stable).is_none());
        assert_eq!(pick(releases.clone(), Platform::MacOs.asset(), Channel::Beta).unwrap().version(), "0.9.12");
        assert_eq!(pick(releases.clone(), Platform::Linux.asset(), Channel::Beta).unwrap().version(), "0.9.9");
    }

    #[test]
    fn older_versions_are_detected() {
        assert!(is_older("0.9.58", "0.9.59"));
        assert!(!is_older("0.9.59", "0.9.59"));
        assert!(!is_older("0.10.0", "0.9.59"));
        assert!(!is_older("unknown", "0.9.59"));
    }

    #[test]
    fn update_prefs_round_trip_and_default() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(load_prefs(home.path()), Prefs::default());
        let prefs = Prefs { channel: Channel::Beta, apply: Apply::Auto };
        save_prefs(home.path(), prefs).unwrap();
        assert_eq!(load_prefs(home.path()), prefs);
    }

    #[test]
    fn package_manager_installs_are_recognized_by_path() {
        for (path, name) in [
            ("/opt/homebrew/Cellar/hisyocode/0.9.1/bin/hisyocode", "Homebrew"),
            ("/home/linuxbrew/.linuxbrew/Cellar/hisyocode/0.9.1/bin/hisyocode", "Homebrew"),
            ("/nix/store/abc-hisyocode/bin/hisyocode", "Nix"),
            ("C:\\Users\\a\\scoop\\apps\\hisyocode\\current\\hisyocode.exe", "Scoop"),
            ("/usr/bin/hisyocode", "パッケージマネージャー"),
        ] {
            assert_eq!(managed_by(Path::new(path)), Some(name), "{path}");
        }
        assert_eq!(managed_by(Path::new("/home/a/.local/bin/hisyocode")), None);
        assert_eq!(managed_by(Path::new("/opt/hisyocode/hisyocode")), None);
        assert_eq!(managed_by(Path::new("/usr/local/bin/hisyocode")), None);
        assert_eq!(managed_by(Path::new("/Applications/hisyocode.app/Contents/MacOS/hisyocode")), None);
    }

    #[test]
    fn finds_the_app_bundle_from_its_executable() {
        assert_eq!(
            mac_bundle(Path::new("/Applications/hisyocode.app/Contents/MacOS/hisyocode")),
            Some(PathBuf::from("/Applications/hisyocode.app"))
        );
        assert_eq!(mac_bundle(Path::new("/repo/target/release/hisyocode")), None);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_a_symlinked_executable_to_its_app_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let macos = dir.join("x.app/Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::write(macos.join("hisyocode"), "").unwrap();
        fs::create_dir_all(dir.join("bin")).unwrap();
        let link = dir.join("bin/hisyocode");
        std::os::unix::fs::symlink(macos.join("hisyocode"), &link).unwrap();
        assert_eq!(mac_bundle(&link), None);
        let bundle = mac_bundle(&resolve(link)).unwrap();
        assert_eq!(bundle, fs::canonicalize(dir.join("x.app")).unwrap());
    }

    /// テスト用の署名要件。鍵がなくても仮署名に要件を明示して付けられる。
    #[cfg(target_os = "macos")]
    const SAME_SIGNER: &str = r#"identifier "com.hisyocode.app""#;
    #[cfg(target_os = "macos")]
    const OTHER_SIGNER: &str =
        r#"identifier "com.hisyocode.app" and certificate leaf = H"ce959d319471aa87a461162a0359709a734b5e9d""#;

    #[cfg(target_os = "macos")]
    fn write_bundle(bundle: &Path, body: &str, requirement: Option<&str>, helper: Option<&Path>) {
        use std::os::unix::fs::PermissionsExt;
        let macos = bundle.join("Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        fs::write(
            bundle.join("Contents/Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.hisyocode.app</string><key>CFBundleExecutable</key><string>hisyocode</string></dict></plist>"#,
        ).unwrap();
        for name in Platform::MacOs.binaries() {
            let path = macos.join(name);
            fs::write(&path, if body.is_empty() { String::new() } else { format!("#!/bin/sh\n# {body}\n") }).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        if body.is_empty() {
            return;
        }
        // 同梱の実行ファイルを先に署名し、要件は .app 本体にだけ付ける（--deep だと同梱物にも付いて検証に落ちる）。
        let server = macos.join(Platform::MacOs.binaries()[0]);
        if let Some(helper) = helper {
            fs::copy(helper, &server).unwrap();
        }
        assert!(crate::sys::cmd("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(&server).status().unwrap().success());
        let mut cmd = crate::sys::cmd("/usr/bin/codesign");
        cmd.args(["--force", "--sign", "-"]);
        if let Some(requirement) = requirement {
            cmd.arg(format!("-r=designated => {requirement}"));
        }
        let output = cmd.arg(bundle).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[cfg(target_os = "macos")]
    fn executable(body: &str) -> Vec<u8> {
        format!("#!/bin/sh\n# {body}\n").into_bytes()
    }

    #[cfg(target_os = "macos")]
    fn mac_fixture_signed(
        contents: &str,
        installed: Option<&str>,
        built: Option<&str>,
    ) -> (tempfile::TempDir, PathBuf, Vec<u8>, String) {
        mac_fixture_with_helper(contents, installed, built, None)
    }

    #[cfg(target_os = "macos")]
    fn mac_fixture_with_helper(
        contents: &str,
        installed: Option<&str>,
        built: Option<&str>,
        helper: Option<&Path>,
    ) -> (tempfile::TempDir, PathBuf, Vec<u8>, String) {
        let root = tempfile::tempdir().unwrap();
        let install = root.path().join("Applications/hisyocode.app");
        write_bundle(&install, "old executable", installed, helper);
        let dist = root.path().join("dist/hisyocode.app");
        write_bundle(&dist, contents, built, None);
        let zip = root.path().join("dist").join(Platform::MacOs.asset());
        assert!(crate::sys::cmd("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"]).arg(&dist).arg(&zip)
            .status().unwrap().success());
        let bytes = fs::read(zip).unwrap();
        let sums = format!("{:x}  {}\n", Sha256::digest(&bytes), Platform::MacOs.asset());
        (root, install.join("Contents/MacOS/hisyocode"), bytes, sums)
    }

    #[cfg(target_os = "macos")]
    fn mac_fixture(contents: &str) -> (tempfile::TempDir, PathBuf, Vec<u8>, String) {
        mac_fixture_signed(contents, Some(SAME_SIGNER), Some(SAME_SIGNER))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_update_replaces_the_bundle_and_restarts_the_same_path() {
        let (_root, exe, bytes, sums) = mac_fixture("new executable");
        let mut phases = Vec::new();
        let mut restarted = None;
        apply(Platform::MacOs, &exe, bytes, &sums, |phase| phases.push(phase), |path| {
            restarted = Some(path.to_owned());
            Ok(())
        }).unwrap();
        assert_eq!(restarted.as_deref(), Some(exe.as_path()));
        assert_eq!(phases, [Progress::Verifying, Progress::Extracting, Progress::Installing]);
        let bundle = mac_bundle(&exe).unwrap();
        for name in Platform::MacOs.binaries() {
            assert_eq!(fs::read(bundle.join("Contents/MacOS").join(name)).unwrap(), executable("new executable"));
        }
        // 入れ替えたあとも同じ場所に、同じ指定要件の署名が残る。
        assert_eq!(designated_requirement(&bundle).as_deref(), Some(SAME_SIGNER));
        assert!(backup_path(&bundle).is_dir());
        let leftovers = fs::read_dir(bundle.parent().unwrap()).unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".hisyocode-update-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "run after building the real hisyocode-server executable"]
    fn mac_bundle_update_leaves_background_helper_running() {
        use std::io::Write as _;
        use std::os::unix::process::CommandExt as _;
        use std::process::{Child, Stdio};

        struct Helper(Child);
        impl Drop for Helper {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        // The test process cannot depend on hisyocode-server (it depends on this crate).
        // Prove the live link using the public identity protocol with a fresh nonce.
        fn verify_helper(route: &crate::links::Remote, home: &Path) {
            let script = r#"
import base64, hashlib, hmac, json, secrets, sys, urllib.request
route = json.load(sys.stdin)
key = hashlib.sha256(route['token'].encode()).hexdigest().encode()
nonce = secrets.token_urlsafe(32)
def tag(purpose):
    message = f'hisyocode/link-identity/v1/{purpose}/{nonce}'.encode()
    value = hmac.digest(key, message, 'sha256')
    return base64.urlsafe_b64encode(value).decode().rstrip('=')
data = json.dumps({'nonce': nonce, 'selector': tag('selector')}).encode()
request = urllib.request.Request(route['origin'] + '/link/identity', data=data,
                                 headers={'Content-Type': 'application/json'})
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
with client.open(request, timeout=2) as response:
    assert hmac.compare_digest(json.load(response)['tag'], tag('proof'))
"#;
            let mut check = crate::sys::cmd("/usr/bin/python3")
                .args(["-I", "-c", script]).env_clear().env("HOME", home)
                .stdin(Stdio::piped()).spawn().expect("start loopback identity check");
            let mut stdin = check.stdin.take().unwrap();
            let result = serde_json::to_writer(&mut stdin, &serde_json::json!({
                "origin": route.origin,
                "token": route.token,
            })).map_err(io::Error::other).and_then(|()| stdin.flush());
            drop(stdin);
            let status = check.wait().expect("wait for identity check");
            result.expect("write identity input over stdin");
            assert!(status.success(), "background helper did not prove its link identity");
        }

        let helper = std::env::var_os("HISYOCODE_TEST_SERVER").expect("set the built server path");
        let (root, exe, bytes, sums) = mac_fixture_with_helper(
            "new executable", Some(SAME_SIGNER), Some(SAME_SIGNER), Some(Path::new(&helper)),
        );
        let home = root.path().join("home");
        fs::create_dir(&home).unwrap();
        let server = exe.with_file_name("hisyocode-server");
        let mut child = Helper(crate::sys::cmd(&server)
            .arg("--desktop-background").env_clear().env("HOME", &home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin").current_dir(&home)
            .process_group(0).stdin(Stdio::null()).stdout(Stdio::null())
            .spawn().expect("start the old bundle's real server"));
        let pid = child.0.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let route = loop {
            if let Some(route) = crate::links::background_remote_at(&home).unwrap() {
                break route;
            }
            assert!(child.0.try_wait().unwrap().is_none(), "old helper exited at startup");
            assert!(Instant::now() < deadline, "old helper did not publish its route");
            std::thread::sleep(Duration::from_millis(20));
        };
        let birth = crate::agent::process_start(pid).unwrap().expect("live helper");
        verify_helper(&route, &home);

        // Exercise the same verified bundle swap; inject only the GUI's final exec.
        apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |path| {
            assert_eq!(path, exe);
            Ok(())
        }).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), executable("new executable"));
        assert_eq!(fs::read(&server).unwrap(), executable("new executable"));
        assert!(child.0.try_wait().unwrap().is_none(), "the old helper exited during the swap");
        assert_eq!(crate::agent::process_start(pid).unwrap().as_deref(), Some(birth.as_str()));
        let resumed = crate::links::background_remote_at(&home).unwrap().expect("same helper is discoverable");
        assert_eq!(resumed.origin, route.origin);
        verify_helper(&route, &home);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_update_restores_the_old_bundle_when_restart_fails() {
        let (_root, exe, bytes, sums) = mac_fixture("new executable");
        let error = apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| Err(io::Error::other("no exec"))).unwrap_err();
        assert!(error.contains("no exec"), "{error}");
        assert_eq!(fs::read(&exe).unwrap(), executable("old executable"));
        assert!(!backup_path(&mac_bundle(&exe).unwrap()).exists());

        let (_root, exe, bytes, sums) = mac_fixture("");
        assert!(apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| Ok(())).is_err());
        assert_eq!(fs::read(&exe).unwrap(), executable("old executable"));
    }

    /// 専用鍵で署名した版から、仮署名や別の鍵の版へは黙って入れ替えない。
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_update_keeps_the_installed_bundle_when_the_signer_differs() {
        for built in [None, Some(SAME_SIGNER)] {
            let (_root, exe, bytes, sums) = mac_fixture_signed("new executable", Some(OTHER_SIGNER), built);
            let mut restarted = false;
            let error = apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| {
                restarted = true;
                Ok(())
            }).unwrap_err();
            assert!(error.contains("署名が今の版と違う"), "{error}");
            assert!(!restarted);
            let bundle = mac_bundle(&exe).unwrap();
            assert_eq!(fs::read(&exe).unwrap(), executable("old executable"));
            assert_eq!(designated_requirement(&bundle).as_deref(), Some(OTHER_SIGNER));
            assert!(!backup_path(&bundle).exists());
        }
    }

    /// 仮署名で入っている版は守る要件がないので、署名付きの版へ上げられる。
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_update_moves_an_adhoc_install_to_a_signed_release() {
        let (_root, exe, bytes, sums) = mac_fixture_signed("new executable", None, Some(SAME_SIGNER));
        let bundle = mac_bundle(&exe).unwrap();
        assert_eq!(designated_requirement(&bundle), None);
        apply(Platform::MacOs, &exe, bytes, &sums, |_| {}, |_| Ok(())).unwrap();
        assert_eq!(designated_requirement(&bundle).as_deref(), Some(SAME_SIGNER));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_update_follows_a_symlinked_bundle_to_its_real_location() {
        let (root, exe, bytes, sums) = mac_fixture("new executable");
        let link = root.path().join("Link.app");
        std::os::unix::fs::symlink(mac_bundle(&exe).unwrap(), &link).unwrap();
        let link_exe = link.join("Contents/MacOS/hisyocode");
        apply(Platform::MacOs, &link_exe, bytes, &sums, |_| {}, |_| Ok(())).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&exe).unwrap(), executable("new executable"));
    }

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
        assert_eq!(Platform::MacOs.asset(), "hisyocode-macos-arm64.zip");
        assert_eq!(Platform::MacOsIntel.asset(), "hisyocode-macos-x86_64.zip");
        assert_eq!(Platform::LinuxArm.asset(), "hisyocode-linux-arm64.tar.gz");
        assert_eq!(Platform::WindowsArm.asset(), "hisyocode-windows-arm64.zip");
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
            |_| Ok(()),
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
}
