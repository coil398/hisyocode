//! プロバイダーが報告したモデルを、実行場所ごとに保持する。

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent::location::{self, CommandSpec, HostOs, LaunchSpec, Location};
use crate::agent::proc::{ChildProc, ProcLine};
use crate::agent::rpc::{RpcClient, WireStyle};
use crate::provider_login::{self, ProviderLogin};
use crate::{dlog, provider_status, sys};

const TIMEOUT: Duration = Duration::from_secs(20);
const CACHE: &str = "models-cache.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<ModelVariant>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelVariant {
    pub id: String,
    pub effort: Option<String>,
    pub fast: bool,
}

impl Model {
    pub fn matches_id(&self, id: &str) -> bool {
        self.id == id || self.resolved_id.as_deref() == Some(id)
            || self.variants.iter().any(|variant| variant.id == id)
    }

    pub fn variant(&self, id: &str) -> Option<&ModelVariant> {
        self.variants.iter().find(|variant| variant.id == id)
    }

    pub fn variant_for(&self, effort: Option<&str>, fast: bool) -> Option<&ModelVariant> {
        let mut options = self.variants.iter().filter(|variant| variant.effort.as_deref() == effort);
        options.clone().find(|variant| variant.fast == fast).or_else(|| options.next())
    }

    pub fn variant_ids(&self) -> impl Iterator<Item = &str> {
        self.variants.is_empty().then_some(self.id.as_str()).into_iter()
            .chain(self.variants.iter().map(|variant| variant.id.as_str()))
    }

    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() { &self.id } else { &self.name }
    }

    pub fn effort_or_default<'a>(&'a self, chosen: Option<&'a str>) -> Option<&'a str> {
        chosen
            .filter(|chosen| self.efforts.iter().any(|level| level == chosen))
            .or(self.default_effort.as_deref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelState {
    Loading,
    Ready,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelList {
    pub provider: String,
    pub location: Location,
    pub state: ModelState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    pub fetched_at_ms: Option<u64>,
    pub models: Vec<Model>,
}

impl ModelList {
    pub fn failure_label(&self) -> Option<String> {
        self.failure.as_deref().map(|reason| match reason {
            "not_installed" => return match &self.location {
                Location::Native => "この PC には未導入".into(),
                Location::Wsl { distro } => format!("{distro} には未導入"),
            },
            "spawn" => "CLI を起動できない",
            "location" => "実行場所に接続できない",
            "timeout" => "応答がタイムアウト",
            "initialize" => "CLI の初期化に失敗",
            "model_list_response" => "モデル一覧の形式が不明",
            "empty_catalog" => "モデル一覧が空",
            "auth_required" => "CLI にログインが必要",
            "cli_exit" => "CLI が異常終了",
            "stdout" => "CLI の出力を読めない",
            _ => "モデル一覧の取得に失敗",
        }.into())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalog {
    pub revision: u64,
    pub refreshing: bool,
    pub entries: Vec<ModelList>,
}

impl ModelCatalog {
    pub fn get(&self, provider: &str, location: &Location) -> Option<&ModelList> {
        let kind = provider_login::from_name(provider)?;
        self.entries.iter().find(|entry| {
            &entry.location == location && provider_login::from_name(&entry.provider) == Some(kind)
        })
    }

    pub fn display_name<'a>(&'a self, provider: &str, location: &Location, id: &'a str) -> &'a str {
        let find = |entry: &'a ModelList| entry.models.iter().find(|model| model.matches_id(id));
        self.get(provider, location).and_then(find).or_else(|| {
            let provider = provider_login::from_name(provider)?;
            self.entries.iter().filter(|entry| provider_login::from_name(&entry.provider) == Some(provider))
                .find_map(find)
        }).map_or(id, Model::display_name)
    }

    pub fn display_name_for_id<'a>(&'a self, id: &'a str) -> &'a str {
        self.entries.iter().flat_map(|entry| &entry.models)
            .find(|model| model.matches_id(id)).map_or(id, Model::display_name)
    }
}

struct Discovery {
    started: bool,
    catalog: ModelCatalog,
}

static DISCOVERY: Mutex<Discovery> = Mutex::new(Discovery {
    started: false,
    catalog: ModelCatalog {
        revision: 0,
        refreshing: false,
        entries: Vec::new(),
    },
});

fn discovery() -> MutexGuard<'static, Discovery> {
    DISCOVERY.lock().unwrap_or_else(|error| error.into_inner())
}

/// Refresh is explicit for Settings. Other callers only start the initial fetch.
pub fn request_refresh(force: bool) {
    let mut state = discovery();
    if state.catalog.refreshing || (state.started && !force) {
        return;
    }
    let first = !state.started;
    state.started = true;
    state.catalog.refreshing = true;
    state.catalog.revision += 1;
    thread::spawn(move || refresh(first));
}

/// A caller with the current revision needs no replacement snapshot.
pub fn snapshot(after: Option<u64>) -> Option<ModelCatalog> {
    let state = discovery();
    (after != Some(state.catalog.revision)).then(|| state.catalog.clone())
}

fn refresh(first: bool) {
    let home = sys::home_dir();
    if first {
        match load_cache(&home) {
            Ok(entries) => {
                let mut state = discovery();
                state.catalog.entries = entries;
                state.catalog.revision += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => dlog::err("models-cache-load", &error.kind().to_string()),
        }
    }
    let locations = location::list_location_choices(HostOs::current());
    let jobs = {
        let mut state = discovery();
        let mut entries = Vec::new();
        let mut jobs = Vec::new();
        for location in locations {
            for (provider, kind) in provider_status::providers() {
                let mut entry = state
                    .catalog
                    .get(provider, &location)
                    .cloned()
                    .unwrap_or_else(|| ModelList {
                        provider: provider.into(),
                        location: location.clone(),
                        state: ModelState::Loading,
                        failure: None,
                        fetched_at_ms: None,
                        models: Vec::new(),
                    });
                entry.state = ModelState::Loading;
                jobs.push((entries.len(), kind, location.clone()));
                entries.push(entry);
            }
        }
        state.catalog.entries = entries;
        state.catalog.revision += 1;
        jobs
    };

    thread::scope(|scope| {
        for (index, kind, location) in jobs {
            scope.spawn(move || {
                let start = Instant::now();
                let result = fetch(kind, &location);
                let (name, count, reason) = {
                    let mut state = discovery();
                    let entry = &mut state.catalog.entries[index];
                    let reason = match result {
                        Ok(models) => {
                            entry.state = ModelState::Ready;
                            entry.failure = None;
                            entry.fetched_at_ms = Some(epoch_ms());
                            entry.models = models;
                            "ok"
                        }
                        Err(reason) => {
                            entry.state = ModelState::Unavailable;
                            entry.failure = Some(reason.into());
                            if reason == "not_installed" {
                                entry.fetched_at_ms = None;
                                entry.models.clear();
                            }
                            reason
                        }
                    };
                    let fields = (entry.provider.clone(), entry.models.len(), reason);
                    state.catalog.revision += 1;
                    fields
                };
                dlog::kv(
                    "models-fetch",
                    &[
                        ("provider", &name),
                        (
                            "location",
                            match &location {
                                Location::Native => "native",
                                Location::Wsl { distro } => distro,
                            },
                        ),
                        ("model_count", &count.to_string()),
                        ("result", reason),
                        ("elapsed_ms", &start.elapsed().as_millis().to_string()),
                    ],
                );
            });
        }
    });

    let entries = discovery().catalog.entries.clone();
    if let Err(error) = save_cache(&home, &entries) {
        dlog::err("models-cache-save", &error.kind().to_string());
    }
    let mut state = discovery();
    state.catalog.refreshing = false;
    state.catalog.revision += 1;
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn load_cache(home: &Path) -> io::Result<Vec<ModelList>> {
    let raw = fs::read(home.join(".hisyocode").join(CACHE))?;
    serde_json::from_slice(&raw).map_err(io::Error::other)
}

fn save_cache(home: &Path, entries: &[ModelList]) -> io::Result<()> {
    let cached: Vec<_> = entries
        .iter()
        .filter(|entry| entry.fetched_at_ms.is_some())
        .map(|entry| ModelList {
            state: ModelState::Ready,
            failure: None,
            ..entry.clone()
        })
        .collect();
    let dir = home.join(".hisyocode");
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("{CACHE}.{}-{}.tmp", std::process::id(), epoch_ms()));
    let bytes = serde_json::to_vec(&cached).map_err(io::Error::other)?;
    let result = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, dir.join(CACHE)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

type ProbeResult<T> = Result<T, &'static str>;

fn fetch(kind: ProviderLogin, location: &Location) -> ProbeResult<Vec<Model>> {
    use ProviderLogin::*;
    let cli = provider_login::login_cmd(kind);
    if matches!(location, Location::Native) && !provider_login::available(&cli) {
        return Err("not_installed");
    }
    let mut env = vec![
        ("NO_COLOR".into(), "1".into()),
        ("DO_NOT_TRACK".into(), "1".into()),
    ];
    let args: &[&str] = match kind {
        Codex => {
            env.push((
                "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".into(),
                "hisyocode".into(),
            ));
            &["app-server", "-c", "analytics.enabled=false"]
        }
        Claude => {
            env.extend([
                ("CLAUDE_CODE_ENTRYPOINT".into(), "sdk-cli".into()),
                ("DISABLE_TELEMETRY".into(), "1".into()),
                (
                    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
                    "1".into(),
                ),
            ]);
            &[
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--tools",
                "",
                "--setting-sources",
                "user",
            ]
        }
        Devin => &["models", "list", "--format", "json"],
        OpenCode => &["api", "model.list"],
        Agy | Cursor | Grok => &["models"],
    };
    let (program, cwd) = match location {
        Location::Native => (
            cli.program,
            Some(sys::home_dir().to_string_lossy().into_owned()),
        ),
        Location::Wsl { distro } => {
            let path = location::wsl_login_path(distro);
            let mut probe = location::which_launch(distro, cli.official_name, path.as_deref()).map_err(|_| "location")?;
            probe.args.last_mut().ok_or("location")?.push_str(" || true");
            let found = location::capture_wsl(&probe.args).map_err(|_| "location")?;
            if location::parse_command_v(&found).is_none() { return Err("not_installed"); }
            if let Some(path) = path { env.push(("PATH".into(), path)); }
            (cli.official_name.into(), location::wsl_home(distro).ok())
        }
    };
    let args: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
    #[cfg(windows)]
    let (program, args) = if matches!(location, Location::Native) {
        let (path, mut prefix) = provider_login::native_cli(&program).ok_or("spawn")?;
        prefix.extend(args);
        (path.to_string_lossy().into_owned(), prefix)
    } else { (program, args) };
    let mut launch = location::build_launch(
        location,
        &CommandSpec {
            program,
            args,
            cwd,
            env,
        },
        HostOs::current(),
    )
    .map_err(|_| "location")?;

    let mut models = match kind {
        Codex => codex_models(&launch)?,
        Claude => claude_models(&launch)?,
        OpenCode => match cli_output(&launch).and_then(|output| parse_opencode_models(&output)) {
            Ok(models) if !models.is_empty() => models,
            // The v1 CLI has the models subcommand but not the v2 API command.
            _ => {
                let count = launch.args.len();
                launch.args.splice(count - 2.., ["models".into()]);
                parse_cli(kind, &cli_output(&launch)?)?
            }
        },
        _ => {
            let output = cli_output(&launch)?;
            parse_cli(kind, &output)?
        }
    };
    let mut seen = HashSet::new();
    models.retain(|model| !model.id.is_empty() && seen.insert(model.id.clone()));
    if models.is_empty() {
        return Err("empty_catalog");
    }
    Ok(models)
}

fn codex_models(launch: &LaunchSpec) -> ProbeResult<Vec<Model>> {
    let rpc = RpcClient::spawn(launch, WireStyle::Lite).map_err(|_| "spawn")?;
    let deadline = Instant::now() + TIMEOUT;
    crate::agent::codex::handshake(&rpc).map_err(|_| "initialize")?;
    let mut models = Vec::new();
    let mut params = json!({});
    loop {
        let response = rpc
            .request(
                "model/list",
                params,
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|_| "model_list")?;
        let (page, cursor) = parse_codex_models(response)?;
        models.extend(page);
        let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) else {
            return Ok(models);
        };
        if Instant::now() >= deadline {
            return Err("timeout");
        }
        params = json!({"cursor": cursor});
    }
}

fn parse_codex_models(response: Value) -> ProbeResult<(Vec<Model>, Option<String>)> {
    let page: CodexPage = serde_json::from_value(response).map_err(|_| "model_list_response")?;
    let models = page
        .data
        .into_iter()
        .map(|row| Model {
            id: row.model,
            name: row.display_name,
            is_default: row.is_default,
            resolved_id: None,
            efforts: row
                .supported_reasoning_efforts
                .into_iter()
                .map(|choice| choice.reasoning_effort)
                .collect(),
            default_effort: row.default_reasoning_effort,
            variants: Vec::new(),
        })
        .collect();
    Ok((models, page.next_cursor))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexPage {
    data: Vec<CodexModel>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexModel {
    model: String,
    display_name: String,
    is_default: bool,
    #[serde(default)]
    supported_reasoning_efforts: Vec<CodexEffort>,
    default_reasoning_effort: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexEffort {
    reasoning_effort: String,
}

fn claude_models(launch: &LaunchSpec) -> ProbeResult<Vec<Model>> {
    let child = ChildProc::spawn(launch).map_err(|_| "spawn")?;
    let lines = child.take_lines().ok_or("stdout")?;
    child
        .write_line(
            &json!({
                "type": "control_request",
                "request_id": "model-catalog",
                "request": {"subtype": "initialize"}
            })
            .to_string(),
        )
        .map_err(|_| "initialize")?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let ProcLine::Line(line) = read_line(&lines, deadline)? else {
            return Err("initialize");
        };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if message["type"] == "control_response"
            && message["response"]["request_id"] == "model-catalog"
        {
            return parse_claude_models(message);
        }
    }
}

fn parse_claude_models(message: Value) -> ProbeResult<Vec<Model>> {
    let response = &message["response"];
    if response["subtype"] != "success" {
        return Err("initialize");
    }
    let rows: Vec<ClaudeModel> = serde_json::from_value(response["response"]["models"].clone())
        .map_err(|_| "model_list_response")?;
    let default = rows
        .iter()
        .find(|row| row.value == "default")
        .and_then(|row| row.resolved_model.clone());
    Ok(rows
        .into_iter()
        .filter(|row| !row.value.is_empty() && row.value != "default")
        .map(|row| {
            let resolved = row.resolved_model.as_deref().unwrap_or(&row.value);
            let name = row.display_name.as_str();
            Model {
                is_default: default.as_deref() == Some(resolved),
                name: if name.trim().is_empty() {
                    row.value.clone()
                } else {
                    name.into()
                },
                id: row.value,
                resolved_id: row.resolved_model,
                efforts: if row.supports_effort {
                    row.supported_effort_levels
                } else {
                    Vec::new()
                },
                default_effort: None,
                variants: Vec::new(),
            }
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeModel {
    value: String,
    display_name: String,
    resolved_model: Option<String>,
    #[serde(default)]
    supports_effort: bool,
    #[serde(default)]
    supported_effort_levels: Vec<String>,
}

fn read_line(
    lines: &std::sync::mpsc::Receiver<ProcLine>,
    deadline: Instant,
) -> ProbeResult<ProcLine> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or("timeout")?;
    lines.recv_timeout(remaining).map_err(|error| match error {
        std::sync::mpsc::RecvTimeoutError::Timeout => "timeout",
        std::sync::mpsc::RecvTimeoutError::Disconnected => "stdout",
    })
}

fn cli_output(launch: &LaunchSpec) -> ProbeResult<String> {
    let child = ChildProc::spawn(launch).map_err(|_| "spawn")?;
    let lines = child.take_lines().ok_or("stdout")?;
    let mut output = String::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match read_line(&lines, deadline)? {
            ProcLine::Line(line) => {
                output.push_str(&line);
                output.push('\n');
            }
            ProcLine::Oversize { .. } => return Err("model_list_response"),
            ProcLine::Closed { code: Some(0) } => return Ok(output),
            ProcLine::Closed { .. } => {
                let lower = output.to_ascii_lowercase();
                return Err(if ["not logged in", "not authenticated", "login required", "unauthorized"]
                    .iter().any(|needle| lower.contains(needle)) { "auth_required" } else { "cli_exit" });
            }
        }
    }
}

fn parse_cli(kind: ProviderLogin, output: &str) -> ProbeResult<Vec<Model>> {
    use ProviderLogin::*;
    if kind == Devin {
        let catalog: DevinCatalog =
            serde_json::from_str(output).map_err(|_| "model_list_response")?;
        return Ok(catalog.families.into_iter().flat_map(|family| {
            group_variants(family.variants.into_iter().map(move |variant| {
                let name = variant.label;
                let (base, parsed_effort, parsed_fast) = variant_label(&name);
                let effort = variant.effort.as_deref().or(parsed_effort);
                let fast = variant.fast.unwrap_or(parsed_fast);
                let base = if base == name && (effort.is_some() || fast) {
                    family.family_label.as_deref().unwrap_or(base)
                } else {
                    base
                };
                let group = (effort.is_some() || fast || family.family_label.as_deref() == Some(&name))
                    .then(|| base.to_owned());
                let effort = effort.map(str::to_ascii_lowercase);
                (variant.model_uid, name, group, effort, fast)
            }))
        }).collect());
    }
    if kind == Agy {
        return Ok(group_variants(output.lines().filter_map(|line| {
            // Antigravity separates the wire ID and picker label with a tab.
            let (id, name) = line.trim().split_once('\t')?;
            let (base, effort, fast) = variant_label(name);
            let group = (effort.is_some() || fast).then(|| base.to_owned());
            Some((id.into(), name.into(), group, effort.map(str::to_owned), fast))
        })));
    }
    Ok(output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let (id, name, is_default) = match kind {
                OpenCode => {
                    let (provider, model) = line.split_once('/')?;
                    if provider.is_empty() || model.is_empty() || line.contains(char::is_whitespace)
                    {
                        return None;
                    }
                    (line, line, false)
                }
                Cursor => {
                    let (id, name) = line.split_once(" - ")?;
                    let name = name.trim();
                    let suffix = " (default)";
                    (
                        id.trim(),
                        name.strip_suffix(suffix).unwrap_or(name),
                        name.ends_with(suffix),
                    )
                }
                Grok => {
                    let item = line
                        .strip_prefix("* ")
                        .or_else(|| line.strip_prefix("- "))?;
                    let id = item.split_whitespace().next()?;
                    (id, id, item.to_ascii_lowercase().ends_with("(default)"))
                }
                _ => return None,
            };
            Some(Model {
                id: id.into(),
                name: if kind == Grok {
                    name.replace("grok-", "Grok ").replace('-', " ")
                } else {
                    name.into()
                },
                is_default,
                resolved_id: None,
                efforts: Vec::new(),
                default_effort: None,
                variants: Vec::new(),
            })
        })
        .collect())
}

const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

fn variant_label(label: &str) -> (&str, Option<&'static str>, bool) {
    if let Some((base, suffix)) = label.strip_suffix(')').and_then(|label| label.rsplit_once(" (")) {
        let (rest, effort, fast) = effort_suffix(suffix);
        if rest.is_empty() && (effort.is_some() || fast) {
            return (base, effort, fast);
        }
    }
    effort_suffix(label)
}

fn effort_suffix(label: &str) -> (&str, Option<&'static str>, bool) {
    let fast = label == "Fast" || label.ends_with(" Fast");
    let normal = label.strip_suffix(" Fast").unwrap_or(if fast { "" } else { label });
    let thinking = normal.strip_suffix(" Thinking").unwrap_or(normal);
    let (base, last) = thinking.rsplit_once(' ').unwrap_or(("", thinking));
    let effort = if last == "No" && normal != thinking {
        Some("none")
    } else {
        EFFORTS.iter().copied().find(|effort| last.eq_ignore_ascii_case(effort))
    };
    if effort.is_some() {
        (base, effort, fast)
    } else {
        (normal, None, fast)
    }
}

fn group_variants(
    rows: impl IntoIterator<Item = (String, String, Option<String>, Option<String>, bool)>,
) -> Vec<Model> {
    let mut models: Vec<Model> = Vec::new();
    let mut groups = std::collections::HashMap::new();
    for (id, label, base, effort, fast) in rows {
        if let Some(base) = base {
            let index = *groups.entry(base.clone()).or_insert_with(|| {
                let index = models.len();
                models.push(Model {
                    id: id.clone(), name: base, is_default: false, resolved_id: None,
                    efforts: Vec::new(), default_effort: None, variants: Vec::new(),
                });
                index
            });
            let group = &mut models[index];
            if !group.variants.iter().any(|variant| variant.effort == effort && variant.fast == fast) {
                if let Some(effort) = effort.as_ref().filter(|effort| !group.efforts.contains(effort)) {
                    group.efforts.push(effort.clone());
                }
                group.variants.push(ModelVariant { id, effort, fast });
                continue;
            }
        }
        models.push(Model {
            id, name: label, is_default: false, resolved_id: None, efforts: Vec::new(),
            default_effort: None, variants: Vec::new(),
        });
    }
    for model in &mut models {
        if model.variants.len() == 1 && model.variants[0].effort.is_none() && !model.variants[0].fast {
            model.variants.clear();
            continue;
        }
        model.default_effort = model.variants.iter().find_map(|variant| variant.effort.clone());
        model.efforts.sort_by_key(|effort| EFFORTS.iter().position(|level| level == effort).unwrap_or(EFFORTS.len()));
    }
    models
}

fn parse_opencode_models(output: &str) -> ProbeResult<Vec<Model>> {
    let catalog: OpenCodeCatalog =
        serde_json::from_str(output).map_err(|_| "model_list_response")?;
    Ok(catalog
        .data
        .into_iter()
        .map(|model| Model {
            id: format!("{}/{}", model.provider_id, model.id),
            name: model.name,
            is_default: false,
            resolved_id: None,
            efforts: model
                .variants
                .into_iter()
                .map(|variant| variant.id)
                .collect(),
            default_effort: None,
            variants: Vec::new(),
        })
        .collect())
}

#[derive(Deserialize)]
struct OpenCodeCatalog {
    data: Vec<OpenCodeModel>,
}

#[derive(Deserialize)]
struct OpenCodeModel {
    id: String,
    name: String,
    #[serde(rename = "providerID")]
    provider_id: String,
    #[serde(default)]
    variants: Vec<OpenCodeVariant>,
}

#[derive(Deserialize)]
struct OpenCodeVariant {
    id: String,
}

#[derive(Deserialize)]
struct DevinCatalog {
    families: Vec<DevinFamily>,
}

#[derive(Deserialize)]
struct DevinFamily {
    family_label: Option<String>,
    variants: Vec<DevinModel>,
}

#[derive(Deserialize)]
struct DevinModel {
    model_uid: String,
    label: String,
    #[serde(alias = "reasoning_effort")]
    effort: Option<String>,
    #[serde(alias = "is_fast")]
    fast: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_uses_model_slug_not_catalog_id() {
        let data =
            serde_json::from_str(include_str!("../tests/fixtures/models/codex.json")).unwrap();
        let (models, cursor) = parse_codex_models(data).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-6.2-sol");
        assert_eq!(models[0].name, "GPT-6.2-Sol");
        assert!(models[0].is_default);
        assert!(!models[0].efforts.is_empty());
        assert_eq!(models[0].default_effort.as_deref(), Some("low"));
        assert_eq!(models[0].effort_or_default(Some("missing")), Some("low"));
        assert_eq!(cursor, None);
    }

    #[test]
    fn claude_keeps_cli_routes_and_names_the_resolved_models() {
        let data =
            serde_json::from_str(include_str!("../tests/fixtures/models/claude.json")).unwrap();
        let models = parse_claude_models(data).unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "opus");
        assert_eq!(models[0].name, "Opus");
        assert!(models[0].is_default);
        assert!(models[0].efforts.contains(&"xhigh".into()));
        assert_eq!(models[0].effort_or_default(Some("ultra")), None);
        assert_eq!(models[1].id, "claude-fable-5-2[1m]");
        assert!(!models[1].is_default);
    }

    #[test]
    fn opencode_api_keeps_provider_and_variant_ids() {
        let models =
            parse_opencode_models(include_str!("../tests/fixtures/models/opencode-api.json"))
                .unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "opencode/seaglass-alpha-free");
        assert_eq!(models[0].name, "Seaglass Alpha Free");
        assert!(models[0].efforts.contains(&"minimal".into()));
    }

    #[test]
    fn parses_model_cli_outputs() {
        use ProviderLogin::*;
        for (kind, source, count, first, name, is_default) in [
            (
                Agy,
                include_str!("../tests/fixtures/models/agy.txt"),
                3,
                "gemini-4-neon-high",
                "Gemini 4 Neon",
                false,
            ),
            (
                OpenCode,
                include_str!("../tests/fixtures/models/opencode.txt"),
                3,
                "anthropic/claude-fable-5",
                "anthropic/claude-fable-5",
                false,
            ),
            (
                Cursor,
                include_str!("../tests/fixtures/models/cursor.txt"),
                2,
                "auto",
                "Auto",
                true,
            ),
            (
                Grok,
                include_str!("../tests/fixtures/models/grok.txt"),
                2,
                "grok-sample-2",
                "Grok sample 2",
                true,
            ),
            (
                Devin,
                include_str!("../tests/fixtures/models/devin.json"),
                7,
                "adaptive",
                "Adaptive",
                false,
            ),
        ] {
            let models = parse_cli(kind, source).unwrap();
            assert_eq!(models.len(), count, "{kind:?}");
            assert_eq!(models[0].id, first);
            assert_eq!(models[0].name, name);
            assert_eq!(models[0].is_default, is_default);
        }
        assert!(parse_cli(
            Cursor,
            include_str!("../tests/fixtures/models/cursor-unauthenticated.txt")
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn real_antigravity_and_devin_variants_preserve_effort_and_fast_wire_ids() {
        let agy = parse_cli(ProviderLogin::Agy, include_str!("../tests/fixtures/models/agy.txt")).unwrap();
        let neon = &agy[0];
        assert_eq!(neon.efforts, ["low", "medium", "high", "xhigh"]);
        assert_eq!(neon.default_effort.as_deref(), Some("high"));
        assert_eq!(neon.variant_for(Some("xhigh"), false).unwrap().id, "gemini-4-neon-xhigh");
        assert!(neon.matches_id("gemini-4-neon-low"));
        assert_eq!(agy[2].name, "Orchestrator (Neon)");
        assert_eq!(variant_label("Fusion (Claude Fable 5.2 High + SWE-2.1 Medium)"),
            ("Fusion (Claude Fable 5.2 High + SWE-2.1 Medium)", None, false));

        let devin = parse_cli(ProviderLogin::Devin, include_str!("../tests/fixtures/models/devin.json")).unwrap();
        let fable = devin.iter().find(|model| model.name == "Claude Fable 5.2").unwrap();
        assert_eq!(fable.efforts, ["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(fable.variant_for(Some("max"), true).unwrap().id, "claude-fable-5-2-max-fast");
        let astra = devin.iter().find(|model| model.name == "GPT-6.2 Astra").unwrap();
        assert_eq!(astra.variant_for(Some("low"), true).unwrap().id, "gpt-6-2-astra-low-priority");
        assert!(devin.iter().any(|model| model.name == "Claude Opus 4.6 Thinking 1M"));
    }

    #[test]
    fn explicit_devin_effort_and_fast_override_the_label() {
        let models = parse_cli(ProviderLogin::Devin, r#"{
            "families": [{"family_label": "Example", "variants": [
                {"model_uid": "wire-a", "label": "Example High", "effort": "Minimal", "fast": true},
                {"model_uid": "wire-b", "label": "Example", "effort": "Minimal", "fast": false}
            ]}]
        }"#).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].efforts, ["minimal"]);
        assert_eq!(models[0].variant_for(Some("minimal"), true).unwrap().id, "wire-a");
        assert_eq!(models[0].variant_for(Some("minimal"), false).unwrap().id, "wire-b");
    }

    #[test]
    fn cache_keeps_each_location_and_the_last_successful_fetch_time() {
        let home = std::env::temp_dir().join("model-catalog-cache");
        let model = Model {
            id: "opus".into(),
            name: "Claude Opus".into(),
            is_default: true,
            resolved_id: Some("claude-opus-5-5".into()),
            efforts: vec!["high".into()],
            default_effort: Some("high".into()),
            variants: Vec::new(),
        };
        let native = ModelList {
            provider: "Claude".into(),
            location: Location::Native,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(123),
            models: vec![model],
        };
        let wsl = ModelList {
            location: Location::Wsl {
                distro: "Ubuntu".into(),
            },
            state: ModelState::Unavailable,
            failure: None,
            fetched_at_ms: Some(45),
            ..native.clone()
        };
        let unavailable = ModelList {
            provider: "Grok".into(),
            state: ModelState::Unavailable,
            failure: None,
            fetched_at_ms: None,
            models: Vec::new(),
            ..native.clone()
        };
        save_cache(&home, &[native.clone()]).unwrap();
        save_cache(&home, &[native.clone(), wsl.clone(), unavailable]).unwrap();
        let catalog = ModelCatalog {
            entries: load_cache(&home).unwrap(),
            ..ModelCatalog::default()
        };
        assert_eq!(catalog.entries.len(), 2);
        assert_eq!(catalog.get("claude", &Location::Native), Some(&native));
        assert_eq!(
            catalog.get("claude", &wsl.location),
            Some(&ModelList {
                state: ModelState::Ready,
                ..wsl
            })
        );
    }
}
