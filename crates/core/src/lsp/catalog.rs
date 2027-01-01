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
            install: InstallRecipe::RustupComponent {
                component: "rust-analyzer".into(),
                fallback_github_repo: "rust-lang/rust-analyzer".into(),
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
