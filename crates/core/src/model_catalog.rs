//! プロバイダーが報告したモデルを、実行場所ごとに保持する。

use std::collections::{BTreeMap, HashSet};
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
use crate::agent::rpc::{RpcClient, RpcError, WireStyle};
use crate::provider_login::{self, ProviderLogin};
use crate::{dlog, provider_status, sys};

const TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_DELAY: Duration = Duration::from_secs(15);
const AUTO_REFRESH_TTL_MS: u64 = 6 * 60 * 60 * 1_000;
const CACHE: &str = "model-catalog.json";
const CLI_CACHE: &str = "models-cache.json";
const CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_tiers: Vec<crate::agent::CodexSpeed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_labels: BTreeMap<String, String>,
}

/// 思考量の共通ラベル。プロバイダー固有の値は持たない。
pub fn common_effort_label(id: &str) -> Option<&'static str> {
    Some(match id {
        "minimal" => "最小",
        "low" => "低",
        "medium" => "中",
        "high" => "高",
        "xhigh" => "最高",
        "max" => "最大",
        "ultra" => "超高",
        _ => return None,
    })
}

impl Model {
    pub fn matches_id(&self, id: &str) -> bool {
        self.id == id || self.resolved_id.as_deref() == Some(id)
    }

    pub fn effort_label<'a>(&'a self, id: &'a str) -> &'a str {
        common_effort_label(id).unwrap_or_else(|| self.effort_labels.get(id).map_or(id, String::as_str))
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
    fn should_retry(&self) -> bool {
        self.state == ModelState::Unavailable && matches!(self.failure.as_deref(),
            Some("location" | "spawn" | "timeout" | "initialize" | "model_list" |
                "model_list_response" | "empty_catalog" | "cli_exit" | "stdout"))
    }

    pub fn failure_label(&self) -> Option<String> {
        self.failure.as_deref().map(|reason| match reason {
            "not_installed" => return match &self.location {
                Location::Native => "この PC には未導入".into(),
                Location::Wsl { distro } => format!("{distro} には未導入"),
            },
            "spawn" => "CLI を起動できません",
            "location" => "実行場所に接続できません",
            "timeout" => "応答がタイムアウト",
            "initialize" => "CLI の初期化に失敗",
            "model_list" => "CLI からモデル一覧を取得できませんでした",
            "model_list_response" => "モデル一覧の形式を読めません",
            "empty_catalog" => "モデル一覧を取得できませんでした",
            "auth_required" => "CLI にログインが必要",
            "cli_exit" => "CLI が異常終了",
            "stdout" => "CLI の出力を読めません",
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
        let Some(kind) = provider_login::from_name(provider) else {
            return self.entries.iter().find(|entry| &entry.location == location && entry.provider == provider);
        };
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
    pending_force: bool,
    locations_failed: bool,
    catalog: ModelCatalog,
}

impl Discovery {
    fn request(&mut self, force: bool) -> Option<bool> {
        if self.catalog.refreshing {
            self.pending_force |= force;
            return None;
        }
        if self.started && !force {
            return None;
        }
        let first = !self.started;
        self.started = true;
        self.catalog.refreshing = true;
        self.catalog.revision += 1;
        Some(first)
    }

    fn run_refreshes(
        state: &Mutex<Self>, mut first: bool, mut force: bool, mut refresh: impl FnMut(bool, bool),
    ) {
        loop {
            refresh(first, force);
            let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
            // Hand off to the queued refresh without allowing another worker to start.
            force = std::mem::take(&mut state.pending_force);
            state.catalog.refreshing = force;
            state.catalog.revision += 1;
            if !force {
                return;
            }
            first = false;
        }
    }

    fn request_retry(&mut self) -> bool {
        if self.catalog.refreshing
            || !self.locations_failed && !self.catalog.entries.iter().any(ModelList::should_retry)
        {
            return false;
        }
        self.catalog.refreshing = true;
        self.catalog.revision += 1;
        true
    }
}

static DISCOVERY: Mutex<Discovery> = Mutex::new(Discovery {
    started: false,
    pending_force: false,
    locations_failed: false,
    catalog: ModelCatalog {
        revision: 0,
        refreshing: false,
        entries: Vec::new(),
    },
});

fn discovery() -> MutexGuard<'static, Discovery> {
    DISCOVERY.lock().unwrap_or_else(|error| error.into_inner())
}

/// 実機のエージェントへモデルを問い合わせるか。試験では `HISYOCODE_MODEL_DISCOVERY=0` にする。既定は行う。
fn discovery_enabled() -> bool {
    match std::env::var("HISYOCODE_MODEL_DISCOVERY") {
        Ok(value) => {
            let value = value.trim().to_ascii_lowercase();
            !matches!(value.as_str(), "0" | "false" | "off" | "no")
        }
        Err(_) => true,
    }
}

/// Start discovery, or explicitly refresh all providers from Settings.
pub fn request_refresh(force: bool) {
    if !discovery_enabled() {
        return;
    }
    let first = discovery().request(force);
    if let Some(first) = first {
        thread::spawn(move || Discovery::run_refreshes(&DISCOVERY, first, force, |first, force| {
            refresh(first, if force { RefreshMode::Force } else { RefreshMode::Normal });
        }));
        if first {
            thread::spawn(|| loop {
                thread::sleep(RETRY_DELAY);
                let requested = discovery().request_retry();
                if requested {
                    Discovery::run_refreshes(&DISCOVERY, false, false, |first, force| {
                        refresh(first, if force { RefreshMode::Force } else { RefreshMode::Retry });
                    });
                }
            });
        }
    }
}

/// A caller with the current revision needs no replacement snapshot.
pub fn snapshot(after: Option<u64>) -> Option<ModelCatalog> {
    let state = discovery();
    (after != Some(state.catalog.revision)).then(|| state.catalog.clone())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
    Normal,
    Force,
    Retry,
}

impl RefreshMode {
    fn should_probe(self, entry: &ModelList, now_ms: u64) -> bool {
        match self {
            Self::Force => true,
            Self::Retry => entry.state == ModelState::Loading || entry.should_retry(),
            Self::Normal => entry.state != ModelState::Ready || !entry.fetched_at_ms
                .and_then(|fetched| now_ms.checked_sub(fetched))
                .is_some_and(|age| age < AUTO_REFRESH_TTL_MS),
        }
    }
}

fn refresh(first: bool, mode: RefreshMode) {
    let started = Instant::now();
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
    let locations = location::try_list_location_choices(HostOs::current());
    let registered = crate::acp_agents::list(&home);
    let (jobs, skipped) = {
        let mut state = discovery();
        state.locations_failed = matches!(&locations,
            Err(location::LocationError::Timeout | location::LocationError::Spawn(_)));
        prepare_refresh(&mut state.catalog, locations, &registered, mode, epoch_ms())
    };
    let probes = jobs.len();

    thread::scope(|scope| {
        for (index, target, location) in jobs {
            let home = &home;
            scope.spawn(move || {
                let start = Instant::now();
                let result = match target {
                    Target::Provider(kind) => Some(fetch(kind, &location)),
                    Target::DeepSeek => None,
                    Target::Registered(agent) => {
                        Some(crate::agent::acp::AcpAdapter::custom(&agent).discover_models(&location).and_then(finish_catalog))
                    }
                };
                let (name, count, reason) = {
                    let mut state = discovery();
                    let result = result.unwrap_or_else(|| deepseek_models(home));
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

    if probes != 0 {
        let state = discovery();
        if let Err(error) = save_cache(&home, &state.catalog.entries) {
            dlog::err("models-cache-save", &error.kind().to_string());
        }
    }
    dlog::kv("models-refresh", &[
        ("forced", &(mode == RefreshMode::Force).to_string()),
        ("retry", &(mode == RefreshMode::Retry).to_string()),
        ("probes", &probes.to_string()),
        ("fresh_cache", &skipped.to_string()),
        ("elapsed_ms", &started.elapsed().as_millis().to_string()),
    ]);
}

/// モデル一覧を取りに行く相手。
enum Target {
    DeepSeek,
    Provider(ProviderLogin),
    Registered(crate::acp_agents::AcpAgent),
}

fn prepare_refresh(
    catalog: &mut ModelCatalog,
    locations: Result<Vec<Location>, location::LocationError>,
    registered: &[crate::acp_agents::AcpAgent],
    mode: RefreshMode,
    now_ms: u64,
) -> (Vec<(usize, Target, Location)>, usize) {
    let mut entries = Vec::new();
    let mut jobs = Vec::new();
    let keep_wsl = locations.is_err();
    let locations = locations.unwrap_or_else(|error| {
        dlog::err("models-list-locations", &error.to_string());
        vec![Location::Native]
    });
    for location in locations {
        for (provider, kind) in provider_status::providers() {
            // A provider without a model list still needs an installation result per location.
            let provider = if kind == ProviderLogin::Sakana { "sakana" } else { provider };
            let mut entry = catalog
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
            if mode.should_probe(&entry, now_ms) {
                entry.state = ModelState::Loading;
                jobs.push((entries.len(), Target::Provider(kind), location.clone()));
            }
            entries.push(entry);
        }
        let deepseek = catalog.get("deepseek", &location);
        if mode != RefreshMode::Retry || deepseek.is_none() {
            jobs.push((entries.len(), Target::DeepSeek, location.clone()));
        }
        entries.push(deepseek.cloned().unwrap_or_else(|| deepseek_entry(location.clone())));
        // 登録した ACP の AI は、この PC だけで探す。
        if location != Location::Native {
            continue;
        }
        for agent in registered {
            let mut entry = catalog.get(&agent.id, &location).cloned().unwrap_or_else(|| ModelList {
                provider: agent.id.clone(),
                location: location.clone(),
                state: ModelState::Loading,
                failure: None,
                fetched_at_ms: None,
                models: Vec::new(),
            });
            if mode != RefreshMode::Retry || mode.should_probe(&entry, now_ms) {
                entry.state = ModelState::Loading;
                jobs.push((entries.len(), Target::Registered(agent.clone()), location.clone()));
            }
            entries.push(entry);
        }
    }
    let skipped = entries.len() - jobs.len();
    if keep_wsl {
        entries.extend(catalog.entries.drain(..).filter(|entry| {
            matches!(entry.location, Location::Wsl { .. })
        }));
    }
    catalog.entries = entries;
    catalog.revision += 1;
    (jobs, skipped)
}

fn deepseek_entry(location: Location) -> ModelList {
    ModelList {
        provider: "deepseek".into(),
        location,
        state: ModelState::Loading,
        failure: None,
        fetched_at_ms: None,
        models: Vec::new(),
    }
}

fn deepseek_models(home: &Path) -> Result<Vec<Model>, &'static str> {
    crate::deepseek_config::load(home).map(|cfg| cfg.catalog_models_in(home, &Location::Native))
        .map_err(|_| "deepseek_config")
}

/// 設定保存後、CLI のモデル取得を待たずに表示を更新する。
pub fn refresh_deepseek_from_config(home: &Path) {
    let mut state = discovery();
    let result = deepseek_models(home);
    if state.catalog.get("deepseek", &Location::Native).is_none() {
        state.catalog.entries.push(deepseek_entry(Location::Native));
    }
    for entry in state.catalog.entries.iter_mut().filter(|entry| entry.provider == "deepseek") {
        match &result {
            Ok(models) => {
                entry.models.clone_from(models);
                entry.state = ModelState::Ready;
                entry.failure = None;
                entry.fetched_at_ms = Some(epoch_ms());
            }
            Err(reason) => {
                entry.state = ModelState::Unavailable;
                entry.failure = Some((*reason).into());
            }
        }
    }
    state.catalog.revision += 1;
    // 通常の初回モデル取得より先に設定を保存しても、他プロバイダーのキャッシュを残す。
    let mut entries = state.catalog.entries.clone();
    if let Ok(cached) = load_cache(home) {
        for entry in cached {
            if !entries.iter().any(|current| current.provider == entry.provider && current.location == entry.location) {
                entries.push(entry);
            }
        }
    }
    if let Err(error) = save_cache(home, &entries) {
        dlog::err("models-cache-save", &error.kind().to_string());
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn load_cache(home: &Path) -> io::Result<Vec<ModelList>> {
    let dir = home.join(".hisyocode");
    match fs::read(dir.join(CACHE)) {
        Ok(raw) => {
            let mut entries: Vec<ModelList> =
                serde_json::from_slice(&raw).map_err(io::Error::other)?;
            normalize_claude_names(&mut entries);
            Ok(entries)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let raw = fs::read(dir.join(CLI_CACHE))?;
            let mut entries: Vec<ModelList> =
                serde_json::from_slice(&raw).map_err(io::Error::other)?;
            entries.retain(|entry| matches!(
                provider_login::from_name(&entry.provider),
                Some(ProviderLogin::Claude | ProviderLogin::Codex)
            ));
            normalize_claude_names(&mut entries);
            Ok(entries)
        }
        Err(error) => Err(error),
    }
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
    if bytes.len() > CACHE_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "model catalog cache exceeds size limit",
        ));
    }
    let result = fs::write(&tmp, bytes).and_then(|()| fs::rename(&tmp, dir.join(CACHE)));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

type ProbeResult<T> = Result<T, &'static str>;

fn fetch(kind: ProviderLogin, location: &Location) -> ProbeResult<Vec<Model>> {
    use ProviderLogin::*;
    use crate::agent::{acp::AcpAdapter, agy, grok, opencode};

    let acp = match kind {
        Agy => AcpAdapter::new(agy::profile()),
        Cursor => AcpAdapter::cursor(),
        Devin => AcpAdapter::devin(),
        Grok => AcpAdapter::new(grok::profile()),
        OpenCode => AcpAdapter::new(opencode::profile()),
        Sakana => return crate::agent::sakana::program_at(location)
            .map_err(|_| "location")?.map(|_| Vec::new()).ok_or("not_installed"),
        Claude | Codex => return finish_catalog(fetch_non_acp(kind, location)?),
    };
    finish_catalog(acp.discover_models(location)?)
}

fn fetch_non_acp(kind: ProviderLogin, location: &Location) -> ProbeResult<Vec<Model>> {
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
                (crate::mcp_selection::CLAUDE_CONNECTORS.into(), "false".into()),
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
        _ => unreachable!("ACP catalogs use the ACP adapter"),
    };
    let (program, cwd) = match location {
        Location::Native => (
            cli.program,
            Some(sys::home_dir().to_string_lossy().into_owned()),
        ),
        Location::Wsl { distro } => {
            let program = location::wsl_program_path(distro, cli.official_name)
                .map_err(|_| "location")?.ok_or("not_installed")?;
            if let Some(path) = location::wsl_login_path(distro) { env.push(("PATH".into(), path)); }
            (program, location::wsl_home(distro).ok())
        }
    };
    let mut args: Vec<String> = args.iter().map(|arg| (*arg).into()).collect();
    if matches!(kind, Codex) {
        args.extend(crate::agent::codex::SPEED_FEATURE_ARGS.iter().map(|arg| (*arg).to_owned()));
    }
    #[cfg(windows)]
    let (program, args) = if matches!(location, Location::Native) {
        let (path, mut prefix) = provider_login::native_cli(&program).ok_or("spawn")?;
        prefix.extend(args);
        (path.to_string_lossy().into_owned(), prefix)
    } else { (program, args) };
    let launch = location::build_launch(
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

    match kind {
        Codex => codex_models(&launch),
        Claude => claude_models(&launch, &claude_settings(location)),
        _ => unreachable!("ACP catalogs use the ACP adapter"),
    }
}

fn finish_catalog(mut models: Vec<Model>) -> ProbeResult<Vec<Model>> {
    let mut seen = HashSet::new();
    models.retain(|model| !model.id.is_empty() && seen.insert(model.id.clone()));
    if models.is_empty() {
        return Err("empty_catalog");
    }
    Ok(models)
}

fn claude_display_name(name: &str, id: &str, resolved_id: Option<&str>) -> String {
    let versioned = resolved_id
        .and_then(parse_claude_model_version)
        .or_else(|| parse_claude_model_version(id));
    let Some((family, major, minor)) = versioned else {
        return name.to_owned();
    };
    let context = id.ends_with("[1m]") || resolved_id.is_some_and(|id| id.ends_with("[1m]"));
    format!(
        "{family} {major}.{minor}{}",
        if context { " (1M)" } else { "" }
    )
}

fn parse_claude_model_version(id: &str) -> Option<(&'static str, &str, &str)> {
    let id = id.strip_suffix("[1m]").unwrap_or(id);
    let rest = id.strip_prefix("claude-")?;
    for (slug, family) in [
        ("opus", "Opus"),
        ("fable", "Fable"),
        ("sonnet", "Sonnet"),
        ("haiku", "Haiku"),
    ] {
        if let Some(version) = rest.strip_prefix(&format!("{slug}-")) {
            let (major, minor) = version.split_once('-')?;
            if major.bytes().all(|byte| byte.is_ascii_digit())
                && minor.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Some((family, major, minor));
            }
        }
    }
    None
}

fn normalize_claude_names(entries: &mut [ModelList]) {
    for entry in entries.iter_mut().filter(|entry| {
        provider_login::from_name(&entry.provider) == Some(ProviderLogin::Claude)
    }) {
        for model in &mut entry.models {
            model.name =
                claude_display_name(&model.name, &model.id, model.resolved_id.as_deref());
        }
    }
}

fn codex_models(launch: &LaunchSpec) -> ProbeResult<Vec<Model>> {
    let rpc = RpcClient::spawn(launch, WireStyle::Lite).map_err(|_| "spawn")?;
    crate::agent::codex::handshake(&rpc).map_err(|_| "initialize")?;
    codex_model_list(&rpc)
}

pub(crate) fn codex_model_list(rpc: &RpcClient) -> ProbeResult<Vec<Model>> {
    let deadline = Instant::now() + TIMEOUT;
    let mut models = Vec::new();
    let mut params = json!({});
    loop {
        let response = rpc
            .request(
                "model/list",
                params,
                deadline.saturating_duration_since(Instant::now()),
            )
            .map_err(|error| match error {
                RpcError::Timeout => "timeout",
                RpcError::Closed => "cli_exit",
                RpcError::Protocol { .. } => "model_list_response",
                RpcError::Remote { .. } => "model_list",
            })?;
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
            service_tiers: row.service_tiers.iter().filter_map(|tier| crate::agent::CodexSpeed::from_tier_id(&tier.id)).collect(),
            default_effort: row.default_reasoning_effort,
            ..Model::default()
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
    #[serde(default)]
    service_tiers: Vec<CodexServiceTier>,
    default_reasoning_effort: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexServiceTier {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexEffort {
    reasoning_effort: String,
}

/// Claude CLI は既定の思考量を返さない。CLI と同じく利用者の settings.json から読む。
fn claude_settings(location: &Location) -> Value {
    crate::provider_paths::ProviderPaths::resolve(&sys::home_dir(), location)
        .ok()
        .and_then(|paths| std::fs::read(paths.claude().join("settings.json")).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null)
}

/// モデル別の `modelSettings.<id>.effortLevel`、全体の `effortLevel`、どちらも無ければ API の既定 high。
fn claude_default_effort(settings: &Value, resolved: &str, efforts: &[String]) -> Option<String> {
    [&settings["modelSettings"][resolved]["effortLevel"], &settings["effortLevel"]]
        .into_iter()
        .filter_map(Value::as_str)
        .chain(["high"])
        .map(str::to_ascii_lowercase)
        .find(|level| efforts.contains(level))
}

fn claude_models(launch: &LaunchSpec, settings: &Value) -> ProbeResult<Vec<Model>> {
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
            return parse_claude_models(message, settings);
        }
    }
}

fn parse_claude_models(message: Value, settings: &Value) -> ProbeResult<Vec<Model>> {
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
            let efforts = if row.supports_effort {
                row.supported_effort_levels
            } else {
                Vec::new()
            };
            Model {
                default_effort: claude_default_effort(settings, resolved, &efforts),
                efforts,
                is_default: default.as_deref() == Some(resolved),
                name: if name.trim().is_empty() {
                    claude_display_name(&row.value, &row.value, row.resolved_model.as_deref())
                } else {
                    claude_display_name(name, &row.value, row.resolved_model.as_deref())
                },
                id: row.value,
                resolved_id: row.resolved_model,
                ..Model::default()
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
        let data: Value =
            serde_json::from_str(include_str!("../tests/fixtures/models/claude.json")).unwrap();
        let settings = json!({
            "effortLevel": "medium",
            "modelSettings": {"claude-fable-5-2": {"effortLevel": "max"}},
        });
        let models = parse_claude_models(data.clone(), &settings).unwrap();
        assert_eq!(models[0].default_effort.as_deref(), Some("medium"));
        assert_eq!(models[1].default_effort.as_deref(), Some("max"));
        let plain = parse_claude_models(data, &Value::Null).unwrap();
        assert_eq!(plain[0].default_effort.as_deref(), Some("high"));
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "opus");
        assert_eq!(models[0].name, "Opus 5.5");
        assert!(models[0].is_default);
        assert!(models[0].efforts.contains(&"xhigh".into()));
        assert_eq!(models[0].effort_or_default(Some("ultra")), Some("medium"));
        assert_eq!(models[1].id, "claude-fable-5-2[1m]");
        assert_eq!(models[1].name, "Fable 5.2 (1M)");
        assert!(!models[1].is_default);
        assert_eq!(models[2].name, "Sonnet 5.5");
    }

    #[test]
    fn claude_display_names_include_known_versions_and_context_size() {
        assert_eq!(
            claude_display_name("Opus", "opus", Some("claude-opus-5-5")),
            "Opus 5.5"
        );
        assert_eq!(
            claude_display_name("Fable", "claude-fable-5-2[1m]", Some("claude-fable-5-2")),
            "Fable 5.2 (1M)"
        );
        assert_eq!(
            claude_display_name("Sonnet", "sonnet", Some("claude-sonnet-5-5")),
            "Sonnet 5.5"
        );
        assert_eq!(
            claude_display_name("Haiku", "haiku", Some("claude-haiku-5-5")),
            "Haiku 5.5"
        );
        assert_eq!(
            claude_display_name("Custom", "custom-model", Some("claude-custom")),
            "Custom"
        );
    }

    #[test]
    fn cached_claude_names_are_normalized_without_changing_ids() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".hisyocode");
        fs::create_dir(&dir).unwrap();
        let catalog = vec![ModelList {
            provider: "Claude".into(),
            location: Location::Native,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(1),
            models: vec![Model {
                id: "opus".into(),
                name: "Opus".into(),
                resolved_id: Some("claude-opus-5-5".into()),
                ..Model::default()
            }],
        }];
        fs::write(dir.join(CACHE), serde_json::to_vec(&catalog).unwrap()).unwrap();

        let loaded = load_cache(home.path()).unwrap();
        assert_eq!(loaded[0].models[0].name, "Opus 5.5");
        assert_eq!(loaded[0].models[0].id, "opus");
    }

    #[test]
    fn oversized_catalog_does_not_replace_the_existing_cache() {
        let home = tempfile::tempdir().unwrap();
        save_cache(home.path(), &[]).unwrap();
        let cache = home.path().join(".hisyocode").join(CACHE);
        let previous = fs::read(&cache).unwrap();
        let oversized = vec![ModelList {
            provider: "Claude".into(),
            location: Location::Native,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(1),
            models: vec![Model {
                id: "x".repeat(CACHE_MAX_BYTES + 1),
                ..Model::default()
            }],
        }];

        let error = save_cache(home.path(), &oversized).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(cache).unwrap(), previous);
    }

    #[test]
    fn claude_alias_keeps_its_id_and_resolves_to_the_versioned_label() {
        let catalog = ModelCatalog {
            entries: vec![ModelList {
                provider: "Claude".into(),
                location: Location::Native,
                state: ModelState::Ready,
                failure: None,
                fetched_at_ms: Some(1),
                models: vec![Model {
                    id: "opus".into(),
                    name: claude_display_name("Opus", "opus", Some("claude-opus-5-5")),
                    resolved_id: Some("claude-opus-5-5".into()),
                    ..Model::default()
                }],
            }],
            ..ModelCatalog::default()
        };
        assert_eq!(
            catalog.display_name("Claude", &Location::Native, "opus"),
            "Opus 5.5"
        );
        assert_eq!(catalog.entries[0].models[0].id, "opus");
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires installed ACP providers"]
    fn installed_acp_catalogs() {
        for provider in [ProviderLogin::Agy, ProviderLogin::Cursor, ProviderLogin::Devin,
            ProviderLogin::Grok, ProviderLogin::OpenCode] {
            let start = Instant::now();
            match fetch(provider, &Location::Native) {
                Ok(models) => {
                    let with_effort = models.iter().filter(|model| !model.efforts.is_empty()).count();
                    println!("{provider:?} models={} with_effort={with_effort} elapsed_ms={}",
                        models.len(), start.elapsed().as_millis());
                    for model in models.iter().filter(|model| model.is_default)
                        .chain(models.iter().filter(|model| !model.is_default)).take(4) {
                        let efforts: Vec<_> = model.efforts.iter()
                            .map(|id| (id.as_str(), model.effort_label(id))).collect();
                        println!("  {} {efforts:?} default_effort={:?}", model.id, model.default_effort);
                    }
                }
                Err(reason) => println!("{provider:?} result={reason} elapsed_ms={}", start.elapsed().as_millis()),
            }
        }
    }

    #[test]
    fn existing_cli_cache_is_reused_for_claude_and_codex() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".hisyocode");
        fs::create_dir(&dir).unwrap();
        let former: Vec<_> = ["Claude", "Codex", "Antigravity", "Cursor", "Devin", "Grok", "OpenCode"]
            .into_iter()
            .map(|provider| ModelList {
                provider: provider.into(),
                location: Location::Native,
                state: ModelState::Ready,
                failure: None,
                fetched_at_ms: Some(123),
                models: vec![Model { id: "cli-model".into(), ..Model::default() }],
            })
            .collect();
        fs::write(dir.join(CLI_CACHE), serde_json::to_vec(&former).unwrap()).unwrap();
        assert_eq!(load_cache(home.path()).unwrap(), former[..2]);

        let acp = ModelList {
            models: vec![Model { id: "acp-model".into(), ..Model::default() }],
            ..former[2].clone()
        };
        save_cache(home.path(), std::slice::from_ref(&acp)).unwrap();
        assert_eq!(load_cache(home.path()).unwrap(), [acp]);
    }

    #[test]
    fn failed_location_query_keeps_wsl_models_until_a_successful_refresh() {
        let home = tempfile::tempdir().unwrap();
        let wsl = ModelList {
            provider: "Codex".into(),
            location: Location::Wsl { distro: "Ubuntu".into() },
            models: vec![Model { id: "cached-model".into(), ..Model::default() }],
            state: ModelState::Unavailable,
            failure: Some("timeout".into()),
            fetched_at_ms: Some(123),
        };
        let mut catalog = ModelCatalog { entries: vec![wsl.clone()], ..Default::default() };
        let (jobs, _) = prepare_refresh(&mut catalog, Err(location::LocationError::Unsupported), &[], RefreshMode::Normal, 123);
        assert!(!jobs.is_empty());
        assert!(jobs.iter().all(|(index, _, location)| *location == Location::Native
            && catalog.entries[*index].location == Location::Native));
        assert_eq!(catalog.get("Codex", &wsl.location), Some(&wsl));
        save_cache(home.path(), &catalog.entries).unwrap();
        let cached = ModelList { state: ModelState::Ready, failure: None, ..wsl.clone() };
        assert_eq!(load_cache(home.path()).unwrap(), [cached]);
        prepare_refresh(&mut catalog, Ok(vec![Location::Native]), &[], RefreshMode::Normal, 123);
        assert!(catalog.get("Codex", &wsl.location).is_none());
    }

    #[test]
    fn deepseek_refresh_uses_settings_on_native_and_wsl() {
        let home = tempfile::tempdir().unwrap();
        let mut config = crate::deepseek_config::DeepSeekConfig::default();
        config.active_backend = "opencode-go".into();
        crate::deepseek_config::save(home.path(), &config).unwrap();
        let locations = vec![Location::Native, Location::Wsl { distro: "Ubuntu".into() }];
        let mut catalog = ModelCatalog::default();
        let (jobs, _) = prepare_refresh(&mut catalog, Ok(locations.clone()), &[], RefreshMode::Normal, 123);
        let deepseek_locations: Vec<_> = jobs.into_iter().filter_map(|(index, target, location)| {
            matches!(target, Target::DeepSeek).then(|| {
                assert_eq!(catalog.entries[index].provider, "deepseek");
                location
            })
        }).collect();
        assert_eq!(deepseek_locations, locations);
        assert_eq!(deepseek_models(home.path()).unwrap().into_iter().map(|model| model.id).collect::<Vec<_>>(),
            ["deepseek-v4-pro", "deepseek-v4.1-flash"]);
    }

    #[test]
    fn auto_refresh_skips_only_fresh_provider_entries() {
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let now = 2 * AUTO_REFRESH_TTL_MS;
        let cached = ModelList {
            provider: "Codex".into(),
            location: location.clone(),
            models: vec![Model { id: "cached-model".into(), ..Model::default() }],
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(now - 1),
        };
        for (force, fetched_at_ms, skip) in [
            (false, now - 1, true),
            (true, now - 1, false),
            (false, now - AUTO_REFRESH_TTL_MS, false),
            (false, now + 1, false),
        ] {
            let entry = ModelList { fetched_at_ms: Some(fetched_at_ms), ..cached.clone() };
            let mut catalog = ModelCatalog { entries: vec![entry.clone()], ..Default::default() };
            let mode = if force { RefreshMode::Force } else { RefreshMode::Normal };
            let (jobs, skipped) = prepare_refresh(&mut catalog, Ok(vec![location.clone()]), &[], mode, now);
            assert_eq!(skipped, usize::from(skip));
            assert_eq!(jobs.len() + skipped, provider_status::providers().count() + 1);
            assert!(catalog.get("sakana", &location).unwrap().models.is_empty());
            let actual = catalog.get("Codex", &location).unwrap();
            assert_eq!(actual.state, if skip { ModelState::Ready } else { ModelState::Loading });
            assert_eq!(actual.models, entry.models);
        }
    }

    #[test]
    fn manual_refresh_during_auto_refresh_requeries_fresh_providers() {
        let location = Location::Native;
        let now = 2 * AUTO_REFRESH_TTL_MS;
        let fresh = ModelList {
            provider: "Codex".into(),
            location: location.clone(),
            models: vec![Model { id: "cached-model".into(), ..Model::default() }],
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(now - 1),
        };
        let state = Mutex::new(Discovery {
            started: false,
            pending_force: false,
            locations_failed: false,
            catalog: ModelCatalog { entries: vec![fresh], ..Default::default() },
        });
        let first = state.lock().unwrap().request(false).unwrap();
        let mut passes = Vec::new();
        Discovery::run_refreshes(&state, first, false, |first, force| {
            let mut state = state.lock().unwrap();
            assert!(state.catalog.refreshing);
            if first {
                assert_eq!(state.request(true), None);
                assert_eq!(state.request(true), None);
            }
            let mode = if force { RefreshMode::Force } else { RefreshMode::Normal };
            let (jobs, _) = prepare_refresh(&mut state.catalog, Ok(vec![location.clone()]), &[], mode, now);
            let queries_codex = jobs.iter().any(|(_, target, _)| {
                matches!(target, Target::Provider(ProviderLogin::Codex))
            });
            passes.push((first, force, queries_codex));
        });
        assert_eq!(passes, [(true, false, false), (false, true, true)]);
        assert!(!state.lock().unwrap().catalog.refreshing);
    }

    #[test]
    fn transient_catalog_failure_is_retried_until_recovery_without_requerying_other_providers() {
        let mut catalog = ModelCatalog::default();
        prepare_refresh(&mut catalog, Ok(vec![Location::Native]), &[], RefreshMode::Normal, 1);
        for entry in &mut catalog.entries {
            entry.state = ModelState::Ready;
            if entry.provider.eq_ignore_ascii_case("cursor") {
                entry.state = ModelState::Unavailable;
                entry.failure = Some("auth_required".into());
            }
        }
        let codex = catalog.entries.iter().position(|entry| entry.provider.eq_ignore_ascii_case("codex")).unwrap();
        catalog.entries[codex].models = vec![Model { id: "sol".into(), name: "GPT-6.2-Sol".into(), ..Default::default() }];
        catalog.entries[codex].state = ModelState::Unavailable;
        catalog.entries[codex].failure = Some("timeout".into());
        let state = Mutex::new(Discovery { started: true, pending_force: false, locations_failed: false, catalog });
        for recovered in [false, false, true] {
            assert!(state.lock().unwrap().request_retry());
            assert!(!state.lock().unwrap().request_retry());
            Discovery::run_refreshes(&state, false, false, |_, _| {
                let mut state = state.lock().unwrap();
                let (jobs, _) = prepare_refresh(&mut state.catalog, Ok(vec![Location::Native]), &[], RefreshMode::Retry, 2);
                assert!(matches!(jobs.as_slice(), [(index, Target::Provider(ProviderLogin::Codex), Location::Native)] if *index == codex));
                let entry = &mut state.catalog.entries[codex];
                assert_eq!(entry.models[0].display_name(), "GPT-6.2-Sol");
                entry.state = if recovered { ModelState::Ready } else { ModelState::Unavailable };
                if recovered {
                    entry.failure = None;
                }
            });
        }
        assert!(!state.lock().unwrap().request_retry());
    }

    #[test]
    fn cache_keeps_each_location_and_the_last_successful_fetch_time() {
        let home = std::env::temp_dir().join("model-catalog-cache");
        let model = Model {
            id: "opus".into(),
            name: "Opus 5.5".into(),
            is_default: true,
            resolved_id: Some("claude-opus-5-5".into()),
            efforts: vec!["high".into()],
            default_effort: Some("high".into()),
            ..Model::default()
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
