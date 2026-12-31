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
    #[cfg(target_os = "macos")]
    {
        // macOS が更新後のアプリを App Nap の制御対象として認識できるよう、別プロセスで起動する。
        crate::sys::clear_signal_mask()?;
        cmd.spawn()?;
        std::process::exit(0);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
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
mod tests;
