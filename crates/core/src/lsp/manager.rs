//! Language server detection, binary resolution, and managed installation under `~/.hisyocode/lsp/`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent::location::{self, HostOs, Location};
use crate::sys;

use super::LspError;
use super::catalog::{self, InstallRecipe, ServerSpec};
use super::protocol::ServerSourceKind;

const SERVERS_TOML_TEMPLATE: &str = r#"# hisyocode カスタム LSP 設定
# 既存プリセットの上書き、または新しいサーバーの追加ができます。
# プロジェクト固有の上書きは <project>/.hisyocode/lsp.toml に置きます。
#
# [servers.example-ls]
# display_name = "Example LS"
# command = "example-ls"
# args = ["--stdio"]
# extensions = ["ex"]
# language_id = "example"
# root_markers = ["example.toml"]
# initialization_options = { format = false }
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinary {
    pub path: Option<PathBuf>,
    pub source: ServerSourceKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDetection {
    pub server_id: String,
    pub display_name: String,
    pub languages: Vec<String>,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<PathBuf>,
    pub source: ServerSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub can_install: bool,
    pub can_remove: bool,
    pub enabled: bool,
}

pub fn managed_dir(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("lsp")
}

pub fn servers_toml_path(home: &Path) -> PathBuf {
    managed_dir(home).join("servers.toml")
}

/// Ensure `~/.hisyocode/lsp/servers.toml` exists with a commented starter template.
pub fn ensure_servers_toml_template(home: &Path) -> Result<PathBuf, LspError> {
    let path = servers_toml_path(home);
    if !path.exists() {
        let dir = path
            .parent()
            .ok_or_else(|| LspError::Io("LSP 設定フォルダを特定できません".into()))?;
        std::fs::create_dir_all(dir)?;
        std::fs::write(&path, SERVERS_TOML_TEMPLATE)?;
    }
    Ok(path)
}

fn candidate_names(command: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into());
        if Path::new(command).extension().is_some() {
            return vec![command.to_owned()];
        }
        let mut names = Vec::new();
        for ext in pathext.split(';') {
            if let Some(suffix) = ext.strip_prefix('.') {
                if !suffix.is_empty()
                    && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
                    && !suffix.eq_ignore_ascii_case("ps1")
                {
                    names.push(format!("{command}{ext}"));
                }
            }
        }
        names.push(command.to_owned());
        names
    }
    #[cfg(not(windows))]
    {
        vec![command.to_owned()]
    }
}

fn find_in_dir(dir: &Path, command: &str) -> Option<PathBuf> {
    candidate_names(command)
        .into_iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())
}

fn find_in_path_list(path_list: &str, command: &str) -> Option<PathBuf> {
    std::env::split_paths(path_list).find_map(|dir| find_in_dir(&dir, command))
}

fn managed_search_dirs(base: &Path, server_id: &str, command: &str) -> Vec<PathBuf> {
    vec![
        base.join("bin"),
        base.join("bin").join(format!("{server_id}-dist")).join("bin"),
        base.join("bin").join(format!("{server_id}-dist")),
        base.join("bin").join(format!("{command}-dist")).join("bin"),
        base.join("npm").join("node_modules").join(".bin"),
    ]
}

fn project_local_dirs(project_root: &Path) -> Vec<PathBuf> {
    vec![
        project_root.join(".venv").join("bin"),
        project_root.join(".venv").join("Scripts"),
        project_root.join("node_modules").join(".bin"),
    ]
}

/// Resolve a language server binary in order:
/// (1) project-local (`.venv/{bin,Scripts}`, `node_modules/.bin`),
/// (2) login PATH (macOS `sys::agent_path`, WSL `location::wsl_program_path`, Native `provider_login`),
/// (3) managed (`~/.hisyocode/lsp/{bin,npm/node_modules/.bin}`).
pub fn resolve_binary(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    home: &Path,
    location: &Location,
) -> ResolvedBinary {
    let managed = managed_dir(home);
    let cmd_path = Path::new(&spec.command);
    if cmd_path.is_absolute() || spec.command.contains('/') || spec.command.contains('\\') {
        if cmd_path.is_file() {
            let source = if cmd_path.starts_with(&managed) {
                ServerSourceKind::Managed
            } else {
                ServerSourceKind::SystemPath
            };
            return ResolvedBinary {
                path: Some(cmd_path.to_path_buf()),
                source,
            };
        }
        return ResolvedBinary {
            path: None,
            source: ServerSourceKind::NotFound,
        };
    }

    match location {
        Location::Native => resolve_binary_native(spec, project_root, &managed),
        Location::Wsl { distro } => resolve_binary_wsl(spec, project_root, distro),
    }
}

fn resolve_binary_native(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    managed: &Path,
) -> ResolvedBinary {
    // (1) Project-local
    if let Some(root) = project_root {
        for dir in project_local_dirs(root) {
            if let Some(found) = find_in_dir(&dir, &spec.command) {
                return ResolvedBinary {
                    path: Some(found),
                    source: ServerSourceKind::ProjectLocal,
                };
            }
        }
    }

    // (2) Login PATH
    #[cfg(target_os = "macos")]
    {
        if let Some(path_list) = sys::agent_path() {
            if let Some(found) = find_in_path_list(&path_list, &spec.command) {
                return ResolvedBinary {
                    path: Some(found),
                    source: ServerSourceKind::SystemPath,
                };
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(found) = crate::providers::provider_login::windows_stdio_program(&spec.command) {
            return ResolvedBinary {
                path: Some(found),
                source: ServerSourceKind::SystemPath,
            };
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(found) = crate::providers::provider_login::program_path(&spec.command) {
            return ResolvedBinary {
                path: Some(found),
                source: ServerSourceKind::SystemPath,
            };
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            let s = path_env.to_string_lossy();
            if let Some(found) = find_in_path_list(&s, &spec.command) {
                return ResolvedBinary {
                    path: Some(found),
                    source: ServerSourceKind::SystemPath,
                };
            }
        }
    }

    // (3) Managed
    for dir in managed_search_dirs(managed, &spec.id, &spec.command) {
        if let Some(found) = find_in_dir(&dir, &spec.command) {
            return ResolvedBinary {
                path: Some(found),
                source: ServerSourceKind::Managed,
            };
        }
    }

    ResolvedBinary {
        path: None,
        source: ServerSourceKind::NotFound,
    }
}

fn resolve_binary_wsl(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    distro: &str,
) -> ResolvedBinary {
    if HostOs::current() != HostOs::Windows {
        return ResolvedBinary {
            path: None,
            source: ServerSourceKind::NotFound,
        };
    }

    // (1) Project-local via UNC view
    if let Some(root) = project_root {
        let root_view = if root.to_string_lossy().starts_with('/') {
            location::windows_view(&root.to_string_lossy(), distro)
                .ok()
                .map(PathBuf::from)
        } else {
            Some(root.to_path_buf())
        };
        if let Some(root_view) = root_view {
            for dir in project_local_dirs(&root_view) {
                let candidate = dir.join(&spec.command);
                if candidate.is_file() {
                    if let Ok(linux) = location::to_location_path(
                        &candidate.to_string_lossy(),
                        &Location::Wsl {
                            distro: distro.to_owned(),
                        },
                        HostOs::Windows,
                        &location::WslPathCfg::default(),
                    ) {
                        return ResolvedBinary {
                            path: Some(PathBuf::from(linux)),
                            source: ServerSourceKind::ProjectLocal,
                        };
                    }
                }
            }
        }
    }

    // (2) Login PATH in WSL
    if let Ok(Some(linux_path)) = location::wsl_program_path(distro, &spec.command) {
        return ResolvedBinary {
            path: Some(PathBuf::from(linux_path)),
            source: ServerSourceKind::SystemPath,
        };
    }

    // (3) Managed dir inside WSL home
    if let Ok(wsl_home) = location::wsl_home_cached(distro) {
        let wsl_managed = format!("{}/.hisyocode/lsp", wsl_home.trim_end_matches('/'));
        for rel in [
            format!("bin/{}", spec.command),
            format!("bin/{}-dist/bin/{}", spec.id, spec.command),
            format!("bin/{}-dist/{}", spec.id, spec.command),
            format!("npm/node_modules/.bin/{}", spec.command),
        ] {
            let linux = format!("{wsl_managed}/{rel}");
            if let Ok(view) = location::windows_view(&linux, distro) {
                if Path::new(&view).is_file() {
                    return ResolvedBinary {
                        path: Some(PathBuf::from(linux)),
                        source: ServerSourceKind::Managed,
                    };
                }
            }
        }
    }

    ResolvedBinary {
        path: None,
        source: ServerSourceKind::NotFound,
    }
}

pub fn detect_servers(
    home: &Path,
    project_root: Option<&Path>,
    location: &Location,
    disabled_servers: &[String],
) -> Vec<ServerDetection> {
    detect_servers_impl(home, project_root, location, disabled_servers, false)
}

pub fn detect_servers_with_versions(
    home: &Path,
    project_root: Option<&Path>,
    location: &Location,
    disabled_servers: &[String],
) -> Vec<ServerDetection> {
    detect_servers_impl(home, project_root, location, disabled_servers, true)
}

fn detect_servers_impl(
    home: &Path,
    project_root: Option<&Path>,
    location: &Location,
    disabled_servers: &[String],
    include_version: bool,
) -> Vec<ServerDetection> {
    let specs = catalog::load_catalog(home, project_root);
    specs
        .into_iter()
        .map(|spec| {
            let resolved = resolve_binary(&spec, project_root, home, location);
            let installed = resolved.path.is_some();
            let version = if include_version && *location == Location::Native {
                resolved.path.as_deref().and_then(probe_server_version)
            } else {
                None
            };
            let can_remove = resolved.source == ServerSourceKind::Managed && spec.supports_managed_remove();
            let enabled = !disabled_servers.iter().any(|id| id == &spec.id);
            ServerDetection {
                server_id: spec.id.clone(),
                display_name: spec.display_name.clone(),
                languages: spec.languages(),
                installed,
                resolved_path: resolved.path,
                source: resolved.source,
                version,
                can_install: spec.can_install(),
                can_remove,
                enabled,
            }
        })
        .collect()
}

pub fn probe_server_version(binary: &Path) -> Option<String> {
    let mut child = sys::cmd(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let err = String::from_utf8_lossy(&output.stderr);
            err.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
        })?;
    let trimmed: String = line.chars().take(80).collect();
    Some(trimmed)
}

pub fn install_server(server_id: &str, home: &Path, location: &Location) -> Result<PathBuf, LspError> {
    let specs = catalog::load_catalog(home, None);
    let spec = specs
        .into_iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| LspError::NotFound(server_id.to_owned()))?;
    install_or_update(&spec, home, location, false)
}

pub fn update_server(server_id: &str, home: &Path, location: &Location) -> Result<PathBuf, LspError> {
    let specs = catalog::load_catalog(home, None);
    let spec = specs
        .into_iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| LspError::NotFound(server_id.to_owned()))?;
    install_or_update(&spec, home, location, true)
}

fn install_or_update(
    spec: &ServerSpec,
    home: &Path,
    location: &Location,
    update: bool,
) -> Result<PathBuf, LspError> {
    match location {
        Location::Native => install_or_update_native(spec, home, update),
        Location::Wsl { distro } => install_or_update_wsl(spec, distro, update),
    }
}

fn install_or_update_native(
    spec: &ServerSpec,
    home: &Path,
    update: bool,
) -> Result<PathBuf, LspError> {
    let base = managed_dir(home);
    let bin_dir = base.join("bin");
    let npm_dir = base.join("npm");
    std::fs::create_dir_all(&bin_dir)?;

    match &spec.install {
        InstallRecipe::RustupComponent {
            component,
            fallback_github_repo,
        } => {
            if let Ok(()) = run_rustup_component(component, update) {
                if let Some(found) = resolve_binary_native(spec, None, &base).path {
                    return Ok(found);
                }
            }
            install_github_release(fallback_github_repo, &spec.id, &spec.command, &bin_dir)
        }
        InstallRecipe::NpmManaged { packages } => {
            std::fs::create_dir_all(&npm_dir)?;
            let mut cmd = sys::cmd("npm");
            cmd.args(["install", "--prefix"])
                .arg(&npm_dir)
                .arg("--no-audit")
                .arg("--no-fund");
            for pkg in packages {
                if update && !pkg.contains('@') {
                    cmd.arg(format!("{pkg}@latest"));
                } else if update && pkg.starts_with('@') && pkg.rfind('@') == Some(0) {
                    cmd.arg(format!("{pkg}@latest"));
                } else {
                    cmd.arg(pkg);
                }
            }
            run_checked(&mut cmd, "npm install")?;
            let found = resolve_binary_native(spec, None, &base)
                .path
                .ok_or_else(|| LspError::NotFound(spec.command.clone()))?;
            Ok(found)
        }
        InstallRecipe::GoInstall { target } => {
            let mut cmd = sys::cmd("go");
            cmd.env("GOBIN", &bin_dir).args(["install", target]);
            run_checked(&mut cmd, "go install")?;
            find_in_dir(&bin_dir, &spec.command)
                .ok_or_else(|| LspError::NotFound(spec.command.clone()))
        }
        InstallRecipe::GitHubRelease { repo, asset_hint } => {
            install_github_release(repo, asset_hint, &spec.command, &bin_dir)
        }
        InstallRecipe::SystemOnly => Err(LspError::Unsupported(format!(
            "{} は OS のパッケージ管理から導入してください",
            spec.display_name
        ))),
    }
}

fn install_or_update_wsl(
    spec: &ServerSpec,
    distro: &str,
    update: bool,
) -> Result<PathBuf, LspError> {
    location::validate_location(
        &Location::Wsl {
            distro: distro.to_owned(),
        },
        HostOs::current(),
    )
    .map_err(|err| LspError::Unsupported(err.to_string()))?;
    let wsl_home = location::wsl_home(distro).map_err(|err| LspError::Spawn(err.to_string()))?;
    let login_path = location::try_wsl_login_path(distro)
        .map_err(|err| LspError::Spawn(err.to_string()))?;
    let base = format!("{}/.hisyocode/lsp", wsl_home.trim_end_matches('/'));
    let bin_dir = format!("{base}/bin");
    let npm_dir = format!("{base}/npm");

    let script = match &spec.install {
        InstallRecipe::RustupComponent { component, .. } => {
            let verb = if update { "update" } else { "add" };
            if verb == "update" {
                format!("rustup update && rustup component add {component}")
            } else {
                format!("rustup component add {component}")
            }
        }
        InstallRecipe::NpmManaged { packages } => {
            let pkgs = packages
                .iter()
                .map(|p| format!("'{}'", p.replace('\'', "'\\''")))
                .collect::<Vec<_>>()
                .join(" ");
            format!("mkdir -p '{npm_dir}' && npm install --prefix '{npm_dir}' --no-audit --no-fund {pkgs}")
        }
        InstallRecipe::GoInstall { target } => {
            format!("mkdir -p '{bin_dir}' && GOBIN='{bin_dir}' go install '{target}'")
        }
        InstallRecipe::GitHubRelease { .. } | InstallRecipe::SystemOnly => {
            return Err(LspError::Unsupported(format!(
                "WSL 上での {} 自動導入は未対応です",
                spec.display_name
            )));
        }
    };

    let mut args = vec!["-d".to_owned(), distro.to_owned(), "--exec".to_owned()];
    if let Some(path) = login_path {
        args.push("env".to_owned());
        args.push(format!("PATH={path}"));
    }
    args.extend(["/bin/sh".to_owned(), "-c".to_owned(), script]);
    let mut cmd = sys::cmd("wsl.exe");
    cmd.args(args);
    run_checked(&mut cmd, "WSL LSP 導入")?;

    resolve_binary_wsl(spec, None, distro)
        .path
        .ok_or_else(|| LspError::NotFound(spec.command.clone()))
}

pub fn remove_managed_server(
    server_id: &str,
    home: &Path,
    location: &Location,
) -> Result<(), LspError> {
    let specs = catalog::load_catalog(home, None);
    let spec = specs
        .into_iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| LspError::NotFound(server_id.to_owned()))?;
    if *location != Location::Native {
        return Err(LspError::Unsupported("WSL 上の削除は手動で行ってください".into()));
    }
    if matches!(spec.install, InstallRecipe::SystemOnly) {
        return Err(LspError::Unsupported(format!(
            "{} はシステム導入のため削除できません",
            spec.display_name
        )));
    }
    let base = managed_dir(home);
    if !base.exists() {
        return Ok(());
    }
    let canonical_base = base.canonicalize().map_err(|err| LspError::Io(err.to_string()))?;

    match &spec.install {
        InstallRecipe::NpmManaged { packages } => {
            let npm_dir = base.join("npm");
            if npm_dir.exists() {
                let mut cmd = sys::cmd("npm");
                cmd.args(["uninstall", "--prefix"]).arg(&npm_dir);
                for pkg in packages {
                    cmd.arg(pkg);
                }
                let _ = run_checked(&mut cmd, "npm uninstall");
            }
            Ok(())
        }
        InstallRecipe::GoInstall { .. }
        | InstallRecipe::GitHubRelease { .. }
        | InstallRecipe::RustupComponent { .. } => {
            let bin_dir = base.join("bin");
            let mut removed = false;
            if let Some(bin) = find_in_dir(&bin_dir, &spec.command) {
                remove_checked(&bin, &canonical_base)?;
                removed = true;
            }
            for dist_name in [
                format!("{}-dist", spec.id),
                format!("{}-dist", spec.command),
            ] {
                let dist = bin_dir.join(dist_name);
                if dist.exists() {
                    remove_dir_checked(&dist, &canonical_base)?;
                    removed = true;
                }
            }
            if !removed {
                return Err(LspError::Unsupported(format!(
                    "{} は ~/.hisyocode/lsp/ に管理されていません",
                    spec.display_name
                )));
            }
            Ok(())
        }
        InstallRecipe::SystemOnly => Err(LspError::Unsupported(format!(
            "{} はシステム導入のため削除できません",
            spec.display_name
        ))),
    }
}

fn remove_checked(target: &Path, canonical_base: &Path) -> Result<(), LspError> {
    let canonical = target.canonicalize()?;
    if !canonical.starts_with(canonical_base) {
        return Err(LspError::Unsupported("管理ディレクトリ外のファイルは削除できません".into()));
    }
    std::fs::remove_file(canonical)?;
    Ok(())
}

fn remove_dir_checked(target: &Path, canonical_base: &Path) -> Result<(), LspError> {
    let canonical = target.canonicalize()?;
    if !canonical.starts_with(canonical_base) {
        return Err(LspError::Unsupported("管理ディレクトリ外のフォルダは削除できません".into()));
    }
    std::fs::remove_dir_all(canonical)?;
    Ok(())
}

fn run_rustup_component(component: &str, update: bool) -> Result<(), LspError> {
    if update {
        let mut up = sys::cmd("rustup");
        up.args(["update", "--no-self-update"]);
        let _ = run_checked(&mut up, "rustup update");
    }
    let mut cmd = sys::cmd("rustup");
    cmd.args(["component", "add", component]);
    run_checked(&mut cmd, "rustup component add")
}

fn run_checked(cmd: &mut std::process::Command, label: &str) -> Result<(), LspError> {
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|err| LspError::Spawn(format!("{label}: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let msg = stderr.trim();
    let msg = if msg.is_empty() { stdout.trim() } else { msg };
    let snippet: String = msg.chars().take(240).collect();
    Err(LspError::Spawn(format!("{label} に失敗しました: {snippet}")))
}

#[derive(Deserialize)]
struct GhRelease {
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

fn pick_release_asset<'a>(assets: &'a [GhAsset], os: &str, arch: &str) -> Option<&'a GhAsset> {
    let os_tokens: &[&str] = match os {
        "macos" => &["darwin", "macos", "apple-darwin", "osx"],
        "linux" => &["linux", "unknown-linux"],
        "windows" => &["windows", "pc-windows", "win32", "win64"],
        _ => return None,
    };
    let arch_tokens: &[&str] = match arch {
        "aarch64" => &["aarch64", "arm64"],
        "x86_64" => &["x86_64", "x64", "amd64"],
        _ => return None,
    };

    let mut best: Option<(i32, &GhAsset)> = None;
    for asset in assets {
        let lower = asset.name.to_ascii_lowercase();
        if !os_tokens.iter().any(|t| lower.contains(t)) {
            continue;
        }
        if !arch_tokens.iter().any(|t| lower.contains(t)) {
            continue;
        }
        if lower.ends_with(".sha256") || lower.ends_with(".sig") || lower.ends_with(".txt") {
            continue;
        }
        let mut score = 0;
        if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            score += 20;
        } else if lower.ends_with(".zip") {
            score += 18;
        } else if lower.ends_with(".gz") {
            score += 15;
        } else if lower.ends_with(".tar.xz") {
            score += 10;
        } else {
            continue;
        }
        if os == "linux" && lower.contains("gnu") {
            score += 2;
        }
        if lower.contains("musl") {
            score += 1;
        }
        if best.is_none_or(|(s, _)| score > s) {
            best = Some((score, asset));
        }
    }
    best.map(|(_, a)| a)
}

fn install_github_release(
    repo: &str,
    asset_hint: &str,
    command: &str,
    bin_dir: &Path,
) -> Result<PathBuf, LspError> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("hisyocode")
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|err| LspError::Io(err.to_string()))?;
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let release_bytes = client
        .get(&api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|err| LspError::Io(format!("リリース情報を取得できませんでした: {err}")))?
        .error_for_status()
        .map_err(|err| LspError::Io(format!("リリース情報の応答エラー: {err}")))?
        .bytes()
        .map_err(|err| LspError::Io(err.to_string()))?;
    let release: GhRelease = serde_json::from_slice(&release_bytes)
        .map_err(|err| LspError::Protocol(err.to_string()))?;

    let asset = pick_release_asset(&release.assets, std::env::consts::OS, std::env::consts::ARCH)
        .ok_or_else(|| {
            LspError::NotFound(format!("{repo} に対応する配布物が見つかりません"))
        })?;

    let tmp = tempfile::tempdir()?;
    let archive_path = tmp.path().join(&asset.name);
    let bytes = client
        .get(&asset.browser_download_url)
        .send()
        .map_err(|err| LspError::Io(format!("ダウンロードに失敗しました: {err}")))?
        .error_for_status()
        .map_err(|err| LspError::Io(format!("ダウンロード応答エラー: {err}")))?
        .bytes()
        .map_err(|err| LspError::Io(err.to_string()))?;
    std::fs::write(&archive_path, &bytes)?;

    let extract_dir = tmp.path().join("extract");
    std::fs::create_dir_all(&extract_dir)?;
    let lower = asset.name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") || lower.ends_with(".tar.xz") {
        let mut cmd = sys::cmd("tar");
        cmd.arg("-xf").arg(&archive_path).arg("-C").arg(&extract_dir);
        run_checked(&mut cmd, "tar")?;
    } else if lower.ends_with(".zip") {
        extract_zip(&archive_path, &extract_dir)?;
    } else if lower.ends_with(".gz") {
        let out_name = if cfg!(windows) {
            format!("{command}.exe")
        } else {
            command.to_owned()
        };
        let out_file = extract_dir.join(out_name);
        let file = std::fs::File::open(&archive_path)?;
        let mut decoder = flate2::read::GzDecoder::new(file);
        let mut writer = std::fs::File::create(&out_file)?;
        std::io::copy(&mut decoder, &mut writer)?;
    } else {
        return Err(LspError::Unsupported(format!(
            "未対応のアーカイブ形式です: {}",
            asset.name
        )));
    }

    let found = find_extracted_binary(&extract_dir, command)
        .ok_or_else(|| LspError::NotFound(format!("{command} が配布物内にありません")))?;

    let multi_file = asset_hint == "clangd" || asset_hint == "lua-language-server";
    if multi_file {
        let dist_dir = bin_dir.join(format!("{asset_hint}-dist"));
        if dist_dir.exists() {
            std::fs::remove_dir_all(&dist_dir)?;
        }
        // Unwrap a single top-level folder if present.
        let src_root = single_subdir(&extract_dir).unwrap_or_else(|| extract_dir.clone());
        copy_dir_all(&src_root, &dist_dir)?;
        let installed = find_extracted_binary(&dist_dir, command)
            .ok_or_else(|| LspError::NotFound(command.to_owned()))?;
        make_executable(&installed)?;
        Ok(installed)
    } else {
        let dest_name = found
            .file_name()
            .ok_or_else(|| LspError::Io("バイナリ名が空です".into()))?;
        let dest = bin_dir.join(dest_name);
        std::fs::copy(&found, &dest)?;
        make_executable(&dest)?;
        Ok(dest)
    }
}

fn extract_zip(archive: &Path, dest: &Path) -> Result<(), LspError> {
    let mut tar_cmd = sys::cmd("tar");
    tar_cmd.arg("-xf").arg(archive).arg("-C").arg(dest);
    if run_checked(&mut tar_cmd, "tar").is_ok() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let mut unzip_cmd = sys::cmd("unzip");
        unzip_cmd.arg("-q").arg(archive).arg("-d").arg(dest);
        return run_checked(&mut unzip_cmd, "unzip");
    }
    #[cfg(not(unix))]
    Err(LspError::Spawn("zip を展開できませんでした".into()))
}

fn single_subdir(dir: &Path) -> Option<PathBuf> {
    let mut entries = std::fs::read_dir(dir).ok()?;
    let first = entries.next()?.ok()?;
    if entries.next().is_some() {
        return None;
    }
    let path = first.path();
    path.is_dir().then_some(path)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), LspError> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn find_extracted_binary(root: &Path, command: &str) -> Option<PathBuf> {
    let names = candidate_names(command);
    for entry in walkdir::WalkDir::new(root).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            return Some(entry.into_path());
        }
    }
    None
}

fn make_executable(path: &Path) -> Result<(), LspError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(perms.mode() | 0o755);
        std::fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn write_exec(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\necho fake-ls 1.0\n").unwrap();
        make_executable(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn resolve_binary_follows_project_then_system_then_managed() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let fake_sys = tempfile::tempdir().unwrap();

        let local_bin = project.path().join(".venv/bin/my-ls");
        let sys_bin = fake_sys.path().join("my-ls");
        let managed_bin = managed_dir(home.path()).join("bin/my-ls");
        let spec = ServerSpec {
            id: "my-ls".into(),
            display_name: "my-ls".into(),
            command: "my-ls".into(),
            args: Vec::new(),
            extensions: vec!["ml".into()],
            language_ids: Default::default(),
            default_language_id: None,
            root_markers: Vec::new(),
            initialization_options: None,
            install: InstallRecipe::GoInstall {
                target: "example.com/my-ls@latest".into(),
            },
        };

        // 3. Only managed exists.
        write_exec(&managed_bin);
        let r = resolve_binary(&spec, Some(project.path()), home.path(), &Location::Native);
        assert_eq!(r.source, ServerSourceKind::Managed);
        assert_eq!(r.path.as_deref(), Some(managed_bin.as_path()));

        // 2. System PATH overrides managed.
        write_exec(&sys_bin);
        let prev_path = std::env::var_os("PATH");
        let new_path = std::env::join_paths(
            std::iter::once(fake_sys.path().to_path_buf())
                .chain(prev_path.iter().flat_map(std::env::split_paths)),
        )
        .unwrap();
        unsafe { std::env::set_var("PATH", new_path) };
        let r = resolve_binary(&spec, Some(project.path()), home.path(), &Location::Native);
        assert_eq!(r.source, ServerSourceKind::SystemPath);
        assert_eq!(r.path.as_deref(), Some(sys_bin.as_path()));

        // 1. Project-local overrides system PATH.
        write_exec(&local_bin);
        let r = resolve_binary(&spec, Some(project.path()), home.path(), &Location::Native);
        assert_eq!(r.source, ServerSourceKind::ProjectLocal);
        assert_eq!(r.path.as_deref(), Some(local_bin.as_path()));

        // Restore PATH.
        match prev_path {
            Some(p) => unsafe { std::env::set_var("PATH", p) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }

    #[test]
    fn pick_release_asset_matches_platform_and_arch() {
        let assets = vec![
            GhAsset {
                name: "zls-linux-x86_64.tar.gz".into(),
                browser_download_url: "https://example.invalid/linux-x64".into(),
            },
            GhAsset {
                name: "zls-macos-aarch64.tar.gz".into(),
                browser_download_url: "https://example.invalid/mac-arm".into(),
            },
            GhAsset {
                name: "zls-windows-x86_64.zip".into(),
                browser_download_url: "https://example.invalid/win-x64".into(),
            },
            GhAsset {
                name: "zls-linux-x86_64.tar.gz.sha256".into(),
                browser_download_url: "https://example.invalid/sha".into(),
            },
        ];
        assert_eq!(
            pick_release_asset(&assets, "linux", "x86_64").map(|a| a.name.as_str()),
            Some("zls-linux-x86_64.tar.gz")
        );
        assert_eq!(
            pick_release_asset(&assets, "macos", "aarch64").map(|a| a.name.as_str()),
            Some("zls-macos-aarch64.tar.gz")
        );
        assert_eq!(
            pick_release_asset(&assets, "windows", "x86_64").map(|a| a.name.as_str()),
            Some("zls-windows-x86_64.zip")
        );
    }

    #[test]
    fn servers_toml_template_created_once_without_overwriting() {
        let home = tempfile::tempdir().unwrap();
        let path = ensure_servers_toml_template(home.path()).unwrap();
        assert!(path.is_file());
        std::fs::write(&path, "# custom").unwrap();
        ensure_servers_toml_template(home.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# custom");
    }
}
