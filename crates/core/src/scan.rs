use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session::{CommandContext, ErrorClass, PlanStep, PlanStepStatus, ReasoningEffort, TokenUsage, TurnItem};
use crate::sys::PidState;
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use walkdir::WalkDir;

mod claude;
mod claude_status;
mod codex;
mod cursor;
mod db;
mod devin;
mod grok;
mod jsonl;
mod link;
mod opencode;
mod sai;
mod text;
mod tools;
mod walk;

use claude::{ClaudeBuild, claude_error, claude_subagent_parent, error_field_text};
pub(crate) use claude::claude_subagent_meta;
use claude_status::{apply_claude_status, claude_status_dir};
#[cfg(test)]
use claude_status::{ClaudeSessions, ClaudeStatus};
pub(crate) use claude_status::{ClaudeStatuses, claude_proc_root, claude_status_roots};
use codex::{codex_config_model, harvest_codex_tokens, COMMAND_OUTPUT_MAX, CodexBuild};
#[cfg(test)]
use codex::parse_toml_model;
pub(crate) use codex::CodexImages;
use cursor::{cursor_desktop_detail, scan_cursor_desktop, scan_cursor_store};
pub(crate) use cursor::is_cursor_desktop;
use db::{sql_i64, sql_str, sql_time};
#[cfg(test)]
use db::{clean_stale_scan_snapshots, copy_scan_db, is_unc_scan_db, ScanDbCache, ScanDbSnapshot, ScanDbStamp};
pub(crate) use db::{open_scan_db, wal_path};
use devin::{devin_detail, pid_alive, scan_devin};
#[cfg(test)]
use devin::{devin_build_agents, scan_devin_db, DevinRow};
#[cfg(windows)]
pub(crate) use devin::wsl_linux_path;
use grok::{GrokBuild, apply_grok_sidecars, grok_session_id};
use jsonl::{
    JsonlMode, parse_hisyocode, parse_jsonl, parse_jsonl_mode, parse_loose_json,
    read_prefix_and_tail,
};
use link::{
    dedupe, file_stamp, link_continuations, link_parents, looks_like_sub_kind, spawned_sub, status_rank,
    ParentEvidence,
};
#[cfg(test)]
use link::link_continuations_inner;
pub(crate) use link::{is_spawned_sub, scan_session_id};
use opencode::{
    opencode_detail, opencode_terminal_legacy_detail, opencode_terminal_v2_detail, scan_opencode_db,
    scan_opencode_storage,
};
#[cfg(test)]
use opencode::{opencode_message_records, opencode_usage_from};
pub use opencode::{
    OpenCodeTurnUsage, complete_opencode_usage, opencode_turn_usage, opencode_usage_baseline,
    read_opencode_usage,
};
use sai::{parse_sai_run, walk_sai_runs};
use text::{
    Extracted, GoalCmd, basename, clears_permit, clip, clip_body, clip_reason, collect_image,
    display_name, extract_goal, extract_permit, extract_thread_goal, goal_display_name, hash,
    heartbeat_from, human_text, infer_cwd, join_cmd, looks_like_identity, looks_like_nudge,
    looks_like_year, message_role, parse_goal_cmd, pulse_heartbeat, push_text, strip_wrapper,
    urlencoding_decode, usable_name, walk_blocks,
};
pub use text::{decode_message_entities, injected_user_turn};
pub(crate) use text::{datetime_ms, now_ms, parse_time};
use tools::{
    arg_value, call_id_of, command_context, command_text, effort_raw, error_text, exit_code_of, i32_value,
    json_model, json_num, line_count, patch_items, plan_steps, pull_tokens, sniff_model,
    task_error_message, token_usage_from, trunc_output, Tok,
};
pub(crate) use tools::{classify_error, parse_effort, usable_model};
use walk::{
    db_candidate, prune_idle, scan_database_candidates, scan_json_dir, scan_jsonl, scan_sqlite_walk,
    take_cached_or_parse, FileKind,
};
#[cfg(test)]
use walk::walk_files;
#[cfg(windows)]
use walk::wsl_homes;
pub(crate) use walk::{skip_dir, visit_session_dir};

fn keep_ms() -> u128 {
    let config = crate::settings::plugins::load_config(&crate::sys::home_dir());
    u128::from(config.agent_max_age_ms.unwrap_or_default())
}

fn walk_ms() -> u128 {
    let k = keep_ms();
    if k == 0 {
        7 * 24 * 60 * 60 * 1000
    } else {
        k.max(2 * 60 * 60 * 1000)
    }
}
pub(crate) const RUNNING_MS: u128 = 50_000;
const WAITING_MS: u128 = 2 * 60 * 60 * 1000;
const CLAUDE_STATUS_REFRESH: Duration = Duration::from_secs(30);
pub(crate) const MAX_DEPTH: usize = 5;
const LIST_TAIL: usize = 96 * 1024;
const FIRST_PARSE: usize = 80;
const NEXT_PARSE: usize = 16;
const MAX_JSON: u64 = 1_500_000;

static SCANNING: Mutex<()> = Mutex::new(());
static CACHE: OnceLock<Mutex<ScanCache>> = OnceLock::new();

struct ScanCache {
    files: HashMap<String, CachedFile>,
    dbs: HashMap<String, CachedDb>,
    parent_evidence: HashMap<String, ParentEvidence>,
    last: Vec<Agent>,
}

struct CachedFile {
    mtime: u128,
    len: u64,
    agent: Agent,
    sidecar: Option<(SystemTime, u64)>,
}

struct CachedDb {
    mtime: u128,
    len: u64,
    agents: Vec<Agent>,
}

struct Cand {
    path: PathBuf,
    mtime: u128,
    len: u64,
}

fn cache() -> &'static Mutex<ScanCache> {
    CACHE.get_or_init(|| {
        Mutex::new(ScanCache {
            files: HashMap::new(),
            dbs: HashMap::new(),
            parent_evidence: HashMap::new(),
            last: Vec::new(),
        })
    })
}

fn empty_reported() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    pub path: String,
    pub additions: u32,
    pub deletions: u32,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LogLine {
    pub id: String,
    pub at: u64,
    pub stream: String,
    pub text: String,
    #[serde(default)]
    pub role: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub id: String,
    pub at: u64,
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub reasoning: String,
    #[serde(default)]
    pub images: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Permit {
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub call_id: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct TokenUse {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub cached: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub reason: u64,
    #[serde(default)]
    pub total: u64,
}

impl TokenUse {
    fn weight(&self) -> u64 {
        self.total.max(self.input + self.output + self.reason)
    }

    fn add(&mut self, o: &TokenUse) {
        self.input += o.input;
        self.cached += o.cached;
        self.output += o.output;
        self.reason += o.reason;
        self.total = self
            .total
            .saturating_add(o.total)
            .max(self.input + self.output + self.reason);
    }

    fn fill(&mut self) {
        if self.total == 0 {
            self.total = self.input + self.output + self.reason;
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_from_provider: bool,
    pub slug: String,
    pub status: String,
    pub runtime: String,
    pub model: String,
    /// モデルの提供元。OpenCode だけが埋める。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    pub task: String,
    pub last_event: String,
    pub started_at: u64,
    pub last_beat_at: u64,
    #[serde(default)]
    pub tokens_in: u64,
    #[serde(default)]
    pub tokens_out: u64,
    #[serde(default)]
    pub token_stats: TokenUse,
    #[serde(default)]
    pub files: Vec<FileChange>,
    #[serde(default)]
    pub logs: Vec<LogLine>,
    #[serde(default)]
    pub heartbeat: Vec<f64>,
    #[serde(default)]
    pub waiting_notified: bool,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_goal: Option<crate::session::ThreadGoal>,
    #[serde(default)]
    pub permit: Permit,
    #[serde(default)]
    pub parent_id: String,
    #[serde(default)]
    pub agent_kind: String,
    #[serde(default)]
    pub touching: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub host_ip: String,
    #[serde(default)]
    pub host_url: String,
    /// このファイルが続きである元の session_id(resume/fork で裂けた会話を繋ぐ)
    #[serde(default)]
    pub continues: String,
    /// 連鎖するファイル。古い→新しい。単一ファイルなら自分の path だけ
    #[serde(default)]
    pub chain: Vec<String>,
    /// fork 元を指す最初の leafUuid/parentUuid
    #[serde(skip)]
    pub head_uuid: String,
    /// ファイル末尾の uuid
    #[serde(skip)]
    pub tail_uuid: String,
    /// 一覧パースでも取れる最初の user 文面(send の照合用)
    #[serde(skip)]
    pub first_text: String,
    #[serde(skip)]
    pub recorded_branch: Option<String>,
    /// Codex rollout の turn 境界と項目。一覧 JSON には出さない。
    #[serde(skip)]
    pub codex: CodexTrace,
    /// Claude の発話ごとの状態。一覧 JSON には出さない。
    #[serde(skip)]
    pub claude: ClaudeTrace,
    /// Grok の turn 境界。一覧 JSON には出さない。
    #[serde(skip)]
    pub grok: GrokTrace,
    /// OpenCode の shell、ファイル変更、todowrite。一覧 JSON には出さない。
    #[serde(skip)]
    pub opencode: OpenCodeTrace,
}

/// Codex の task 境界。時刻はミリ秒。
#[derive(Clone, Debug, Default)]
pub struct CodexTrace {
    pub non_interactive: bool,
    pub agent_role: Option<String>,
    pub effort: Option<crate::session::ReasoningEffort>,
    pub context_max: u64,
    pub context_used: Option<u64>,
    pub context_at: Option<u64>,
    pub saw_window: bool,
    pub markers: Vec<CodexMarker>,
    pub extras: Vec<(u64, crate::session::TurnItem)>,
    pub usages: Vec<(u64, crate::session::TokenUsage)>,
}

#[derive(Clone, Debug)]
pub struct CodexMarker {
    pub at: u64,
    pub started_at: Option<u64>,
    pub completed_at: Option<u64>,
    pub end: CodexEnd,
}

#[derive(Clone, Debug)]
pub enum CodexEnd {
    Open,
    Completed,
    Interrupted,
    Failed(crate::session::ErrorClass),
}

/// Claude の user 発話ごとの終端。時刻はミリ秒。境界は発話グループのまま。
#[derive(Clone, Debug, Default)]
pub struct ClaudeTrace {
    pub non_interactive: bool,
    pub agent_type: Option<String>,
    pub markers: Vec<ClaudeMarker>,
    /// 最後の非空 `perTurnEffort`。無ければ最後の `effort`。
    pub effort: Option<crate::session::ReasoningEffort>,
    /// 最後の assistant の入力、または圧縮後の使用量。
    pub context_used: Option<u64>,
    pub context_at: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ClaudeMarker {
    pub started_at: u64,
    pub completed_at: u64,
    pub end: ClaudeEnd,
    pub errors: Vec<crate::session::TurnItem>,
    /// 発話内の項目。時刻はミリ秒。FileChange と Plan もここへ足す。
    pub items: Vec<(u64, crate::session::TurnItem)>,
    /// この発話の assistant `message.usage` 合計。同じ message.id は一度。
    pub usage: Option<crate::session::TokenUsage>,
    pub reported_usage: Vec<crate::session::ReportedUsage>,
}

#[derive(Clone, Debug)]
pub enum ClaudeEnd {
    Open,
    Completed,
    Interrupted,
    Failed(crate::session::ErrorClass),
}

/// Grok の turn 境界。時刻はミリ秒。発話グループとの対応は添字。
#[derive(Clone, Debug, Default)]
pub struct GrokTrace {
    pub markers: Vec<GrokMarker>,
    /// 最後の `turn_completed` usage の input + cache read + cache creation。上限はログに無い。
    pub context_used: u64,
}

#[derive(Clone, Debug)]
pub struct GrokMarker {
    pub started_at: u64,
    pub completed_at: u64,
    pub end: GrokEnd,
    /// この turn の `turn_completed.usage`。無ければ None。
    pub usage: Option<crate::session::TokenUsage>,
    /// 発話内の項目。時刻はミリ秒。
    pub items: Vec<(u64, crate::session::TurnItem)>,
}

#[derive(Clone, Debug)]
pub enum GrokEnd {
    Open,
    Completed,
    Interrupted,
    Failed(crate::session::ErrorClass),
}

/// OpenCode の shell、ファイル変更、todowrite、エラー、発話の終端。時刻はミリ秒。
#[derive(Clone, Debug, Default)]
pub struct OpenCodeTrace {
    pub items: Vec<(u64, TurnItem)>,
    /// assistant の `finish` / `error` だけ。ツールの error は `items` に留め、発話は落とさない。
    pub failed: Vec<(u64, ErrorClass)>,
    /// user の text part で開き、assistant の `message.data` で閉じる。Failed は `failed`。
    pub markers: Vec<OpenCodeMarker>,
    /// 最後の assistant `tokens` の input + cache.read + cache.write。上限はログに無い。
    pub context_used: u64,
}

#[derive(Clone, Debug)]
pub struct OpenCodeMarker {
    pub started_at: u64,
    /// `time.completed`。無いときは 0。中断で時刻が無いときだけ part 時刻。
    pub completed_at: u64,
    pub end: OpenCodeEnd,
    /// この発話の assistant `tokens` 合計。同じ message id は一度。
    pub usage: Option<crate::session::TokenUsage>,
}

#[derive(Clone, Debug)]
pub enum OpenCodeEnd {
    Open,
    Completed,
    Interrupted,
}

pub fn collect() -> Vec<Agent> {
    let home = crate::sys::home_dir();
    if home.as_os_str().is_empty() {
        return vec![];
    }
    let _scan = match SCANNING.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return last_list(),
    };
    let first = cache()
        .lock()
        .map(|c| c.files.is_empty() && c.dbs.is_empty())
        .unwrap_or(true);
    let budget = if first { FIRST_PARSE } else { NEXT_PARSE };
    let roots = roots(&home);
    let changed = roots.iter().map(|root| root.path.clone()).collect();
    let now = Instant::now();
    let status_roots = claude_status_roots(&roots);
    let status_paths = status_roots.iter().map(|root| root.path.clone()).collect();
    let mut claude = ClaudeStatuses::new(now);
    claude.refresh(&status_roots, &status_paths, &HashSet::new(), now, claude_proc_root);
    ScanSnapshot::default().collect_locked(&roots, &changed, budget, &claude, false)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ScanRoot {
    pub path: PathBuf,
    pub runtime: String,
    pub kind: String,
}

pub(crate) fn roots(home: &Path) -> Vec<ScanRoot> {
    if home.as_os_str().is_empty() {
        return vec![];
    }
    use crate::providers::provider_paths::ProviderPaths;

    let mut roots = Vec::new();
    let native = ProviderPaths::native(home);
    #[cfg(windows)]
    let (distros, wsl_homes) = wsl_homes();
    #[cfg(windows)]
    let wsl: Vec<_> = distros.iter().filter_map(|distro| {
        let location = crate::agent::location::Location::Wsl { distro: distro.clone() };
        ProviderPaths::resolve(home, &location).ok()
    }).collect();
    for plugin in crate::settings::plugins::load(home) {
        if !plugin.enabled {
            continue;
        }
        let mut add = |path: PathBuf, kind: &str| {
            roots.push(ScanRoot {
                path: std::path::absolute(&path).unwrap_or(path),
                runtime: plugin.id.clone(),
                kind: kind.into(),
            });
        };
        for spec in &plugin.roots {
            match (plugin.id.as_str(), spec.as_str()) {
                ("claude", "~/.claude/projects") => {
                    add(native.claude().join("projects"), &plugin.kind);
                    #[cfg(windows)]
                    for paths in &wsl {
                        add(paths.claude().join("projects"), &plugin.kind);
                    }
                }
                ("codex", "~/.codex/sessions") => {
                    add(native.codex().join("sessions"), &plugin.kind);
                    #[cfg(windows)]
                    for paths in &wsl {
                        add(paths.codex().join("sessions"), &plugin.kind);
                    }
                }
                ("opencode", "~/.local/share/opencode") if plugin.kind == "opencode-db" => {
                    #[cfg(windows)]
                    let all = std::iter::once(&native).chain(&wsl);
                    #[cfg(not(windows))]
                    let all = std::iter::once(&native);
                    for paths in all {
                        add(paths.opencode_data().to_owned(), "opencode-storage");
                        for path in paths.opencode_databases() {
                            add(path, "opencode-file");
                        }
                    }
                }
                ("cursor", crate::settings::plugins::CURSOR_DESKTOP_DB) => {
                    for dir in crate::sys::cursor_config_dirs(home) {
                        add(dir.join(spec), "cursor-db");
                    }
                }
                _ => {
                    let kind = if plugin.id == "opencode" && spec == "~/.opencode" && plugin.kind == "opencode-db" {
                        "opencode-storage"
                    } else {
                        &plugin.kind
                    };
                    add(crate::settings::plugins::expand_root(home, spec), kind);
                    #[cfg(windows)]
                    for wh in &wsl_homes {
                        if let Some(dir) = crate::agent::location::under_home(&wh.to_string_lossy(), spec) {
                            add(PathBuf::from(dir), kind);
                        }
                    }
                }
            }
        }
    }
    roots
}

impl ScanRoot {
    pub(crate) fn is_provider(&self) -> bool {
        !matches!(self.kind.as_str(), "owned-events" | "claude-status")
    }

    pub(crate) fn is_database_file(&self) -> bool {
        matches!(self.kind.as_str(), "opencode-file" | "cursor-db")
    }
}

#[derive(Default)]
pub(crate) struct ScanSnapshot {
    scanned: HashMap<ScanRoot, ScannedRoot>,
    linked: Vec<Agent>,
    claude_sources: HashMap<String, (PathBuf, String)>,
}

#[derive(Default)]
struct ScannedRoot {
    agents: Vec<Agent>,
    files: HashSet<String>,
    dbs: HashSet<String>,
}

impl ScanSnapshot {
    // 時間で変わる表示は、ファイルを歩き直さずに更新する。
    pub(crate) fn status_refresh_in(&self) -> Option<Duration> {
        let now = now_ms();
        let keep = keep_ms();
        self.linked
            .iter()
            .filter_map(|agent| {
                let last = u128::from(agent.last_beat_at);
                let deadline = match agent.status.as_str() {
                    "running" => last + RUNNING_MS,
                    "waiting" if agent.permit.kind.is_empty() => last + WAITING_MS,
                    "waiting" | "error" => return None,
                    _ if keep > 0 && last + keep >= now => last + keep + 1,
                    _ => return None,
                };
                Some(Duration::from_millis(deadline.saturating_sub(now) as u64))
            })
            .min()
    }

    pub(crate) fn external_sessions(
        &mut self, roots: &[ScanRoot], changed: &HashSet<PathBuf>, claude: &ClaudeStatuses,
    ) -> Vec<Agent> {
        // 監視の差分は他の走査の一覧で代用できない。共有キャッシュが空くまで待つ。
        let _scan = SCANNING.lock().unwrap_or_else(|error| error.into_inner());
        self.collect_locked(roots, changed, usize::MAX, claude, true)
    }

    pub(crate) fn terminal_sessions(roots: &[ScanRoot]) -> Vec<Agent> {
        let now = now_ms();
        let mut budget = usize::MAX;
        let mut databases = HashSet::new();
        roots.iter()
            .flat_map(|root| collect_root(root, now, &mut budget, Some(&mut databases)).agents)
            .collect()
    }

    fn collect_locked(
        &mut self,
        roots: &[ScanRoot],
        changed: &HashSet<PathBuf>,
        mut budget: usize,
        claude: &ClaudeStatuses,
        include_idle: bool,
    ) -> Vec<Agent> {
        let now = now_ms();
        let previous = self.scanned.len();
        self.scanned.retain(|root, _| roots.contains(root));
        let selected = roots.iter().filter(|root| root.is_provider() && changed.contains(&root.path));
        let provider_scan = selected.clone().next().is_some();
        for root in selected {
            self.scanned.insert(root.clone(), collect_root(root, now, &mut budget, None));
        }
        if provider_scan || self.scanned.len() != previous {
            for (root, scanned) in &mut self.scanned {
                if !changed.contains(&root.path) {
                    for agent in &mut scanned.agents {
                        touch_status(agent, now);
                    }
                }
            }
            self.relink(roots, include_idle);
        } else {
            for agent in &mut self.linked {
                touch_status(agent, now);
            }
        }
        let agents: Vec<_> = self.linked.iter().cloned().map(|mut agent| {
            if let Some((dir, id)) = self.claude_sources.get(&agent.path) {
                if let Some(status) = claude.status(dir, id) {
                    apply_claude_status(&mut agent, status);
                }
            }
            agent
        }).collect();
        if include_idle {
            return agents;
        }
        let agents = prune_idle(agents, now);
        if let Ok(mut cache) = cache().lock() {
            cache.last = agents.clone();
        }
        agents
    }

    fn relink(&mut self, roots: &[ScanRoot], external: bool) {
        let mut agents = Vec::new();
        let mut seen_files = HashSet::new();
        let mut seen_dbs = HashSet::new();
        self.claude_sources.clear();
        for root in roots {
            let Some(scanned) = self.scanned.get(root) else {
                continue;
            };
            if let Some(dir) = claude_status_dir(root) {
                for agent in &scanned.agents {
                    self.claude_sources.insert(agent.path.clone(), (dir.clone(), agent.session_id.clone()));
                }
            }
            agents.extend(scanned.agents.iter().cloned());
            seen_files.extend(scanned.files.iter().cloned());
            seen_dbs.extend(scanned.dbs.iter().cloned());
        }
        if let Ok(mut cache) = cache().lock() {
            cache.files.retain(|path, _| seen_files.contains(path));
            cache.dbs.retain(|path, _| seen_dbs.contains(path));
        }
        // ヒットと新規パースの並びに依存せず、毎回同じ順で全ルートを突き合わせる。
        agents.sort_by(|a, b| a.path.cmp(&b.path).then(a.runtime.cmp(&b.runtime)));
        link_continuations(&mut agents);
        let agents = dedupe(agents);
        self.linked = if external { agents } else { link_parents(agents) };
        for agent in &mut self.linked {
            if agent.touching.is_empty() {
                if let Some(file) = agent.files.last() {
                    agent.touching = file.path.clone();
                }
            }
            agent.logs.clear();
            agent.turns.clear();
            agent.files.clear();
        }
    }
}

fn collect_root(
    root: &ScanRoot, now: u128, budget: &mut usize, history_dbs: Option<&mut HashSet<String>>,
) -> ScannedRoot {
    let history = history_dbs.is_some();
    let path = root.path.clone();
    let runtime = &root.runtime;
    let mut result = ScannedRoot::default();
    let (files, dbs) = (&mut result.files, history_dbs.unwrap_or(&mut result.dbs));
    result.agents = match root.kind.as_str() {
        "jsonl" | "mixed" | "cursor" => scan_jsonl(path, runtime, now, budget, files, history),
        "json-dir" | "hisyocode-agents" => scan_json_dir(path, runtime, now, budget, files, history),
        "opencode-db" => {
            let mut agents = scan_sqlite_walk(path.clone(), runtime, now, budget, dbs, history);
            agents.extend(scan_opencode_storage(path, now, budget, files, history));
            agents
        }
        "opencode-storage" => scan_opencode_storage(path, now, budget, files, history),
        "opencode-file" => {
            let cand = db_candidate(path).filter(|c| history || now.saturating_sub(c.mtime) <= walk_ms());
            scan_database_candidates(cand, runtime, now, budget, dbs, true, history)
        }
        "cursor-db" => {
            let cand = db_candidate(path);
            scan_database_candidates(cand, runtime, now, budget, dbs, false, history)
        }
        "devin-db" => scan_devin(path, now, dbs),
        "agy-db" => agy_scan::collect(&path, now),
        "sai-runs" => take_cached_or_parse(
            walk_sai_runs(&path, now),
            runtime,
            now,
            budget,
            files,
            FileKind::SaiRun,
        ),
        "sqlite-walk" => scan_sqlite_walk(path, runtime, now, budget, dbs, history),
        _ => {
            let mut agents = scan_jsonl(path.clone(), runtime, now, budget, files, history);
            agents.extend(scan_json_dir(path, runtime, now, budget, files, history));
            agents
        }
    };
    if history {
        return result;
    }
    let path = root.path.to_string_lossy();
    let key = format!("{runtime}:{path}");
    if result.agents.is_empty() && root.path.exists() {
        // 空は遷移時だけ記録する。毎スキャン吐くとログが埋まる
        if empty_reported()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key)
        {
            crate::dlog::kv("scan.empty", &[("p", runtime), ("r", &path)]);
        }
    } else {
        empty_reported()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }
    result
}

pub(crate) fn transcript_path(
    runtime: &str,
    id: &str,
    in_location: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let cache = cache().lock().ok()?;
    cache.files.values().map(|file| &file.agent)
        .find(|agent| agent.runtime == runtime && scan_session_id(agent) == id && in_location(Path::new(&agent.path)))
        .map(|agent| PathBuf::from(&agent.path))
}

pub fn detail(id: &str) -> Option<Agent> {
    let chained = {
        let c = cache().lock().ok()?;
        // 連鎖が畳み込まれたエージェントは一覧側にある。先にそっちを見る
        if let Some(s) = c.last.iter().find(|s| s.id == id) {
            if s.chain.len() > 1 {
                Some(s.clone())
            } else if s.path.starts_with("http") || (s.runtime == "agy" && s.path.ends_with(".db")) {
                return Some(s.clone());
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(s) = chained {
        return merge_detail(&s);
    }
    let (path, runtime, mtime, listed) = {
        let c = cache().lock().ok()?;
        let listed = c.last.iter().find(|s| s.id == id).map(|s| (s.parent_id.clone(), s.status.clone()));
        if let Some(f) = c.files.values().find(|f| f.agent.id == id) {
            (f.agent.path.clone(), f.agent.runtime.clone(), f.mtime, listed)
        } else if let Some(s) = c.dbs.values().flat_map(|d| d.agents.iter()).find(|s| s.id == id) {
            let mut s = s.clone();
            drop(c);
            if s.runtime == "devin" {
                devin_detail(&mut s);
            } else if s.runtime == "opencode" {
                opencode_detail(&mut s);
            } else if is_cursor_desktop(&s) {
                if let Err(error) = cursor_desktop_detail(&mut s) {
                    crate::dlog::kv("scan.cursor.detail", &[("path", &s.path), ("err", &error.to_string())]);
                    return None;
                }
            }
            if let Some((parent, _)) = listed {
                s.parent_id = parent;
            }
            return Some(s);
        } else if let Some(s) = c.last.iter().find(|s| s.id == id) {
            (s.path.clone(), s.runtime.clone(), s.last_beat_at as u128, listed)
        } else {
            return None;
        }
    };
    let mut agent = parse_path(Path::new(&path), &runtime, mtime)?;
    if let Some((parent, status)) = listed {
        agent.parent_id = parent;
        if runtime == "claude" && agent.permit.kind.is_empty() {
            agent.status = status;
        }
    }
    Some(agent)
}

pub(crate) fn terminal_detail(mut agent: Agent) -> Option<Agent> {
    let path = Path::new(&agent.path);
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("jsonl") => {
            let mtime = file_stamp(path)?.0.duration_since(UNIX_EPOCH).ok()?.as_millis();
            parse_jsonl_mode(path, &agent.runtime, mtime, now_ms(), JsonlMode::TerminalDetail)
        }
        Some("json") => read_transcript(path, &agent.runtime),
        _ if agent.runtime == "opencode" => {
            let result = open_scan_db(path).and_then(|conn| {
                opencode_terminal_v2_detail(&conn, &mut agent)?;
                if !agent.turns.iter().any(|turn| turn.role == "user") {
                    agent.turns.clear();
                    opencode_terminal_legacy_detail(&conn, &mut agent)?;
                }
                Ok(())
            });
            if let Err(error) = result {
                crate::dlog::kv("terminal_history.opencode", &[
                    ("id", &agent.session_id), ("error", &error.to_string()),
                ]);
                return None;
            }
            Some(agent)
        }
        _ => None,
    }
}

pub(crate) fn read_transcript(path: &Path, runtime: &str) -> Option<Agent> {
    if runtime == "agy" && path.extension().is_some_and(|ext| ext == "db") {
        return agy_scan::transcript_agent(path);
    }
    let mtime = path.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis();
    parse_path(path, runtime, mtime)
}

fn parse_path(p: &Path, runtime: &str, mtime: u128) -> Option<Agent> {
    match p.extension().and_then(|s| s.to_str()) {
        Some("jsonl") => parse_jsonl(p, runtime, mtime, now_ms(), true),
        Some("json") => {
            if runtime == "sai" {
                return parse_sai_run(p, mtime, now_ms());
            }
            let raw = fs::read_to_string(p).ok()?;
            parse_hisyocode(&raw, p, now_ms()).or_else(|| parse_loose_json(&raw, p, runtime, mtime, now_ms()))
        }
        _ => None,
    }
}

// 連鎖ファイルを全部フルパースして、一覧側のエージェントに turns/logs/files/tokens を組み直す。
fn merge_detail(s: &Agent) -> Option<Agent> {
    let parts: Vec<Agent> = s
        .chain
        .iter()
        .filter_map(|p| {
            let p = Path::new(p);
            let mt = fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            parse_path(p, &s.runtime, mt)
        })
        .collect();
    if parts.is_empty() {
        return Some(s.clone());
    }
    let mut out = s.clone();
    out.turns.clear();
    out.logs.clear();
    out.files.clear();
    out.token_stats = TokenUse::default();
    out.codex = CodexTrace {
        non_interactive: parts.iter().all(|p| p.codex.non_interactive),
        ..CodexTrace::default()
    };
    out.claude = ClaudeTrace {
        non_interactive: parts.iter().all(|p| p.claude.non_interactive),
        ..ClaudeTrace::default()
    };
    out.grok = GrokTrace::default();
    for p in &parts {
        out.turns.extend(p.turns.iter().cloned());
        out.logs.extend(p.logs.iter().cloned());
        out.token_stats.add(&p.token_stats);
        for f in &p.files {
            match out.files.iter_mut().find(|x| x.path == f.path) {
                Some(x) => {
                    x.additions += f.additions;
                    x.deletions += f.deletions;
                }
                None => out.files.push(f.clone()),
            }
        }
        if p.codex.agent_role.is_some() {
            out.codex.agent_role.clone_from(&p.codex.agent_role);
        }
        if p.codex.effort.is_some() {
            out.codex.effort = p.codex.effort.clone();
        }
        out.codex.context_max = out.codex.context_max.max(p.codex.context_max);
        out.codex.saw_window |= p.codex.saw_window;
        if p.codex.context_used.is_some() && p.codex.context_at >= out.codex.context_at {
            out.codex.context_used = p.codex.context_used;
            out.codex.context_at = p.codex.context_at;
        }
        out.codex.markers.extend(p.codex.markers.iter().cloned());
        out.codex.extras.extend(p.codex.extras.iter().cloned());
        out.codex.usages.extend(p.codex.usages.iter().cloned());

        if p.claude.agent_type.is_some() {
            out.claude.agent_type.clone_from(&p.claude.agent_type);
        }
        if p.claude.effort.is_some() {
            out.claude.effort = p.claude.effort.clone();
        }
        if p.claude.context_used.is_some() && p.claude.context_at >= out.claude.context_at {
            out.claude.context_used = p.claude.context_used;
            out.claude.context_at = p.claude.context_at;
        }
        out.claude.markers.extend(p.claude.markers.iter().cloned());

        out.grok.markers.extend(p.grok.markers.iter().cloned());
        if p.grok.context_used > 0 {
            out.grok.context_used = p.grok.context_used;
        }
    }
    out.codex.markers.sort_by_key(|m| m.at);
    out.codex.extras.sort_by_key(|(at, _)| *at);
    out.codex.usages.sort_by_key(|(at, _)| *at);
    out.claude.markers.sort_by_key(|m| m.started_at);
    out.grok.markers.sort_by_key(|m| m.started_at);
    out.turns.sort_by_key(|t| t.at);
    out.logs.sort_by_key(|l| l.at);
    if out.turns.len() > 500 {
        out.turns.drain(0..out.turns.len() - 500);
    }
    if out.logs.len() > 200 {
        out.logs.drain(0..out.logs.len() - 200);
    }
    out.tokens_in = out.token_stats.input;
    out.tokens_out = out.token_stats.output + out.token_stats.reason;
    Some(out)
}

pub fn last_list() -> Vec<Agent> {
    cache().lock().map(|c| c.last.clone()).unwrap_or_default()
}

fn slim_agent(s: &Agent) -> Agent {
    let mut x = s.clone();
    x.logs.clear();
    x.turns.clear();
    x.files.clear();
    x
}

fn touch_status(agent: &mut Agent, now: u128) {
    // 終了した run は時刻で running に戻さない。
    if matches!(agent.status.as_str(), "done" | "error" | "interrupted") {
        return;
    }
    if !agent.permit.kind.is_empty() {
        agent.status = "waiting".into();
        pulse_heartbeat(&mut agent.heartbeat, agent.last_beat_at, now);
        return;
    }
    let age = now.saturating_sub(agent.last_beat_at as u128);
    let waiting = agent.waiting_notified || agent.status == "waiting";
    agent.status = if age < RUNNING_MS && agent.status != "idle" {
        if waiting { "waiting" } else { "running" }
    } else if waiting && age < WAITING_MS {
        "waiting"
    } else {
        "idle"
    }
    .into();
    pulse_heartbeat(&mut agent.heartbeat, agent.last_beat_at, now);
}

mod agy_scan;
#[cfg(windows)]
pub(crate) use agy_scan::wsl_titles as agy_wsl_titles;

/// テストだけがパーサを呼ぶ。本番の走査順・判定は変えない。
#[cfg(test)]
pub(crate) mod parsers;

#[cfg(test)]
mod tests;
