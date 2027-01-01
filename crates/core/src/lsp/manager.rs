//! Language server detection, provenance-aware binary resolution, and atomic managed installation
//! under `~/.hisyocode/lsp/`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::agent::location::{self, HostOs, Location};
use crate::sys;
use crate::ui_prefs::LspPrefs;

use super::LspError;
use super::catalog::{self, InstallRecipe, ServerSpec};
use super::client::CancelToken;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMethod {
    GitHubRelease,
    Npm,
    GoInstall,
    Rustup,
    UvTool,
    SystemOnly,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LspProvenance {
    ProjectLocal {
        path: PathBuf,
    },
    Managed {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        method: InstallMethod,
    },
    External {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manager: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStage {
    Checking,
    Downloading,
    Extracting,
    Installing,
    Finished,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallProgress {
    pub server_id: String,
    pub stage: InstallStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedManifestEntry {
    pub server_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub installed_at: u64,
    pub binary_rel_path: String,
    pub method: InstallMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedManifest {
    #[serde(default)]
    pub entries: BTreeMap<String, ManagedManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedUpdateInfo {
    pub server_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub checked_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinary {
    pub path: Option<PathBuf>,
    pub source: ServerSourceKind,
    pub provenance: Option<LspProvenance>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<LspProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_available: Option<String>,
}

/// RAII staging directory under `~/.hisyocode/lsp/.staging/<id>-<uuid>/`.
/// Automatically removed on drop (including error and cancellation paths).
pub struct StagingDir {
    path: PathBuf,
}

impl StagingDir {
    pub fn create(base: &Path, server_id: &str) -> Result<Self, LspError> {
        let safe_id: String = server_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let dir = base
            .join(".staging")
            .join(format!("{safe_id}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub fn managed_dir(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("lsp")
}

pub fn manifest_path(home: &Path) -> PathBuf {
    managed_dir(home).join("manifest.json")
}

pub fn servers_toml_path(home: &Path) -> PathBuf {
    managed_dir(home).join("servers.toml")
}

pub fn load_manifest(home: &Path) -> ManagedManifest {
    let Ok(raw) = std::fs::read_to_string(manifest_path(home)) else {
        return ManagedManifest::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_manifest(home: &Path, manifest: &ManagedManifest) -> Result<(), LspError> {
    let dest = manifest_path(home);
    let dir = dest
        .parent()
        .ok_or_else(|| LspError::Io("LSP 管理フォルダを特定できません".into()))?;
    std::fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|err| LspError::Protocol(format!("manifest.json を直列化できません: {err}")))?;
    crate::events::save_atomic(dir, &dest, &bytes)
        .map_err(|err| LspError::Io(err.to_owned()))?;
    Ok(())
}

/// Infer the external package manager name from an executable path.
pub fn infer_external_manager(path: &Path) -> Option<String> {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    if norm.contains("/.rustup/") || norm.contains("/rustup/") {
        Some("rustup".into())
    } else if norm.contains("/opt/homebrew/")
        || norm.contains("/usr/local/cellar/")
        || norm.contains("/home/linuxbrew/")
        || norm.contains("/cellar/")
    {
        Some("Homebrew".into())
    } else if norm.starts_with("/nix/store/")
        || norm.contains("/.nix-profile/")
        || norm.contains("/nix/")
    {
        Some("Nix".into())
    } else if norm.contains("/scoop/") {
        Some("Scoop".into())
    } else if norm.contains("/microsoft/winget/") || norm.contains("/winget/") {
        Some("WinGet".into())
    } else if norm.contains("/.cargo/bin/") {
        Some("Cargo".into())
    } else if norm.contains("/node_modules/")
        || norm.contains("/.npm-global/")
        || norm.contains("/npm/")
        || norm.contains("/pnpm/")
        || norm.contains("/volta/")
        || norm.contains("/.nvm/")
    {
        Some("npm".into())
    } else if norm.contains("/.local/share/uv/") || norm.contains("/uv/tools/") {
        Some("uv".into())
    } else if norm.contains("/go/bin/") {
        Some("go".into())
    } else if norm.starts_with("/usr/bin/")
        || norm.starts_with("/usr/local/bin/")
        || norm.starts_with("/bin/")
        || norm.contains("/windows/system32/")
    {
        Some("OS 標準 PATH".into())
    } else {
        None
    }
}

fn install_method_for_recipe(recipe: &InstallRecipe) -> InstallMethod {
    match recipe {
        InstallRecipe::GitHubRelease { .. } => InstallMethod::GitHubRelease,
        InstallRecipe::NpmManaged { .. } => InstallMethod::Npm,
        InstallRecipe::GoInstall { .. } => InstallMethod::GoInstall,
        InstallRecipe::RustupComponent { .. } => InstallMethod::Rustup,
        InstallRecipe::SystemOnly => InstallMethod::SystemOnly,
    }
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

fn tool_available(name: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        if let Some(path_list) = sys::agent_path() {
            if find_in_path_list(&path_list, name).is_some() {
                return true;
            }
        }
    }
    #[cfg(windows)]
    {
        if crate::providers::provider_login::windows_stdio_program(name).is_some() {
            return true;
        }
    }
    #[cfg(not(windows))]
    {
        if crate::providers::provider_login::program_path(name).is_some() {
            return true;
        }
    }
    false
}

fn is_basedpyright_spec(spec: &ServerSpec) -> bool {
    spec.id == "basedpyright-langserver" || spec.id == "basedpyright"
}

#[cfg(windows)]
const WSL_DETECT_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
struct ToolAvailability {
    npm: bool,
    go: bool,
    uv: bool,
}

impl ToolAvailability {
    fn probe_native() -> Self {
        Self {
            npm: tool_available("npm"),
            go: tool_available("go"),
            uv: tool_available("uv"),
        }
    }
}

#[cfg(windows)]
struct WslBatchProbe {
    at: Instant,
    wsl_home: Option<String>,
    externals: HashMap<String, Option<String>>,
    managed_existing: HashSet<String>,
    queried_commands: HashSet<String>,
    queried_managed: HashSet<String>,
}

#[cfg(not(windows))]
struct WslBatchProbe {
    wsl_home: Option<String>,
    externals: HashMap<String, Option<String>>,
    managed_existing: HashSet<String>,
}

#[cfg(windows)]
fn wsl_detect_cache() -> &'static Mutex<HashMap<String, WslBatchProbe>> {
    static CACHE: OnceLock<Mutex<HashMap<String, WslBatchProbe>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Invalidate cached WSL server-detection results (for all distros when `distro` is `None`).
pub fn invalidate_wsl_detect_cache(distro: Option<&str>) {
    #[cfg(windows)]
    {
        let mut cache = wsl_detect_cache().lock().unwrap_or_else(|e| e.into_inner());
        match distro {
            Some(d) => {
                cache.remove(&d.to_ascii_lowercase());
            }
            None => cache.clear(),
        }
    }
    #[cfg(not(windows))]
    let _ = distro;
}

fn version_probe_cache() -> &'static Mutex<HashMap<(PathBuf, Option<SystemTime>, u64), Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, Option<SystemTime>, u64), Option<String>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_file_or_symlink(path: &Path) -> bool {
    path.is_file()
        || path
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
}

#[cfg(any(windows, test))]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn wsl_managed_rels(spec: &ServerSpec) -> Vec<String> {
    vec![
        format!("npm/{}/node_modules/.bin/{}", spec.id, spec.command),
        format!("go/bin/{}", spec.command),
        format!("uv/bin/{}", spec.command),
        format!("bin/{}", spec.command),
        format!("bin/{}-dist/bin/{}", spec.id, spec.command),
        format!("bin/{}-dist/{}", spec.id, spec.command),
        format!("npm/node_modules/.bin/{}", spec.command),
    ]
}

#[cfg(any(windows, test))]
fn build_wsl_batch_detect_script(commands: &[String], managed_rels: &[String]) -> String {
    let mut script = String::from("printf 'HOME\\t%s\\n' \"$HOME\"\n");
    for cmd in commands {
        let q = shell_quote(cmd);
        script.push_str(&format!(
            "p=$(command -v {q} 2>/dev/null || true)\nprintf 'CMD\\t%s\\t%s\\n' {q} \"$p\"\n"
        ));
    }
    script.push_str("base=\"${HOME%/}/.hisyocode/lsp\"\n");
    for rel in managed_rels {
        let q = shell_quote(rel);
        script.push_str(&format!(
            "if [ -f \"$base/\"{q} ]; then printf 'MGD\\t%s\\n' {q}; fi\n"
        ));
    }
    script
}

#[cfg(any(windows, test))]
fn parse_wsl_batch_detect_output(
    text: &str,
) -> (Option<String>, HashMap<String, Option<String>>, HashSet<String>) {
    let mut wsl_home = None;
    let mut externals = HashMap::new();
    let mut managed_existing = HashSet::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(home) = line.strip_prefix("HOME\t") {
            let trimmed = home.trim();
            if trimmed.starts_with('/') && !trimmed.chars().any(char::is_control) {
                wsl_home = Some(trimmed.to_owned());
            }
        } else if let Some(rest) = line.strip_prefix("CMD\t") {
            if let Some((cmd, path)) = rest.split_once('\t') {
                let p = path.trim();
                externals.insert(
                    cmd.to_owned(),
                    (!p.is_empty() && p.starts_with('/')).then(|| p.to_owned()),
                );
            }
        } else if let Some(rel) = line.strip_prefix("MGD\t") {
            if !rel.is_empty() {
                managed_existing.insert(rel.to_owned());
            }
        }
    }
    (wsl_home, externals, managed_existing)
}

#[cfg(windows)]
fn fetch_wsl_batch_probe(distro: &str, specs: &[ServerSpec]) -> Option<WslBatchProbe> {
    if location::validate_distro(distro).is_err() {
        return None;
    }
    let key = distro.to_ascii_lowercase();
    let mut commands = Vec::new();
    let mut cmd_set = HashSet::new();
    let mut managed_rels = Vec::new();
    let mut rel_set = HashSet::new();
    for spec in specs {
        let cmd_path = Path::new(&spec.command);
        if spec.command.is_empty()
            || cmd_path.is_absolute()
            || spec.command.contains('/')
            || spec.command.contains('\\')
            || spec.command.chars().any(char::is_control)
        {
            continue;
        }
        if cmd_set.insert(spec.command.clone()) {
            commands.push(spec.command.clone());
        }
        if spec.id.is_empty()
            || spec.id.contains('/')
            || spec.id.contains('\\')
            || spec.id.contains("..")
            || spec.id.chars().any(char::is_control)
        {
            continue;
        }
        for rel in wsl_managed_rels(spec) {
            if rel.chars().any(char::is_control) {
                continue;
            }
            if rel_set.insert(rel.clone()) {
                managed_rels.push(rel);
            }
        }
    }
    {
        let cache = wsl_detect_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&key) {
            if entry.at.elapsed() < WSL_DETECT_TTL
                && cmd_set.is_subset(&entry.queried_commands)
                && rel_set.is_subset(&entry.queried_managed)
            {
                return Some(WslBatchProbe {
                    at: entry.at,
                    wsl_home: entry.wsl_home.clone(),
                    externals: entry.externals.clone(),
                    managed_existing: entry.managed_existing.clone(),
                    queried_commands: entry.queried_commands.clone(),
                    queried_managed: entry.queried_managed.clone(),
                });
            }
        }
    }

    let script = build_wsl_batch_detect_script(&commands, &managed_rels);
    let login_path = location::wsl_login_path_cached(distro)
        .or_else(|| location::try_wsl_login_path(distro).ok().flatten());
    let mut args = vec!["-d".to_owned(), distro.to_owned(), "--exec".to_owned()];
    if let Some(path) = login_path {
        args.push("env".to_owned());
        args.push(format!("PATH={path}"));
    }
    args.extend(["/bin/sh".to_owned(), "-c".to_owned(), script]);
    let bytes = location::capture_wsl_with_timeout(&args, Duration::from_secs(5)).ok()?;
    let text = location::decode_wsl_text(&bytes);
    let (wsl_home, externals, managed_existing) = parse_wsl_batch_detect_output(&text);
    if let Some(home) = &wsl_home {
        location::remember_wsl_home(distro, home.clone());
    }
    let probe = WslBatchProbe {
        at: Instant::now(),
        wsl_home: wsl_home.clone(),
        externals: externals.clone(),
        managed_existing: managed_existing.clone(),
        queried_commands: cmd_set.clone(),
        queried_managed: rel_set.clone(),
    };
    wsl_detect_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            key,
            WslBatchProbe {
                at: probe.at,
                wsl_home,
                externals,
                managed_existing,
                queried_commands: cmd_set,
                queried_managed: rel_set,
            },
        );
    Some(probe)
}

#[cfg(not(windows))]
fn fetch_wsl_batch_probe(_distro: &str, _specs: &[ServerSpec]) -> Option<WslBatchProbe> {
    None
}

/// Return a short prerequisite message when a server's installer tool is missing on PATH.
pub fn install_prerequisite_reason(spec: &ServerSpec) -> Option<String> {
    install_prerequisite_reason_with_tools(spec, ToolAvailability::probe_native())
}

fn install_prerequisite_reason_with_tools(
    spec: &ServerSpec,
    tools: ToolAvailability,
) -> Option<String> {
    match &spec.install {
        InstallRecipe::GoInstall { .. } => (!tools.go).then(|| "go が必要".to_owned()),
        InstallRecipe::NpmManaged { .. } => {
            if tools.npm {
                None
            } else if is_basedpyright_spec(spec) {
                (!tools.uv).then(|| "npm または uv が必要".to_owned())
            } else {
                Some("npm が必要".to_owned())
            }
        }
        InstallRecipe::GitHubRelease { .. }
        | InstallRecipe::RustupComponent { .. }
        | InstallRecipe::SystemOnly => None,
    }
}

fn managed_search_dirs(base: &Path, server_id: &str, command: &str) -> Vec<PathBuf> {
    vec![
        base.join("npm").join(server_id).join("node_modules").join(".bin"),
        base.join("go").join("bin"),
        base.join("uv").join("bin"),
        base.join("bin"),
        base.join("bin").join(format!("{server_id}-dist")).join("bin"),
        base.join("bin").join(format!("{server_id}-dist")),
        base.join("bin").join(format!("{command}-dist")).join("bin"),
        base.join("bin").join(format!("{command}-dist")),
        // Compatibility with legacy shared npm/ prefix.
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

/// Resolve a language server binary with default priority (`prefer_managed = false`).
pub fn resolve_binary(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    home: &Path,
    location: &Location,
) -> ResolvedBinary {
    resolve_binary_with_provenance(spec, project_root, home, location, false)
}

/// Resolve a language server binary and report its provenance:
/// 1. Explicit path command (from `.hisyocode/lsp.toml` / `~/.hisyocode/lsp/servers.toml`)
/// 2. `ProjectLocal` (`.venv/{bin,Scripts}`, `node_modules/.bin`)
/// 3. `External` (login PATH), or `Managed` first when `prefer_managed == true`
/// 4. `Managed` (`~/.hisyocode/lsp/{npm/<id>,go/bin,uv/bin,bin}` + legacy `npm/`)
pub fn resolve_binary_with_provenance(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    home: &Path,
    location: &Location,
    prefer_managed: bool,
) -> ResolvedBinary {
    let manifest = load_manifest(home);
    let wsl_probe = match location {
        Location::Wsl { distro } => fetch_wsl_batch_probe(distro, std::slice::from_ref(spec)),
        Location::Native => None,
    };
    resolve_binary_with_context(
        spec,
        project_root,
        home,
        location,
        prefer_managed,
        &manifest,
        wsl_probe.as_ref(),
    )
}

fn resolve_binary_with_context(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    home: &Path,
    location: &Location,
    prefer_managed: bool,
    manifest: &ManagedManifest,
    wsl_probe: Option<&WslBatchProbe>,
) -> ResolvedBinary {
    let managed = managed_dir(home);
    let cmd_path = Path::new(&spec.command);
    if cmd_path.is_absolute() || spec.command.contains('/') || spec.command.contains('\\') {
        if cmd_path.is_file() {
            let (source, provenance) = if cmd_path.starts_with(&managed) {
                let entry = manifest.entries.get(&spec.id);
                (
                    ServerSourceKind::Managed,
                    LspProvenance::Managed {
                        path: cmd_path.to_path_buf(),
                        version: entry.and_then(|e| e.version.clone()),
                        method: entry
                            .map(|e| e.method)
                            .unwrap_or_else(|| install_method_for_recipe(&spec.install)),
                    },
                )
            } else if project_root.is_some_and(|r| cmd_path.starts_with(r)) {
                (
                    ServerSourceKind::ProjectLocal,
                    LspProvenance::ProjectLocal {
                        path: cmd_path.to_path_buf(),
                    },
                )
            } else {
                (
                    ServerSourceKind::SystemPath,
                    LspProvenance::External {
                        path: cmd_path.to_path_buf(),
                        manager: infer_external_manager(cmd_path),
                        version: None,
                    },
                )
            };
            return ResolvedBinary {
                path: Some(cmd_path.to_path_buf()),
                source,
                provenance: Some(provenance),
            };
        }
        return ResolvedBinary {
            path: None,
            source: ServerSourceKind::NotFound,
            provenance: None,
        };
    }

    match location {
        Location::Native => resolve_binary_native(
            spec,
            project_root,
            &managed,
            manifest,
            prefer_managed,
        ),
        Location::Wsl { distro } => {
            resolve_binary_wsl(spec, project_root, distro, prefer_managed, wsl_probe)
        }
    }
}

fn resolve_managed_native(
    spec: &ServerSpec,
    managed: &Path,
    manifest: &ManagedManifest,
) -> Option<ResolvedBinary> {
    let entry = manifest.entries.get(&spec.id);
    if let Some(entry) = entry {
        let candidate = managed.join(&entry.binary_rel_path);
        if candidate.is_file() {
            return Some(ResolvedBinary {
                path: Some(candidate.clone()),
                source: ServerSourceKind::Managed,
                provenance: Some(LspProvenance::Managed {
                    path: candidate,
                    version: entry.version.clone(),
                    method: entry.method,
                }),
            });
        }
    }
    for dir in managed_search_dirs(managed, &spec.id, &spec.command) {
        if let Some(found) = find_in_dir(&dir, &spec.command) {
            return Some(ResolvedBinary {
                path: Some(found.clone()),
                source: ServerSourceKind::Managed,
                provenance: Some(LspProvenance::Managed {
                    path: found,
                    version: entry.and_then(|e| e.version.clone()),
                    method: entry
                        .map(|e| e.method)
                        .unwrap_or_else(|| install_method_for_recipe(&spec.install)),
                }),
            });
        }
    }
    None
}

fn resolve_external_native(spec: &ServerSpec) -> Option<ResolvedBinary> {
    #[cfg(target_os = "macos")]
    {
        if let Some(path_list) = sys::agent_path() {
            if let Some(found) = find_in_path_list(&path_list, &spec.command) {
                return Some(ResolvedBinary {
                    path: Some(found.clone()),
                    source: ServerSourceKind::SystemPath,
                    provenance: Some(LspProvenance::External {
                        manager: infer_external_manager(&found),
                        path: found,
                        version: None,
                    }),
                });
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(found) = crate::providers::provider_login::windows_stdio_program(&spec.command) {
            return Some(ResolvedBinary {
                path: Some(found.clone()),
                source: ServerSourceKind::SystemPath,
                provenance: Some(LspProvenance::External {
                    manager: infer_external_manager(&found),
                    path: found,
                    version: None,
                }),
            });
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(found) = crate::providers::provider_login::program_path(&spec.command) {
            return Some(ResolvedBinary {
                path: Some(found.clone()),
                source: ServerSourceKind::SystemPath,
                provenance: Some(LspProvenance::External {
                    manager: infer_external_manager(&found),
                    path: found,
                    version: None,
                }),
            });
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            let s = path_env.to_string_lossy();
            if let Some(found) = find_in_path_list(&s, &spec.command) {
                return Some(ResolvedBinary {
                    path: Some(found.clone()),
                    source: ServerSourceKind::SystemPath,
                    provenance: Some(LspProvenance::External {
                        manager: infer_external_manager(&found),
                        path: found,
                        version: None,
                    }),
                });
            }
        }
    }
    None
}

fn resolve_binary_native(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    managed: &Path,
    manifest: &ManagedManifest,
    prefer_managed: bool,
) -> ResolvedBinary {
    // Project-local always wins over External/Managed.
    if let Some(root) = project_root {
        for dir in project_local_dirs(root) {
            if let Some(found) = find_in_dir(&dir, &spec.command) {
                return ResolvedBinary {
                    path: Some(found.clone()),
                    source: ServerSourceKind::ProjectLocal,
                    provenance: Some(LspProvenance::ProjectLocal { path: found }),
                };
            }
        }
    }

    if prefer_managed {
        if let Some(m) = resolve_managed_native(spec, managed, manifest) {
            return m;
        }
        if let Some(e) = resolve_external_native(spec) {
            return e;
        }
    } else {
        if let Some(e) = resolve_external_native(spec) {
            return e;
        }
        if let Some(m) = resolve_managed_native(spec, managed, manifest) {
            return m;
        }
    }

    ResolvedBinary {
        path: None,
        source: ServerSourceKind::NotFound,
        provenance: None,
    }
}

fn resolve_managed_wsl(
    spec: &ServerSpec,
    distro: &str,
    wsl_probe: Option<&WslBatchProbe>,
) -> Option<ResolvedBinary> {
    if let Some(probe) = wsl_probe {
        let wsl_home = probe.wsl_home.as_deref()?;
        let wsl_managed = format!("{}/.hisyocode/lsp", wsl_home.trim_end_matches('/'));
        for rel in wsl_managed_rels(spec) {
            if probe.managed_existing.contains(&rel) {
                let path = PathBuf::from(format!("{wsl_managed}/{rel}"));
                return Some(ResolvedBinary {
                    path: Some(path.clone()),
                    source: ServerSourceKind::Managed,
                    provenance: Some(LspProvenance::Managed {
                        path,
                        version: None,
                        method: install_method_for_recipe(&spec.install),
                    }),
                });
            }
        }
        return None;
    }
    let wsl_home = location::wsl_home_cached(distro).ok()?;
    let wsl_managed = format!("{}/.hisyocode/lsp", wsl_home.trim_end_matches('/'));
    for rel in wsl_managed_rels(spec) {
        let linux = format!("{wsl_managed}/{rel}");
        if let Ok(view) = location::windows_view(&linux, distro) {
            // Windows 9P UNC (`\\wsl.localhost\...`) reports `is_file() == false` for Linux
            // relative symlinks created by npm (`node_modules/.bin/* -> ../pkg/...`).
            if is_file_or_symlink(Path::new(&view)) {
                let path = PathBuf::from(linux);
                return Some(ResolvedBinary {
                    path: Some(path.clone()),
                    source: ServerSourceKind::Managed,
                    provenance: Some(LspProvenance::Managed {
                        path,
                        version: None,
                        method: install_method_for_recipe(&spec.install),
                    }),
                });
            }
        }
    }
    None
}

fn resolve_external_wsl(
    spec: &ServerSpec,
    distro: &str,
    wsl_probe: Option<&WslBatchProbe>,
) -> Option<ResolvedBinary> {
    let linux_path = if let Some(probe) = wsl_probe {
        probe.externals.get(&spec.command).and_then(|p| p.clone())?
    } else {
        location::wsl_program_path(distro, &spec.command).ok()??
    };
    let path = PathBuf::from(linux_path);
    Some(ResolvedBinary {
        path: Some(path.clone()),
        source: ServerSourceKind::SystemPath,
        provenance: Some(LspProvenance::External {
            manager: infer_external_manager(&path),
            path,
            version: None,
        }),
    })
}

fn resolve_binary_wsl(
    spec: &ServerSpec,
    project_root: Option<&Path>,
    distro: &str,
    prefer_managed: bool,
    wsl_probe: Option<&WslBatchProbe>,
) -> ResolvedBinary {
    if HostOs::current() != HostOs::Windows {
        return ResolvedBinary {
            path: None,
            source: ServerSourceKind::NotFound,
            provenance: None,
        };
    }

    // Project-local via UNC view.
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
                if is_file_or_symlink(&candidate) {
                    if let Ok(linux) = location::to_location_path(
                        &candidate.to_string_lossy(),
                        &Location::Wsl {
                            distro: distro.to_owned(),
                        },
                        HostOs::Windows,
                        &location::WslPathCfg::default(),
                    ) {
                        let path = PathBuf::from(linux);
                        return ResolvedBinary {
                            path: Some(path.clone()),
                            source: ServerSourceKind::ProjectLocal,
                            provenance: Some(LspProvenance::ProjectLocal { path }),
                        };
                    }
                }
            }
        }
    }

    if prefer_managed {
        if let Some(m) = resolve_managed_wsl(spec, distro, wsl_probe) {
            return m;
        }
        if let Some(e) = resolve_external_wsl(spec, distro, wsl_probe) {
            return e;
        }
    } else {
        if let Some(e) = resolve_external_wsl(spec, distro, wsl_probe) {
            return e;
        }
        if let Some(m) = resolve_managed_wsl(spec, distro, wsl_probe) {
            return m;
        }
    }

    ResolvedBinary {
        path: None,
        source: ServerSourceKind::NotFound,
        provenance: None,
    }
}

pub fn detect_servers(
    home: &Path,
    project_root: Option<&Path>,
    location: &Location,
    disabled_servers: &[String],
) -> Vec<ServerDetection> {
    detect_servers_impl(home, project_root, location, disabled_servers, &BTreeMap::new(), false, false)
}

pub fn detect_servers_with_versions(
    home: &Path,
    project_root: Option<&Path>,
    location: &Location,
    disabled_servers: &[String],
) -> Vec<ServerDetection> {
    detect_servers_impl(home, project_root, location, disabled_servers, &BTreeMap::new(), false, true)
}

pub fn detect_servers_with_prefs(
    home: &Path,
    project_root: Option<&Path>,
    location: &Location,
    prefs: &LspPrefs,
    include_version: bool,
) -> Vec<ServerDetection> {
    detect_servers_impl(
        home,
        project_root,
        location,
        &prefs.disabled_servers,
        &prefs.disabled_project_servers,
        prefs.prefer_managed,
        include_version,
    )
}

fn detect_servers_impl(
    home: &Path,
    project_root: Option<&Path>,
    location: &Location,
    disabled_servers: &[String],
    disabled_project_servers: &BTreeMap<String, Vec<String>>,
    prefer_managed: bool,
    include_version: bool,
) -> Vec<ServerDetection> {
    let specs = catalog::load_catalog(home, project_root);
    let manifest = load_manifest(home);
    let tools = if *location == Location::Native {
        ToolAvailability::probe_native()
    } else {
        ToolAvailability {
            npm: false,
            go: false,
            uv: false,
        }
    };
    let wsl_probe = match location {
        Location::Wsl { distro } => {
            if include_version {
                invalidate_wsl_detect_cache(Some(distro));
            }
            fetch_wsl_batch_probe(distro, &specs)
        }
        Location::Native => None,
    };
    let project_disabled = project_root
        .and_then(|root| disabled_project_servers.get(root.to_string_lossy().as_ref()));
    specs
        .into_iter()
        .map(|spec| {
            let mut resolved = resolve_binary_with_context(
                &spec,
                project_root,
                home,
                location,
                prefer_managed,
                &manifest,
                wsl_probe.as_ref(),
            );
            let installed = resolved.path.is_some();
            let known_version = match &resolved.provenance {
                Some(LspProvenance::Managed { version, .. })
                | Some(LspProvenance::External { version, .. }) => version.clone(),
                _ => None,
            };
            let version = if known_version.is_some()
                && resolved.source == ServerSourceKind::Managed
            {
                known_version
            } else if include_version && *location == Location::Native {
                resolved
                    .path
                    .as_deref()
                    .and_then(probe_server_version)
                    .or(known_version)
            } else {
                known_version
            };
            if let Some(LspProvenance::External { version: v, .. })
            | Some(LspProvenance::Managed { version: v, .. }) = &mut resolved.provenance
            {
                if v.is_none() {
                    *v = version.clone();
                }
            }
            let can_remove =
                resolved.source == ServerSourceKind::Managed && spec.supports_managed_remove();
            let disabled_globally = disabled_servers.iter().any(|id| id == &spec.id);
            let disabled_in_project =
                project_disabled.is_some_and(|list| list.iter().any(|id| id == &spec.id));
            let enabled = !disabled_globally && !disabled_in_project;
            let skip_reason = if !installed && *location == Location::Native {
                install_prerequisite_reason_with_tools(&spec, tools)
            } else {
                None
            };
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
                provenance: resolved.provenance,
                skip_reason,
                update_available: None,
            }
        })
        .collect()
}

pub fn probe_server_version(binary: &Path) -> Option<String> {
    let cache_key = std::fs::metadata(binary).ok().map(|meta| {
        (
            binary.to_path_buf(),
            meta.modified().ok(),
            meta.len(),
        )
    });
    if let Some(key) = &cache_key {
        let cache = version_probe_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.get(key) {
            return cached.clone();
        }
    }
    let result = probe_server_version_uncached(binary);
    if let Some(key) = cache_key {
        version_probe_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
    }
    result
}

fn probe_server_version_uncached(binary: &Path) -> Option<String> {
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

fn emit_progress(
    tx: Option<&async_channel::Sender<InstallProgress>>,
    server_id: &str,
    stage: InstallStage,
    percent: Option<u8>,
    message: Option<String>,
) {
    if let Some(tx) = tx {
        let _ = tx.try_send(InstallProgress {
            server_id: server_id.to_owned(),
            stage,
            percent,
            message,
        });
    }
}

fn check_cancelled(cancel: Option<&CancelToken>) -> Result<(), LspError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        Err(LspError::Cancelled)
    } else {
        Ok(())
    }
}

pub fn install_server(server_id: &str, home: &Path, location: &Location) -> Result<PathBuf, LspError> {
    install_server_with_progress(server_id, home, location, None, None)
}

pub fn update_server(server_id: &str, home: &Path, location: &Location) -> Result<PathBuf, LspError> {
    update_server_with_progress(server_id, home, location, None, None)
}

pub fn install_server_with_progress(
    server_id: &str,
    home: &Path,
    location: &Location,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<PathBuf, LspError> {
    let specs = catalog::load_catalog(home, None);
    let spec = specs
        .into_iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| LspError::NotFound(server_id.to_owned()))?;
    install_or_update(&spec, home, location, false, progress_tx, cancel)
}

pub fn update_server_with_progress(
    server_id: &str,
    home: &Path,
    location: &Location,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<PathBuf, LspError> {
    let specs = catalog::load_catalog(home, None);
    let spec = specs
        .into_iter()
        .find(|s| s.id == server_id)
        .ok_or_else(|| LspError::NotFound(server_id.to_owned()))?;
    install_or_update(&spec, home, location, true, progress_tx, cancel)
}

fn install_or_update(
    spec: &ServerSpec,
    home: &Path,
    location: &Location,
    update: bool,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<PathBuf, LspError> {
    let result = match location {
        Location::Native => install_or_update_native(spec, home, update, progress_tx, cancel),
        Location::Wsl { distro } => install_or_update_wsl(spec, distro, update, progress_tx, cancel),
    };
    match &result {
        Ok(_) => emit_progress(
            progress_tx,
            &spec.id,
            InstallStage::Finished,
            Some(100),
            None,
        ),
        Err(LspError::Cancelled) => emit_progress(
            progress_tx,
            &spec.id,
            InstallStage::Cancelled,
            None,
            Some("キャンセルしました".into()),
        ),
        Err(err) => emit_progress(
            progress_tx,
            &spec.id,
            InstallStage::Failed,
            None,
            Some(err.to_string()),
        ),
    }
    result
}

struct InstallOutcome {
    binary_path: PathBuf,
    version: Option<String>,
    method: InstallMethod,
}

fn record_manifest_entry(
    home: &Path,
    base: &Path,
    server_id: &str,
    outcome: &InstallOutcome,
) -> Result<(), LspError> {
    let rel = outcome
        .binary_path
        .strip_prefix(base)
        .unwrap_or(&outcome.binary_path)
        .to_string_lossy()
        .replace('\\', "/");
    let now = sys::now_ms();
    let mut manifest = load_manifest(home);
    manifest.entries.insert(
        server_id.to_owned(),
        ManagedManifestEntry {
            server_id: server_id.to_owned(),
            version: outcome.version.clone(),
            installed_at: now,
            binary_rel_path: rel,
            method: outcome.method,
            last_checked_at: Some(now),
        },
    );
    save_manifest(home, &manifest)
}

fn install_or_update_native(
    spec: &ServerSpec,
    home: &Path,
    update: bool,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<PathBuf, LspError> {
    let base = managed_dir(home);
    let bin_dir = base.join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    check_cancelled(cancel)?;

    let outcome = match &spec.install {
        InstallRecipe::GitHubRelease { repo, asset_hint } => {
            install_github_release(
                repo,
                asset_hint,
                &spec.id,
                &spec.command,
                &base,
                &bin_dir,
                progress_tx,
                cancel,
            )?
        }
        InstallRecipe::RustupComponent {
            component,
            fallback_github_repo,
        } => {
            if !fallback_github_repo.is_empty() {
                match install_github_release(
                    fallback_github_repo,
                    &spec.id,
                    &spec.id,
                    &spec.command,
                    &base,
                    &bin_dir,
                    progress_tx,
                    cancel,
                ) {
                    Ok(out) => out,
                    Err(LspError::Cancelled) => return Err(LspError::Cancelled),
                    Err(_) if tool_available("rustup") => {
                        emit_progress(
                            progress_tx,
                            &spec.id,
                            InstallStage::Installing,
                            None,
                            Some("rustup で導入中".into()),
                        );
                        run_rustup_component(component, update, cancel)?;
                        let found = resolve_external_native(spec)
                            .and_then(|r| r.path)
                            .ok_or_else(|| LspError::NotFound(spec.command.clone()))?;
                        let version = probe_server_version(&found);
                        InstallOutcome {
                            binary_path: found,
                            version,
                            method: InstallMethod::Rustup,
                        }
                    }
                    Err(err) => return Err(err),
                }
            } else {
                emit_progress(
                    progress_tx,
                    &spec.id,
                    InstallStage::Installing,
                    None,
                    Some("rustup で導入中".into()),
                );
                run_rustup_component(component, update, cancel)?;
                let found = resolve_external_native(spec)
                    .and_then(|r| r.path)
                    .ok_or_else(|| LspError::NotFound(spec.command.clone()))?;
                let version = probe_server_version(&found);
                InstallOutcome {
                    binary_path: found,
                    version,
                    method: InstallMethod::Rustup,
                }
            }
        }
        InstallRecipe::NpmManaged { packages } => {
            install_npm_or_uv_native(spec, packages, &base, update, progress_tx, cancel)?
        }
        InstallRecipe::GoInstall { target } => {
            if !tool_available("go") {
                return Err(LspError::Spawn("go が必要".into()));
            }
            emit_progress(
                progress_tx,
                &spec.id,
                InstallStage::Installing,
                None,
                Some(format!("go install {target}")),
            );
            let staging = StagingDir::create(&base, &spec.id)?;
            let staged_go_bin = staging.path().join("go-bin");
            std::fs::create_dir_all(&staged_go_bin)?;
            let mut cmd = sys::cmd("go");
            cmd.env("GOBIN", &staged_go_bin).args(["install", target]);
            run_checked_cancellable(&mut cmd, "go install", cancel)?;
            let staged_bin = find_in_dir(&staged_go_bin, &spec.command)
                .ok_or_else(|| LspError::NotFound(spec.command.clone()))?;
            let file_name = staged_bin
                .file_name()
                .ok_or_else(|| LspError::Io("バイナリ名が空です".into()))?;
            let dest_dir = base.join("go").join("bin");
            let dest = dest_dir.join(file_name);
            atomic_install_from_staging(&staged_bin, &dest)?;
            make_executable(&dest)?;
            let version = probe_server_version(&dest);
            InstallOutcome {
                binary_path: dest,
                version,
                method: InstallMethod::GoInstall,
            }
        }
        InstallRecipe::SystemOnly => {
            return Err(LspError::Unsupported(format!(
                "{} は OS のパッケージ管理から導入してください",
                spec.display_name
            )));
        }
    };

    if outcome.binary_path.starts_with(&base) {
        record_manifest_entry(home, &base, &spec.id, &outcome)?;
    }
    Ok(outcome.binary_path)
}

fn install_npm_or_uv_native(
    spec: &ServerSpec,
    packages: &[String],
    base: &Path,
    update: bool,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<InstallOutcome, LspError> {
    if !tool_available("npm") {
        if is_basedpyright_spec(spec) && tool_available("uv") {
            return install_uv_tool_native(spec, packages, base, update, progress_tx, cancel);
        }
        let reason = if is_basedpyright_spec(spec) {
            "npm または uv が必要"
        } else {
            "npm が必要"
        };
        return Err(LspError::Spawn(reason.into()));
    }

    emit_progress(
        progress_tx,
        &spec.id,
        InstallStage::Installing,
        None,
        Some("npm install 実行中".into()),
    );
    let staging = StagingDir::create(base, &spec.id)?;
    let staged_prefix = staging.path().join("npm-pkg");
    std::fs::create_dir_all(&staged_prefix)?;

    let mut cmd = sys::cmd("npm");
    cmd.args(["install", "--prefix"])
        .arg(&staged_prefix)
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
    run_checked_cancellable(&mut cmd, "npm install", cancel)?;

    let dest_prefix = base.join("npm").join(&spec.id);
    atomic_install_from_staging(&staged_prefix, &dest_prefix)?;
    let bin_dir = dest_prefix.join("node_modules").join(".bin");
    let installed = find_in_dir(&bin_dir, &spec.command)
        .ok_or_else(|| LspError::NotFound(spec.command.clone()))?;
    let version = read_npm_package_version(&dest_prefix, packages)
        .or_else(|| probe_server_version(&installed));
    Ok(InstallOutcome {
        binary_path: installed,
        version,
        method: InstallMethod::Npm,
    })
}

fn install_uv_tool_native(
    spec: &ServerSpec,
    packages: &[String],
    base: &Path,
    update: bool,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<InstallOutcome, LspError> {
    let pkg = packages
        .first()
        .ok_or_else(|| LspError::Protocol("uv 導入対象パッケージが空です".into()))?;
    let uv_tools_dir = base.join("uv").join("tools");
    let uv_bin_dir = base.join("uv").join("bin");
    std::fs::create_dir_all(&uv_tools_dir)?;
    std::fs::create_dir_all(&uv_bin_dir)?;

    emit_progress(
        progress_tx,
        &spec.id,
        InstallStage::Installing,
        None,
        Some(format!("uv tool install {pkg}")),
    );
    let mut cmd = sys::cmd("uv");
    cmd.env("UV_TOOL_DIR", &uv_tools_dir)
        .env("UV_TOOL_BIN_DIR", &uv_bin_dir)
        .args(["tool", "install"]);
    if update {
        cmd.arg("--upgrade");
    }
    cmd.arg(pkg);
    run_checked_cancellable(&mut cmd, "uv tool install", cancel)?;

    let installed = find_in_dir(&uv_bin_dir, &spec.command)
        .ok_or_else(|| LspError::NotFound(spec.command.clone()))?;
    let version = probe_server_version(&installed);
    Ok(InstallOutcome {
        binary_path: installed,
        version,
        method: InstallMethod::UvTool,
    })
}

fn read_npm_package_version(prefix: &Path, packages: &[String]) -> Option<String> {
    let first = packages.first()?;
    let pkg_name = if let Some(rest) = first.strip_prefix('@') {
        if let Some(idx) = rest.find('@') {
            &first[..idx + 1]
        } else {
            first.as_str()
        }
    } else {
        first.split('@').next().unwrap_or(first.as_str())
    };
    let pkg_json = prefix.join("node_modules").join(pkg_name).join("package.json");
    let raw = std::fs::read_to_string(pkg_json).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val.get("version").and_then(serde_json::Value::as_str).map(str::to_owned)
}

fn install_or_update_wsl(
    spec: &ServerSpec,
    distro: &str,
    update: bool,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<PathBuf, LspError> {
    location::validate_location(
        &Location::Wsl {
            distro: distro.to_owned(),
        },
        HostOs::current(),
    )
    .map_err(|err| LspError::Unsupported(err.to_string()))?;
    check_cancelled(cancel)?;
    let wsl_home = location::wsl_home(distro).map_err(|err| LspError::Spawn(err.to_string()))?;
    let login_path = location::try_wsl_login_path(distro)
        .map_err(|err| LspError::Spawn(err.to_string()))?;
    let base = format!("{}/.hisyocode/lsp", wsl_home.trim_end_matches('/'));
    let go_bin_dir = format!("{base}/go/bin");
    let npm_dir = format!("{base}/npm/{}", spec.id);
    let uv_tools_dir = format!("{base}/uv/tools");
    let uv_bin_dir = format!("{base}/uv/bin");

    let script = match &spec.install {
        InstallRecipe::RustupComponent { component, .. } => {
            if update {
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
            if is_basedpyright_spec(spec) {
                let first_pkg = packages
                    .first()
                    .map(|p| format!("'{}'", p.replace('\'', "'\\''")))
                    .unwrap_or_else(|| "'basedpyright'".to_owned());
                let uv_upgrade = if update { " --upgrade" } else { "" };
                format!(
                    "if command -v npm >/dev/null 2>&1; then \
                       mkdir -p '{npm_dir}' && npm install --prefix '{npm_dir}' --no-audit --no-fund {pkgs}; \
                     elif command -v uv >/dev/null 2>&1; then \
                       mkdir -p '{uv_tools_dir}' '{uv_bin_dir}' && UV_TOOL_DIR='{uv_tools_dir}' UV_TOOL_BIN_DIR='{uv_bin_dir}' uv tool install{uv_upgrade} {first_pkg}; \
                     else \
                       echo 'npm または uv が必要です' >&2; exit 1; \
                     fi"
                )
            } else {
                format!("mkdir -p '{npm_dir}' && npm install --prefix '{npm_dir}' --no-audit --no-fund {pkgs}")
            }
        }
        InstallRecipe::GoInstall { target } => {
            format!("mkdir -p '{go_bin_dir}' && GOBIN='{go_bin_dir}' go install '{target}'")
        }
        InstallRecipe::GitHubRelease { .. } | InstallRecipe::SystemOnly => {
            return Err(LspError::Unsupported(format!(
                "WSL 上での {} 自動導入は未対応です",
                spec.display_name
            )));
        }
    };

    emit_progress(
        progress_tx,
        &spec.id,
        InstallStage::Installing,
        None,
        Some("WSL 上で導入中".into()),
    );
    let mut args = vec!["-d".to_owned(), distro.to_owned(), "--exec".to_owned()];
    if let Some(path) = login_path {
        args.push("env".to_owned());
        args.push(format!("PATH={path}"));
    }
    args.extend(["/bin/sh".to_owned(), "-c".to_owned(), script]);
    let mut cmd = sys::cmd("wsl.exe");
    cmd.args(args);
    run_checked_cancellable(&mut cmd, "WSL LSP 導入", cancel)?;
    invalidate_wsl_detect_cache(Some(distro));

    let probe = fetch_wsl_batch_probe(distro, std::slice::from_ref(spec));
    resolve_binary_wsl(spec, None, distro, true, probe.as_ref())
        .path
        .ok_or_else(|| {
            LspError::NotFound(format!(
                "{} を導入しましたが実行ファイル {} が見つかりませんでした",
                spec.display_name, spec.command
            ))
        })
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
    let canonical_base = base
        .canonicalize()
        .map_err(|err| LspError::Io(err.to_string()))?;

    let mut manifest = load_manifest(home);
    let mut removed = false;

    match &spec.install {
        InstallRecipe::NpmManaged { packages } => {
            let isolated = base.join("npm").join(&spec.id);
            if isolated.exists() {
                remove_dir_checked(&isolated, &canonical_base)?;
                removed = true;
            }
            let legacy_npm_dir = base.join("npm");
            if legacy_npm_dir.join("node_modules").exists() {
                let mut cmd = sys::cmd("npm");
                cmd.args(["uninstall", "--prefix"]).arg(&legacy_npm_dir);
                for pkg in packages {
                    cmd.arg(pkg);
                }
                if run_checked(&mut cmd, "npm uninstall").is_ok() {
                    removed = true;
                }
            }
            let uv_bin = base.join("uv").join("bin");
            if let Some(bin) = find_in_dir(&uv_bin, &spec.command) {
                if tool_available("uv") {
                    let mut cmd = sys::cmd("uv");
                    cmd.env("UV_TOOL_DIR", base.join("uv").join("tools"))
                        .env("UV_TOOL_BIN_DIR", &uv_bin)
                        .args(["tool", "uninstall"])
                        .arg(packages.first().map(String::as_str).unwrap_or(&spec.id));
                    let _ = run_checked(&mut cmd, "uv tool uninstall");
                }
                if bin.exists() {
                    let _ = remove_checked(&bin, &canonical_base);
                }
                removed = true;
            }
        }
        InstallRecipe::GoInstall { .. }
        | InstallRecipe::GitHubRelease { .. }
        | InstallRecipe::RustupComponent { .. } => {
            for dir in [base.join("go").join("bin"), base.join("bin")] {
                if let Some(bin) = find_in_dir(&dir, &spec.command) {
                    remove_checked(&bin, &canonical_base)?;
                    removed = true;
                }
            }
            let bin_dir = base.join("bin");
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
        }
        InstallRecipe::SystemOnly => {
            return Err(LspError::Unsupported(format!(
                "{} はシステム導入のため削除できません",
                spec.display_name
            )));
        }
    }

    if let Some(entry) = manifest.entries.remove(server_id) {
        let entry_path = base.join(&entry.binary_rel_path);
        if entry_path.is_file() {
            let _ = remove_checked(&entry_path, &canonical_base);
            removed = true;
        }
        save_manifest(home, &manifest)?;
    }

    if !removed && !matches!(spec.install, InstallRecipe::NpmManaged { .. }) {
        return Err(LspError::Unsupported(format!(
            "{} は ~/.hisyocode/lsp/ に管理されていません",
            spec.display_name
        )));
    }
    invalidate_wsl_detect_cache(None);
    Ok(())
}

/// Check available updates for all servers recorded in `~/.hisyocode/lsp/manifest.json`.
pub fn check_managed_updates(home: &Path, location: &Location) -> Vec<ManagedUpdateInfo> {
    if *location != Location::Native {
        return Vec::new();
    }
    let mut manifest = load_manifest(home);
    if manifest.entries.is_empty() {
        return Vec::new();
    }
    let specs = catalog::load_catalog(home, None);
    let now = sys::now_ms();
    let mut results = Vec::new();
    let mut dirty = false;
    let mut http_client: Option<reqwest::blocking::Client> = None;

    for (server_id, entry) in &mut manifest.entries {
        let spec = specs.iter().find(|s| &s.id == server_id);
        let Some(spec) = spec else {
            continue;
        };
        let (latest_version, error) = match &spec.install {
            InstallRecipe::GitHubRelease { repo, .. } => {
                match fetch_latest_github_tag_cached(&mut http_client, repo) {
                    Ok(tag) => (Some(tag), None),
                    Err(err) => (None, Some(err.to_string())),
                }
            }
            InstallRecipe::RustupComponent {
                fallback_github_repo,
                ..
            } if !fallback_github_repo.is_empty() => {
                match fetch_latest_github_tag_cached(&mut http_client, fallback_github_repo) {
                    Ok(tag) => (Some(tag), None),
                    Err(err) => (None, Some(err.to_string())),
                }
            }
            InstallRecipe::NpmManaged { packages } => {
                let Some(pkg) = packages.first() else {
                    continue;
                };
                match fetch_latest_npm_version(pkg) {
                    Ok(ver) => (Some(ver), None),
                    Err(err) => (None, Some(err.to_string())),
                }
            }
            InstallRecipe::GoInstall { target } => match fetch_latest_go_version(target) {
                Ok(ver) => (Some(ver), None),
                Err(err) => (None, Some(err.to_string())),
            },
            InstallRecipe::RustupComponent { .. } | InstallRecipe::SystemOnly => continue,
        };
        let update_available = match (&entry.version, &latest_version) {
            (Some(cur), Some(latest)) => is_newer_version(cur, latest),
            (None, Some(_)) => true,
            _ => false,
        };
        entry.last_checked_at = Some(now);
        dirty = true;
        results.push(ManagedUpdateInfo {
            server_id: server_id.clone(),
            current_version: entry.version.clone(),
            latest_version,
            update_available,
            checked_at: now,
            error,
        });
    }

    if dirty {
        let _ = save_manifest(home, &manifest);
    }
    results
}

fn is_newer_version(current: &str, latest: &str) -> bool {
    let cur = current.trim().trim_start_matches('v');
    let lat = latest.trim().trim_start_matches('v');
    if cur == lat {
        return false;
    }
    if let (Ok(cv), Ok(lv)) = (semver::Version::parse(cur), semver::Version::parse(lat)) {
        return lv > cv;
    }
    true
}

fn fetch_latest_github_tag_cached(
    client_slot: &mut Option<reqwest::blocking::Client>,
    repo: &str,
) -> Result<String, LspError> {
    let client = if let Some(c) = client_slot.as_ref() {
        c
    } else {
        let built = reqwest::blocking::Client::builder()
            .user_agent("hisyocode")
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|err| LspError::Io(err.to_string()))?;
        client_slot.insert(built)
    };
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
    release
        .tag_name
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| LspError::Protocol(format!("{repo} の tag_name が空です")))
}

fn fetch_latest_npm_version(pkg: &str) -> Result<String, LspError> {
    if !tool_available("npm") {
        return Err(LspError::Spawn("npm が必要".into()));
    }
    let mut cmd = sys::cmd("npm");
    cmd.args(["view", pkg, "version"]);
    let out = run_output_checked(&mut cmd, "npm view")?;
    let ver = out.trim();
    if ver.is_empty() {
        return Err(LspError::Protocol("npm version が空です".into()));
    }
    Ok(ver.to_owned())
}

fn fetch_latest_go_version(target: &str) -> Result<String, LspError> {
    if !tool_available("go") {
        return Err(LspError::Spawn("go が必要".into()));
    }
    let module = target.split('@').next().unwrap_or(target);
    let mut cmd = sys::cmd("go");
    cmd.args(["list", "-m", "-f", "{{.Version}}", &format!("{module}@latest")]);
    let out = run_output_checked(&mut cmd, "go list")?;
    let ver = out.trim();
    if ver.is_empty() {
        return Err(LspError::Protocol("go version が空です".into()));
    }
    Ok(ver.to_owned())
}

/// Atomically install a staged file or directory into `dest` (swapping via a sibling backup
/// when replacing an existing target).
pub fn atomic_install_from_staging(staging_src: &Path, dest: &Path) -> Result<(), LspError> {
    let parent = dest
        .parent()
        .ok_or_else(|| LspError::Io("配置先ディレクトリを特定できません".into()))?;
    std::fs::create_dir_all(parent)?;
    if staging_src.is_dir() {
        atomic_swap_dir(staging_src, dest)
    } else {
        atomic_swap_file(staging_src, dest)
    }
}

fn atomic_swap_file(src: &Path, dest: &Path) -> Result<(), LspError> {
    let parent = dest
        .parent()
        .ok_or_else(|| LspError::Io("配置先ディレクトリを特定できません".into()))?;
    let backup = dest.exists().then(|| {
        parent.join(format!(
            ".{}.old-{}",
            dest.file_name().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4()
        ))
    });
    if let Some(bak) = &backup {
        std::fs::rename(dest, bak)?;
    }
    let rename_res = std::fs::rename(src, dest).or_else(|_| {
        let tmp = parent.join(format!(
            ".{}.tmp-{}",
            dest.file_name().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4()
        ));
        let copy_res = (|| -> Result<(), LspError> {
            let mut reader = std::fs::File::open(src)?;
            let mut writer = std::fs::File::create(&tmp)?;
            std::io::copy(&mut reader, &mut writer)?;
            writer.sync_all()?;
            drop(writer);
            make_executable(&tmp)?;
            std::fs::rename(&tmp, dest)?;
            Ok(())
        })();
        if copy_res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        copy_res
    });
    if let Err(err) = rename_res {
        if let Some(bak) = &backup {
            let _ = std::fs::rename(bak, dest);
        }
        return Err(err.into());
    }
    if let Some(bak) = &backup {
        let _ = std::fs::remove_file(bak);
    }
    Ok(())
}

fn atomic_swap_dir(src: &Path, dest: &Path) -> Result<(), LspError> {
    let parent = dest
        .parent()
        .ok_or_else(|| LspError::Io("配置先ディレクトリを特定できません".into()))?;
    let backup = dest.exists().then(|| {
        parent.join(format!(
            ".{}.old-{}",
            dest.file_name().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4()
        ))
    });
    if let Some(bak) = &backup {
        std::fs::rename(dest, bak)?;
    }
    let swap_res = std::fs::rename(src, dest).or_else(|_| {
        let tmp = parent.join(format!(
            ".{}.tmp-{}",
            dest.file_name().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4()
        ));
        let copy_res = copy_dir_all(src, &tmp).and_then(|()| {
            std::fs::rename(&tmp, dest)?;
            Ok(())
        });
        if copy_res.is_err() {
            let _ = std::fs::remove_dir_all(&tmp);
        }
        copy_res
    });
    if let Err(err) = swap_res {
        if let Some(bak) = &backup {
            let _ = std::fs::rename(bak, dest);
        }
        return Err(err);
    }
    if let Some(bak) = &backup {
        let _ = std::fs::remove_dir_all(bak);
    }
    Ok(())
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

fn run_rustup_component(
    component: &str,
    update: bool,
    cancel: Option<&CancelToken>,
) -> Result<(), LspError> {
    if update {
        let mut up = sys::cmd("rustup");
        up.args(["update", "--no-self-update"]);
        let _ = run_checked_cancellable(&mut up, "rustup update", cancel);
    }
    let mut cmd = sys::cmd("rustup");
    cmd.args(["component", "add", component]);
    run_checked_cancellable(&mut cmd, "rustup component add", cancel)
}

fn run_output_checked(cmd: &mut std::process::Command, label: &str) -> Result<String, LspError> {
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|err| LspError::Spawn(format!("{label}: {err}")))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let msg = stderr.trim();
    let msg = if msg.is_empty() { stdout.trim() } else { msg };
    let snippet: String = msg.chars().take(240).collect();
    Err(LspError::Spawn(format!("{label} に失敗しました: {snippet}")))
}

fn run_checked(cmd: &mut std::process::Command, label: &str) -> Result<(), LspError> {
    run_output_checked(cmd, label).map(|_| ())
}

fn run_checked_cancellable(
    cmd: &mut std::process::Command,
    label: &str,
    cancel: Option<&CancelToken>,
) -> Result<(), LspError> {
    check_cancelled(cancel)?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| LspError::Spawn(format!("{label}: {err}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_task = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_task = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let status = loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_task.join();
            let _ = stderr_task.join();
            return Err(LspError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_task.join();
                let _ = stderr_task.join();
                return Err(LspError::Spawn(format!("{label}: {err}")));
            }
        }
    };

    let stdout = stdout_task.join().unwrap_or_default();
    let stderr = stderr_task.join().unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    let err_s = String::from_utf8_lossy(&stderr);
    let out_s = String::from_utf8_lossy(&stdout);
    let msg = err_s.trim();
    let msg = if msg.is_empty() { out_s.trim() } else { msg };
    let snippet: String = msg.chars().take(240).collect();
    Err(LspError::Spawn(format!("{label} に失敗しました: {snippet}")))
}

#[derive(Deserialize)]
struct GhRelease {
    #[serde(default)]
    tag_name: Option<String>,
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

#[allow(clippy::too_many_arguments)]
fn install_github_release(
    repo: &str,
    asset_hint: &str,
    server_id: &str,
    command: &str,
    base: &Path,
    bin_dir: &Path,
    progress_tx: Option<&async_channel::Sender<InstallProgress>>,
    cancel: Option<&CancelToken>,
) -> Result<InstallOutcome, LspError> {
    emit_progress(
        progress_tx,
        server_id,
        InstallStage::Checking,
        None,
        Some(format!("{repo} の最新リリースを確認中")),
    );
    check_cancelled(cancel)?;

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
        .ok_or_else(|| LspError::NotFound(format!("{repo} に対応する配布物が見つかりません")))?;

    check_cancelled(cancel)?;
    let staging = StagingDir::create(base, server_id)?;
    let archive_path = staging.path().join(&asset.name);

    emit_progress(
        progress_tx,
        server_id,
        InstallStage::Downloading,
        Some(0),
        Some(asset.name.clone()),
    );
    let mut resp = client
        .get(&asset.browser_download_url)
        .send()
        .map_err(|err| LspError::Io(format!("ダウンロードに失敗しました: {err}")))?
        .error_for_status()
        .map_err(|err| LspError::Io(format!("ダウンロード応答エラー: {err}")))?;

    let total = resp.content_length();
    let mut file = std::fs::File::create(&archive_path)?;
    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let mut last_pct: Option<u8> = Some(0);
    loop {
        check_cancelled(cancel)?;
        let n = resp
            .read(&mut buf)
            .map_err(|err| LspError::Io(format!("ダウンロードに失敗しました: {err}")))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        downloaded = downloaded.saturating_add(n as u64);
        if let Some(total) = total.filter(|&t| t > 0) {
            let pct = ((downloaded.saturating_mul(100)) / total).min(100) as u8;
            if last_pct != Some(pct) {
                last_pct = Some(pct);
                emit_progress(
                    progress_tx,
                    server_id,
                    InstallStage::Downloading,
                    Some(pct),
                    Some(asset.name.clone()),
                );
            }
        }
    }
    file.sync_all()?;
    drop(file);

    check_cancelled(cancel)?;
    emit_progress(
        progress_tx,
        server_id,
        InstallStage::Extracting,
        None,
        Some("展開中".into()),
    );
    let extract_dir = staging.path().join("extract");
    std::fs::create_dir_all(&extract_dir)?;
    let lower = asset.name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") || lower.ends_with(".tar.xz") {
        let mut cmd = sys::cmd("tar");
        cmd.arg("-xf").arg(&archive_path).arg("-C").arg(&extract_dir);
        run_checked_cancellable(&mut cmd, "tar", cancel)?;
    } else if lower.ends_with(".zip") {
        extract_zip(&archive_path, &extract_dir, cancel)?;
    } else if lower.ends_with(".gz") {
        let out_name = if cfg!(windows) {
            format!("{command}.exe")
        } else {
            command.to_owned()
        };
        let out_file = extract_dir.join(out_name);
        let src = std::fs::File::open(&archive_path)?;
        let mut decoder = flate2::read::GzDecoder::new(src);
        let mut writer = std::fs::File::create(&out_file)?;
        let mut gz_buf = [0u8; 64 * 1024];
        loop {
            check_cancelled(cancel)?;
            let n = decoder.read(&mut gz_buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&gz_buf[..n])?;
        }
        writer.sync_all()?;
    } else {
        return Err(LspError::Unsupported(format!(
            "未対応のアーカイブ形式です: {}",
            asset.name
        )));
    }

    let found = find_extracted_binary(&extract_dir, command)
        .ok_or_else(|| LspError::NotFound(format!("{command} が配布物内にありません")))?;

    check_cancelled(cancel)?;
    emit_progress(
        progress_tx,
        server_id,
        InstallStage::Installing,
        None,
        Some("配置中".into()),
    );

    let multi_file = asset_hint == "clangd" || asset_hint == "lua-language-server";
    let binary_path = if multi_file {
        let dist_dir = bin_dir.join(format!("{asset_hint}-dist"));
        let src_root = single_subdir(&extract_dir).unwrap_or_else(|| extract_dir.clone());
        atomic_install_from_staging(&src_root, &dist_dir)?;
        let installed = find_extracted_binary(&dist_dir, command)
            .ok_or_else(|| LspError::NotFound(command.to_owned()))?;
        make_executable(&installed)?;
        installed
    } else {
        let dest_name = found
            .file_name()
            .ok_or_else(|| LspError::Io("バイナリ名が空です".into()))?;
        let dest = bin_dir.join(dest_name);
        make_executable(&found)?;
        atomic_install_from_staging(&found, &dest)?;
        make_executable(&dest)?;
        dest
    };

    let version = release
        .tag_name
        .filter(|t| !t.trim().is_empty())
        .or_else(|| probe_server_version(&binary_path));
    Ok(InstallOutcome {
        binary_path,
        version,
        method: InstallMethod::GitHubRelease,
    })
}

fn extract_zip(archive: &Path, dest: &Path, cancel: Option<&CancelToken>) -> Result<(), LspError> {
    let mut tar_cmd = sys::cmd("tar");
    tar_cmd.arg("-xf").arg(archive).arg("-C").arg(dest);
    match run_checked_cancellable(&mut tar_cmd, "tar", cancel) {
        Ok(()) => return Ok(()),
        Err(LspError::Cancelled) => return Err(LspError::Cancelled),
        Err(_) => {}
    }
    #[cfg(unix)]
    {
        let mut unzip_cmd = sys::cmd("unzip");
        unzip_cmd.arg("-q").arg(archive).arg("-d").arg(dest);
        return run_checked_cancellable(&mut unzip_cmd, "unzip", cancel);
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
    fn resolve_binary_follows_project_then_system_then_managed_and_prefer_managed() {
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
        let r = resolve_binary_with_provenance(
            &spec,
            Some(project.path()),
            home.path(),
            &Location::Native,
            false,
        );
        assert_eq!(r.source, ServerSourceKind::Managed);
        assert_eq!(r.path.as_deref(), Some(managed_bin.as_path()));
        assert!(matches!(
            r.provenance,
            Some(LspProvenance::Managed {
                method: InstallMethod::GoInstall,
                ..
            })
        ));

        // 2. System PATH overrides managed when prefer_managed = false.
        write_exec(&sys_bin);
        let prev_path = std::env::var_os("PATH");
        let new_path = std::env::join_paths(
            std::iter::once(fake_sys.path().to_path_buf())
                .chain(prev_path.iter().flat_map(std::env::split_paths)),
        )
        .unwrap();
        unsafe { std::env::set_var("PATH", new_path) };
        let r = resolve_binary_with_provenance(
            &spec,
            Some(project.path()),
            home.path(),
            &Location::Native,
            false,
        );
        assert_eq!(r.source, ServerSourceKind::SystemPath);
        assert_eq!(r.path.as_deref(), Some(sys_bin.as_path()));
        assert!(matches!(r.provenance, Some(LspProvenance::External { .. })));

        // When prefer_managed = true, Managed beats External.
        let r_pref = resolve_binary_with_provenance(
            &spec,
            Some(project.path()),
            home.path(),
            &Location::Native,
            true,
        );
        assert_eq!(r_pref.source, ServerSourceKind::Managed);
        assert_eq!(r_pref.path.as_deref(), Some(managed_bin.as_path()));

        // 1. Project-local overrides both External and Managed regardless of prefer_managed.
        write_exec(&local_bin);
        for prefer in [false, true] {
            let r = resolve_binary_with_provenance(
                &spec,
                Some(project.path()),
                home.path(),
                &Location::Native,
                prefer,
            );
            assert_eq!(r.source, ServerSourceKind::ProjectLocal);
            assert_eq!(r.path.as_deref(), Some(local_bin.as_path()));
            assert!(matches!(r.provenance, Some(LspProvenance::ProjectLocal { .. })));
        }

        // Restore PATH.
        match prev_path {
            Some(p) => unsafe { std::env::set_var("PATH", p) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }

    #[test]
    fn infer_external_manager_recognizes_common_installers() {
        assert_eq!(
            infer_external_manager(Path::new("/home/u/.rustup/toolchains/stable/bin/rust-analyzer")).as_deref(),
            Some("rustup")
        );
        assert_eq!(
            infer_external_manager(Path::new("/opt/homebrew/bin/gopls")).as_deref(),
            Some("Homebrew")
        );
        assert_eq!(
            infer_external_manager(Path::new("/nix/store/abc-zls/bin/zls")).as_deref(),
            Some("Nix")
        );
        assert_eq!(
            infer_external_manager(Path::new(r"C:\Users\u\scoop\shims\clangd.exe")).as_deref(),
            Some("Scoop")
        );
        assert_eq!(
            infer_external_manager(Path::new(r"C:\Users\u\AppData\Local\Microsoft\WinGet\Packages\x\taplo.exe")).as_deref(),
            Some("WinGet")
        );
        assert_eq!(
            infer_external_manager(Path::new("/home/u/.cargo/bin/taplo")).as_deref(),
            Some("Cargo")
        );
        assert_eq!(
            infer_external_manager(Path::new("/home/u/.npm-global/bin/vtsls")).as_deref(),
            Some("npm")
        );
        assert_eq!(
            infer_external_manager(Path::new("/usr/bin/clangd")).as_deref(),
            Some("OS 標準 PATH")
        );
    }

    #[test]
    fn staging_atomic_install_cleanup_and_manifest_round_trip() {
        let home = tempfile::tempdir().unwrap();
        let base = managed_dir(home.path());
        std::fs::create_dir_all(base.join("bin")).unwrap();

        // Staging dir is removed automatically on drop (failure/cancel simulation).
        let dropped_path = {
            let staging = StagingDir::create(&base, "zls").unwrap();
            let p = staging.path().to_path_buf();
            std::fs::write(p.join("partial.bin"), b"partial").unwrap();
            assert!(p.exists());
            p
        };
        assert!(!dropped_path.exists());

        // Atomic file placement and replacement from staging.
        let dest = base.join("bin/zls");
        {
            let staging = StagingDir::create(&base, "zls").unwrap();
            let src = staging.path().join("zls");
            std::fs::write(&src, b"v1").unwrap();
            atomic_install_from_staging(&src, &dest).unwrap();
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"v1");
        {
            let staging = StagingDir::create(&base, "zls").unwrap();
            let src = staging.path().join("zls");
            std::fs::write(&src, b"v2").unwrap();
            atomic_install_from_staging(&src, &dest).unwrap();
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"v2");

        // Manifest atomic write + read.
        let mut manifest = ManagedManifest::default();
        manifest.entries.insert(
            "zls".into(),
            ManagedManifestEntry {
                server_id: "zls".into(),
                version: Some("0.14.0".into()),
                installed_at: 1_700_000_000_000,
                binary_rel_path: "bin/zls".into(),
                method: InstallMethod::GitHubRelease,
                last_checked_at: Some(1_700_000_001_000),
            },
        );
        save_manifest(home.path(), &manifest).unwrap();
        let loaded = load_manifest(home.path());
        assert_eq!(loaded, manifest);

        // Isolated npm/<server-id>/ layout is discoverable and legacy npm/ remains readable.
        let npm_isolated = base.join("npm/vtsls/node_modules/.bin/vtsls");
        let npm_legacy = base.join("npm/node_modules/.bin/pyright-langserver");
        std::fs::create_dir_all(npm_isolated.parent().unwrap()).unwrap();
        std::fs::write(&npm_isolated, b"vtsls").unwrap();
        std::fs::create_dir_all(npm_legacy.parent().unwrap()).unwrap();
        std::fs::write(&npm_legacy, b"pyright").unwrap();

        let vtsls = catalog::presets().into_iter().find(|s| s.id == "vtsls").unwrap();
        let pyright = catalog::presets().into_iter().find(|s| s.id == "pyright").unwrap();
        assert_eq!(
            resolve_managed_native(&vtsls, &base, &loaded).and_then(|r| r.path),
            Some(npm_isolated)
        );
        assert_eq!(
            resolve_managed_native(&pyright, &base, &loaded).and_then(|r| r.path),
            Some(npm_legacy)
        );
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

    #[cfg(unix)]
    #[test]
    fn wsl_batch_detect_script_finds_commands_and_managed_bins_in_one_call() {
        let fake_home = tempfile::tempdir().unwrap();
        let managed_bin = managed_dir(fake_home.path()).join("bin/my-managed-ls");
        std::fs::create_dir_all(managed_bin.parent().unwrap()).unwrap();
        write_exec(&managed_bin);

        let commands = vec!["sh".to_owned(), "nonexistent-hisyocode-ls-xyz".to_owned()];
        let rels = vec![
            "bin/my-managed-ls".to_owned(),
            "bin/missing-ls".to_owned(),
        ];
        let script = build_wsl_batch_detect_script(&commands, &rels);
        let output = sys::cmd("/bin/sh")
            .env("HOME", fake_home.path())
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success());
        let (home, externals, managed_existing) =
            parse_wsl_batch_detect_output(&String::from_utf8_lossy(&output.stdout));
        assert_eq!(home.as_deref(), fake_home.path().to_str());
        assert!(externals.get("sh").is_some_and(Option::is_some));
        assert_eq!(externals.get("nonexistent-hisyocode-ls-xyz"), Some(&None));
        assert!(managed_existing.contains("bin/my-managed-ls"));
        assert!(!managed_existing.contains("bin/missing-ls"));
    }

    #[cfg(unix)]
    #[test]
    fn probe_server_version_caches_by_path_mtime_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("calls.log");
        let bin = dir.path().join("ver-ls");
        std::fs::write(
            &bin,
            format!("#!/bin/sh\necho x >> '{}'\necho ver-ls 1.2.3\n", counter.display()),
        )
        .unwrap();
        make_executable(&bin).unwrap();

        let v1 = probe_server_version(&bin);
        let v2 = probe_server_version(&bin);
        assert_eq!(v1.as_deref(), Some("ver-ls 1.2.3"));
        assert_eq!(v2, v1);
        let calls = std::fs::read_to_string(&counter).unwrap();
        assert_eq!(calls.lines().count(), 1, "second call must hit cache");
    }

    #[cfg(unix)]
    #[test]
    fn detect_servers_with_versions_prefers_manifest_version_for_managed() {
        let home = tempfile::tempdir().unwrap();
        let counter = home.path().join("ver-calls.log");
        let base = managed_dir(home.path());
        let bin = base.join("bin/zls");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(
            &bin,
            format!("#!/bin/sh\necho x >> '{}'\necho wrong-version\n", counter.display()),
        )
        .unwrap();
        make_executable(&bin).unwrap();

        let mut manifest = ManagedManifest::default();
        manifest.entries.insert(
            "zls".into(),
            ManagedManifestEntry {
                server_id: "zls".into(),
                version: Some("0.15.0".into()),
                installed_at: 1,
                binary_rel_path: "bin/zls".into(),
                method: InstallMethod::GitHubRelease,
                last_checked_at: None,
            },
        );
        save_manifest(home.path(), &manifest).unwrap();

        let detected = detect_servers_impl(
            home.path(),
            None,
            &Location::Native,
            &[],
            &BTreeMap::new(),
            true,
            true,
        );
        let zls = detected.iter().find(|d| d.server_id == "zls").unwrap();
        assert_eq!(zls.version.as_deref(), Some("0.15.0"));
        assert!(!counter.exists(), "manifest version must skip --version spawn");
    }

    #[cfg(unix)]
    #[test]
    fn wsl_batch_detect_script_and_is_file_or_symlink_handle_npm_bin_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir
            .path()
            .join(".hisyocode/lsp/npm/basedpyright-langserver/node_modules/basedpyright");
        let bin_dir = dir
            .path()
            .join(".hisyocode/lsp/npm/basedpyright-langserver/node_modules/.bin");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        let target = pkg_dir.join("langserver.index.js");
        std::fs::write(&target, "#!/usr/bin/env node\n").unwrap();
        let link = bin_dir.join("basedpyright-langserver");
        symlink("../basedpyright/langserver.index.js", &link).unwrap();

        assert!(is_file_or_symlink(&link));
        // Even a broken symlink (mimicking Windows 9P failing to dereference a Linux symlink)
        // must be recognized by `is_file_or_symlink`.
        let broken = bin_dir.join("broken-ls");
        symlink("../nonexistent/entry.js", &broken).unwrap();
        assert!(!broken.is_file());
        assert!(is_file_or_symlink(&broken));

        let rel = "npm/basedpyright-langserver/node_modules/.bin/basedpyright-langserver".to_owned();
        let script = build_wsl_batch_detect_script(&[], std::slice::from_ref(&rel));
        let out = crate::sys::cmd("/bin/sh")
            .env("HOME", dir.path())
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(out.status.success());
        let (_home, _ext, managed) =
            parse_wsl_batch_detect_output(&String::from_utf8_lossy(&out.stdout));
        assert!(managed.contains(&rel));
    }
}
