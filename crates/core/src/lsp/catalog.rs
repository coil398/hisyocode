//! Language server preset catalog and custom TOML override loader.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::LspError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstallRecipe {
    RustupComponent {
        component: String,
        fallback_github_repo: String,
    },
    NpmManaged {
        packages: Vec<String>,
    },
    GoInstall {
        target: String,
    },
    GitHubRelease {
        repo: String,
        asset_hint: String,
    },
    SystemOnly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerSpec {
    pub id: String,
    pub display_name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// File extensions (lowercase, without leading dot).
    #[serde(default)]
    pub extensions: Vec<String>,
    /// Optional mapping from extension to LSP `languageId`.
    #[serde(default)]
    pub language_ids: BTreeMap<String, String>,
    /// Default LSP `languageId` when an extension is not in `language_ids`.
    #[serde(default)]
    pub default_language_id: Option<String>,
    /// Project root markers searched upward from a file.
    #[serde(default)]
    pub root_markers: Vec<String>,
    #[serde(default)]
    pub initialization_options: Option<serde_json::Value>,
    pub install: InstallRecipe,
}

impl ServerSpec {
    pub fn language_id_for_ext(&self, ext: &str) -> Option<String> {
        let lower = ext.to_ascii_lowercase();
        if let Some(id) = self.language_ids.get(&lower) {
            return Some(id.clone());
        }
        if self.extensions.iter().any(|e| e == &lower) {
            return self.default_language_id.clone().or(Some(lower));
        }
        None
    }

    pub fn languages(&self) -> Vec<String> {
        let mut out = Vec::new();
        for ext in &self.extensions {
            let lang = self
                .language_ids
                .get(ext)
                .cloned()
                .or_else(|| self.default_language_id.clone())
                .unwrap_or_else(|| ext.clone());
            if !out.contains(&lang) {
                out.push(lang);
            }
        }
        out
    }

    pub fn can_install(&self) -> bool {
        !matches!(self.install, InstallRecipe::SystemOnly)
    }

    pub fn supports_managed_remove(&self) -> bool {
        matches!(
            self.install,
            InstallRecipe::NpmManaged { .. }
                | InstallRecipe::GoInstall { .. }
                | InstallRecipe::GitHubRelease { .. }
                | InstallRecipe::RustupComponent { .. }
        )
    }
}

fn lang_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(ext, lang)| ((*ext).to_owned(), (*lang).to_owned()))
        .collect()
}

fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

pub fn presets() -> Vec<ServerSpec> {
    let ts_exts = &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];
    let ts_langs = &[
        ("ts", "typescript"),
        ("mts", "typescript"),
        ("cts", "typescript"),
        ("tsx", "typescriptreact"),
        ("js", "javascript"),
        ("mjs", "javascript"),
        ("cjs", "javascript"),
        ("jsx", "javascriptreact"),
    ];
    let ts_markers = &["tsconfig.json", "jsconfig.json", "package.json"];
    let py_markers = &["pyproject.toml", "pyrightconfig.json", "setup.py", "requirements.txt"];
    let cpp_exts = &["c", "h", "cpp", "cc", "cxx", "hpp", "hh", "hxx"];
    let cpp_langs = &[
        ("c", "c"),
        ("h", "c"),
        ("cpp", "cpp"),
        ("cc", "cpp"),
        ("cxx", "cpp"),
        ("hpp", "cpp"),
        ("hh", "cpp"),
        ("hxx", "cpp"),
    ];

    vec![
        ServerSpec {
            id: "rust-analyzer".into(),
            display_name: "rust-analyzer".into(),
            command: "rust-analyzer".into(),
            args: Vec::new(),
            extensions: owned(&["rs"]),
            language_ids: lang_map(&[("rs", "rust")]),
            default_language_id: Some("rust".into()),
            root_markers: owned(&["Cargo.toml", "rust-project.json"]),
            initialization_options: None,
            install: InstallRecipe::GitHubRelease {
                repo: "rust-lang/rust-analyzer".into(),
                asset_hint: "rust-analyzer".into(),
            },
        },
        ServerSpec {
            id: "vtsls".into(),
            display_name: "vtsls".into(),
            command: "vtsls".into(),
            args: owned(&["--stdio"]),
            extensions: owned(ts_exts),
            language_ids: lang_map(ts_langs),
            default_language_id: Some("typescript".into()),
            root_markers: owned(ts_markers),
            initialization_options: None,
            install: InstallRecipe::NpmManaged {
                packages: owned(&["@vtsls/language-server", "typescript"]),
            },
        },
        ServerSpec {
            id: "typescript-language-server".into(),
            display_name: "typescript-language-server".into(),
            command: "typescript-language-server".into(),
            args: owned(&["--stdio"]),
            extensions: owned(ts_exts),
            language_ids: lang_map(ts_langs),
            default_language_id: Some("typescript".into()),
            root_markers: owned(ts_markers),
            initialization_options: None,
            install: InstallRecipe::NpmManaged {
                packages: owned(&["typescript-language-server", "typescript"]),
            },
        },
        ServerSpec {
            id: "gopls".into(),
            display_name: "gopls".into(),
            command: "gopls".into(),
            args: Vec::new(),
            extensions: owned(&["go"]),
            language_ids: lang_map(&[("go", "go")]),
            default_language_id: Some("go".into()),
            root_markers: owned(&["go.work", "go.mod"]),
            initialization_options: None,
            install: InstallRecipe::GoInstall {
                target: "golang.org/x/tools/gopls@latest".into(),
            },
        },
        ServerSpec {
            id: "basedpyright-langserver".into(),
            display_name: "basedpyright".into(),
            command: "basedpyright-langserver".into(),
            args: owned(&["--stdio"]),
            extensions: owned(&["py", "pyi"]),
            language_ids: lang_map(&[("py", "python"), ("pyi", "python")]),
            default_language_id: Some("python".into()),
            root_markers: owned(py_markers),
            initialization_options: None,
            install: InstallRecipe::NpmManaged {
                packages: owned(&["basedpyright"]),
            },
        },
        ServerSpec {
            id: "pyright".into(),
            display_name: "pyright".into(),
            command: "pyright-langserver".into(),
            args: owned(&["--stdio"]),
            extensions: owned(&["py", "pyi"]),
            language_ids: lang_map(&[("py", "python"), ("pyi", "python")]),
            default_language_id: Some("python".into()),
            root_markers: owned(py_markers),
            initialization_options: None,
            install: InstallRecipe::NpmManaged {
                packages: owned(&["pyright"]),
            },
        },
        ServerSpec {
            id: "clangd".into(),
            display_name: "clangd".into(),
            command: "clangd".into(),
            args: owned(&["--background-index"]),
            extensions: owned(cpp_exts),
            language_ids: lang_map(cpp_langs),
            default_language_id: Some("cpp".into()),
            root_markers: owned(&["compile_commands.json", ".clangd", "CMakeLists.txt"]),
            initialization_options: None,
            install: InstallRecipe::GitHubRelease {
                repo: "clangd/clangd".into(),
                asset_hint: "clangd".into(),
            },
        },
        ServerSpec {
            id: "zls".into(),
            display_name: "zls".into(),
            command: "zls".into(),
            args: Vec::new(),
            extensions: owned(&["zig"]),
            language_ids: lang_map(&[("zig", "zig")]),
            default_language_id: Some("zig".into()),
            root_markers: owned(&["build.zig", "build.zig.zon"]),
            initialization_options: None,
            install: InstallRecipe::GitHubRelease {
                repo: "zigtools/zls".into(),
                asset_hint: "zls".into(),
            },
        },
        ServerSpec {
            id: "sourcekit-lsp".into(),
            display_name: "sourcekit-lsp".into(),
            command: "sourcekit-lsp".into(),
            args: Vec::new(),
            extensions: owned(&["swift"]),
            language_ids: lang_map(&[("swift", "swift")]),
            default_language_id: Some("swift".into()),
            root_markers: owned(&["Package.swift"]),
            initialization_options: None,
            install: InstallRecipe::SystemOnly,
        },
        ServerSpec {
            id: "lua-language-server".into(),
            display_name: "lua-language-server".into(),
            command: "lua-language-server".into(),
            args: Vec::new(),
            extensions: owned(&["lua"]),
            language_ids: lang_map(&[("lua", "lua")]),
            default_language_id: Some("lua".into()),
            root_markers: owned(&[".luarc.json", ".luarc.jsonc", ".stylua.toml"]),
            initialization_options: None,
            install: InstallRecipe::GitHubRelease {
                repo: "LuaLS/lua-language-server".into(),
                asset_hint: "lua-language-server".into(),
            },
        },
        ServerSpec {
            id: "taplo".into(),
            display_name: "taplo".into(),
            command: "taplo".into(),
            args: owned(&["lsp", "stdio"]),
            extensions: owned(&["toml"]),
            language_ids: lang_map(&[("toml", "toml")]),
            default_language_id: Some("toml".into()),
            root_markers: owned(&["taplo.toml", ".taplo.toml", "Cargo.toml"]),
            initialization_options: None,
            install: InstallRecipe::GitHubRelease {
                repo: "tamasfe/taplo".into(),
                asset_hint: "taplo".into(),
            },
        },
        ServerSpec {
            id: "vscode-json-language-server".into(),
            display_name: "vscode-json-language-server".into(),
            command: "vscode-json-language-server".into(),
            args: owned(&["--stdio"]),
            extensions: owned(&["json", "jsonc"]),
            language_ids: lang_map(&[("json", "json"), ("jsonc", "jsonc")]),
            default_language_id: Some("json".into()),
            root_markers: owned(&["package.json"]),
            initialization_options: None,
            install: InstallRecipe::NpmManaged {
                packages: owned(&["vscode-langservers-extracted"]),
            },
        },
    ]
}

#[derive(Debug, Default, Deserialize)]
struct CustomCatalogFile {
    #[serde(default)]
    servers: BTreeMap<String, CustomServerOverride>,
}

#[derive(Debug, Default, Deserialize)]
struct CustomServerOverride {
    display_name: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    extensions: Option<Vec<String>>,
    language_id: Option<String>,
    language_ids: Option<BTreeMap<String, String>>,
    root_markers: Option<Vec<String>>,
    initialization_options: Option<toml::Value>,
}

fn apply_override(catalog: &mut Vec<ServerSpec>, id: String, ov: CustomServerOverride) {
    let init_json = ov
        .initialization_options
        .and_then(|v| serde_json::to_value(v).ok());
    if let Some(existing) = catalog.iter_mut().find(|s| s.id == id) {
        if let Some(name) = ov.display_name {
            existing.display_name = name;
        }
        if let Some(cmd) = ov.command {
            existing.command = cmd;
        }
        if let Some(args) = ov.args {
            existing.args = args;
        }
        if let Some(exts) = ov.extensions {
            existing.extensions = exts
                .into_iter()
                .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
                .collect();
        }
        if let Some(lang) = ov.language_id {
            existing.default_language_id = Some(lang);
        }
        if let Some(langs) = ov.language_ids {
            for (k, v) in langs {
                existing
                    .language_ids
                    .insert(k.trim_start_matches('.').to_ascii_lowercase(), v);
            }
        }
        if let Some(markers) = ov.root_markers {
            existing.root_markers = markers;
        }
        if let Some(init) = init_json {
            existing.initialization_options = Some(init);
        }
        return;
    }

    let Some(command) = ov.command else {
        return;
    };
    let extensions = ov
        .extensions
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    let language_ids = ov
        .language_ids
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k.trim_start_matches('.').to_ascii_lowercase(), v))
        .collect();
    catalog.push(ServerSpec {
        display_name: ov.display_name.unwrap_or_else(|| id.clone()),
        id,
        command,
        args: ov.args.unwrap_or_default(),
        extensions,
        language_ids,
        default_language_id: ov.language_id,
        root_markers: ov.root_markers.unwrap_or_default(),
        initialization_options: init_json,
        install: InstallRecipe::SystemOnly,
    });
}

/// Parse global and project TOML overrides on top of the built-in presets.
pub fn load_catalog_toml(
    global_toml: Option<&str>,
    project_toml: Option<&str>,
) -> Result<Vec<ServerSpec>, LspError> {
    let mut catalog = presets();
    for raw in [global_toml, project_toml].into_iter().flatten() {
        let parsed: CustomCatalogFile = toml::from_str(raw)
            .map_err(|err| LspError::Protocol(format!("LSP 設定 TOML を読めません: {err}")))?;
        for (id, ov) in parsed.servers {
            apply_override(&mut catalog, id, ov);
        }
    }
    Ok(catalog)
}

/// Load presets merged with `~/.hisyocode/lsp/servers.toml` and `<project>/.hisyocode/lsp.toml`.
pub fn load_catalog(home: &Path, project_root: Option<&Path>) -> Vec<ServerSpec> {
    let global_path = home.join(".hisyocode").join("lsp").join("servers.toml");
    let global_raw = std::fs::read_to_string(&global_path).ok();
    let project_raw = project_root
        .map(|root| root.join(".hisyocode").join("lsp.toml"))
        .and_then(|path| std::fs::read_to_string(path).ok());
    let mut catalog = presets();
    for (path, raw) in [
        (Some(global_path), global_raw),
        (project_root.map(|r| r.join(".hisyocode").join("lsp.toml")), project_raw),
    ] {
        let Some(raw) = raw else { continue };
        match toml::from_str::<CustomCatalogFile>(&raw) {
            Ok(parsed) => {
                for (id, ov) in parsed.servers {
                    apply_override(&mut catalog, id, ov);
                }
            }
            Err(err) => {
                crate::dlog::kv(
                    "lsp.catalog.parse_err",
                    &[
                        ("path", &path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()),
                        ("err", &err.to_string()),
                    ],
                );
            }
        }
    }
    catalog
}

fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

pub fn candidates_for_path(path: &Path, catalog: &[ServerSpec]) -> Vec<ServerSpec> {
    let Some(ext) = extension_of(path) else {
        return Vec::new();
    };
    catalog
        .iter()
        .filter(|spec| spec.extensions.iter().any(|e| e == &ext))
        .cloned()
        .collect()
}

pub fn language_id_for_path(path: &Path, catalog: &[ServerSpec]) -> Option<String> {
    let ext = extension_of(path)?;
    catalog
        .iter()
        .find_map(|spec| spec.language_id_for_ext(&ext))
}

/// Return true if `server_id` matches a built-in official preset.
pub fn is_official_preset(server_id: &str) -> bool {
    presets().iter().any(|s| s.id == server_id)
}

/// Key stored inside `LspPrefs::approved_project_commands[project_root]`.
pub fn project_command_approval_key(server_id: &str, command: &str) -> String {
    format!("{server_id}:{command}")
}

/// Return the explicit `command` override declared in `<project_root>/.hisyocode/lsp.toml`, if any.
/// Overriding only `enabled`, `args`, or `initialization_options` returns `None`.
pub fn project_command_override(project_root: &Path, server_id: &str) -> Option<String> {
    let path = project_root.join(".hisyocode").join("lsp.toml");
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: CustomCatalogFile = toml::from_str(&raw).ok()?;
    let ov = parsed.servers.get(server_id)?;
    ov.command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
}

/// Return `true` when `<project_root>/.hisyocode/lsp.toml` sets a custom `command` for `spec`
/// that has not yet been approved in `approved`.
pub fn project_command_requires_approval(
    project_root: &Path,
    spec: &ServerSpec,
    approved: &BTreeMap<String, Vec<String>>,
) -> bool {
    let Some(cmd) = project_command_override(project_root, &spec.id) else {
        return false;
    };
    let root_key = project_root.to_string_lossy();
    let expected = project_command_approval_key(&spec.id, &cmd);
    !approved
        .get(root_key.as_ref())
        .is_some_and(|list| list.iter().any(|entry| entry == &expected))
}

fn toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        key.to_owned()
    } else {
        toml::Value::String(key.to_owned()).to_string()
    }
}

fn json_to_toml(value: &serde_json::Value) -> Option<toml::Value> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(toml::Value::Boolean(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(toml::Value::Integer(i))
            } else {
                n.as_f64().map(toml::Value::Float)
            }
        }
        serde_json::Value::String(s) => Some(toml::Value::String(s.clone())),
        serde_json::Value::Array(items) => Some(toml::Value::Array(
            items.iter().filter_map(json_to_toml).collect(),
        )),
        serde_json::Value::Object(map) => {
            let mut table = toml::map::Map::new();
            for (k, v) in map {
                if let Some(tv) = json_to_toml(v) {
                    table.insert(k.clone(), tv);
                }
            }
            Some(toml::Value::Table(table))
        }
    }
}

/// Append a new `[servers.<id>]` entry to a TOML catalog file (preserving existing comments)
/// using atomic write. Fails if the file has invalid TOML or already defines the same server id.
pub fn append_custom_server_to_toml(path: &Path, spec: &ServerSpec) -> Result<(), LspError> {
    let id = spec.id.trim();
    if id.is_empty() {
        return Err(LspError::Protocol("サーバーIDが空です".into()));
    }
    let command = spec.command.trim();
    if command.is_empty() {
        return Err(LspError::Protocol("コマンドが空です".into()));
    }

    let existing = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    if !existing.trim().is_empty() {
        let parsed: toml::Table = toml::from_str(&existing)
            .map_err(|err| LspError::Protocol(format!("既存 TOML を読めません: {err}")))?;
        if parsed
            .get("servers")
            .and_then(toml::Value::as_table)
            .is_some_and(|servers| servers.contains_key(id))
        {
            return Err(LspError::Protocol(format!(
                "同名のサーバーが既に設定されています: {id}"
            )));
        }
    }

    let mut entry = toml::map::Map::new();
    if !spec.display_name.trim().is_empty() {
        entry.insert(
            "display_name".into(),
            toml::Value::String(spec.display_name.trim().to_owned()),
        );
    }
    entry.insert("command".into(), toml::Value::String(command.to_owned()));
    if !spec.args.is_empty() {
        entry.insert(
            "args".into(),
            toml::Value::Array(
                spec.args
                    .iter()
                    .map(|a| toml::Value::String(a.clone()))
                    .collect(),
            ),
        );
    }
    if !spec.extensions.is_empty() {
        entry.insert(
            "extensions".into(),
            toml::Value::Array(
                spec.extensions
                    .iter()
                    .map(|e| toml::Value::String(e.trim_start_matches('.').to_ascii_lowercase()))
                    .collect(),
            ),
        );
    }
    if let Some(lang) = spec
        .default_language_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        entry.insert("language_id".into(), toml::Value::String(lang.to_owned()));
    }
    if !spec.language_ids.is_empty() {
        let mut langs = toml::map::Map::new();
        for (k, v) in &spec.language_ids {
            langs.insert(
                k.trim_start_matches('.').to_ascii_lowercase(),
                toml::Value::String(v.clone()),
            );
        }
        entry.insert("language_ids".into(), toml::Value::Table(langs));
    }
    if !spec.root_markers.is_empty() {
        entry.insert(
            "root_markers".into(),
            toml::Value::Array(
                spec.root_markers
                    .iter()
                    .map(|m| toml::Value::String(m.clone()))
                    .collect(),
            ),
        );
    }
    if let Some(init) = spec.initialization_options.as_ref().and_then(json_to_toml) {
        entry.insert("initialization_options".into(), init);
    }

    let body = toml::to_string(&entry)
        .map_err(|err| LspError::Protocol(format!("TOML 形式に変換できません: {err}")))?;
    let mut updated = existing;
    if !updated.is_empty() {
        if !updated.ends_with('\n') {
            updated.push('\n');
        }
        if !updated.ends_with("\n\n") {
            updated.push('\n');
        }
    }
    updated.push_str(&format!("[servers.{}]\n{body}", toml_key(id)));

    // Verify the merged file parses cleanly before writing.
    toml::from_str::<CustomCatalogFile>(&updated)
        .map_err(|err| LspError::Protocol(format!("生成した TOML が不正です: {err}")))?;

    let dir = path
        .parent()
        .ok_or_else(|| LspError::Io("LSP 設定フォルダを特定できません".into()))?;
    std::fs::create_dir_all(dir)?;
    crate::events::save_atomic(dir, path, updated.as_bytes())
        .map_err(|err| LspError::Io(err.to_owned()))?;
    Ok(())
}

/// Walk upward from `file_path` to `workspace_root` (inclusive) and return the nearest directory
/// containing one of `root_markers`. Falls back to `workspace_root` when no marker matches or
/// when `file_path` is outside `workspace_root`.
pub fn resolve_project_root(
    file_path: &Path,
    workspace_root: &Path,
    root_markers: &[String],
) -> PathBuf {
    let start = if file_path.is_dir() {
        file_path
    } else {
        file_path.parent().unwrap_or(workspace_root)
    };
    if !start.starts_with(workspace_root) {
        return workspace_root.to_path_buf();
    }
    for dir in start.ancestors() {
        if !dir.starts_with(workspace_root) {
            break;
        }
        if root_markers.iter().any(|marker| dir.join(marker).exists()) {
            return dir.to_path_buf();
        }
        if dir == workspace_root {
            break;
        }
    }
    workspace_root.to_path_buf()
}

/// Walk upward from `file` to find the nearest ancestor containing one of `spec.root_markers`
/// (falling back to `.git` or the file's parent directory).
pub fn find_project_root(file: &Path, spec: &ServerSpec) -> Option<PathBuf> {
    let start = if file.is_dir() { file } else { file.parent()? };
    for dir in start.ancestors() {
        if spec.root_markers.iter().any(|marker| dir.join(marker).exists()) {
            return Some(dir.to_path_buf());
        }
    }
    for dir in start.ancestors() {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
    }
    Some(start.to_path_buf())
}
