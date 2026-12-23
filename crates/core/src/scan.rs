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

fn keep_ms() -> u128 {
    match crate::plugins::get_loop().agent_max_age_ms {
        0 => 0,
        n => n as u128,
    }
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

#[derive(Default)]
struct GrokBuild {
    trace: GrokTrace,
    /// toolCallId → (marker index, item index)
    tools: HashMap<String, (usize, usize)>,
}

impl GrokBuild {
    /// `turn_completed` は本文が無く後段で捨てられる。ここで印だけ残す。
    fn note(&mut self, v: &Value, at: u64) {
        let Some(update) = v.pointer("/params/update").or(v.get("update")) else {
            return;
        };
        let su = update.get("sessionUpdate").and_then(|x| x.as_str()).unwrap_or("");
        if su == "user_message_chunk" {
            self.trace.markers.push(GrokMarker {
                started_at: at,
                completed_at: 0,
                end: GrokEnd::Open,
                usage: None,
                items: Vec::new(),
            });
            return;
        }
        if su == "plan" {
            self.note_plan(update, at);
            return;
        }
        if su == "tool_call" || su == "tool_call_update" {
            if !self.note_plan_tool(update, at) && !self.note_file(update, at) {
                self.note_command(update, at);
            }
            return;
        }
        if su == "retry_state" {
            self.note_retry(update, at);
            return;
        }
        if su != "turn_completed" {
            return;
        }
        let usage = update.get("usage").filter(|u| u.is_object()).map(grok_turn_usage);
        let context_used = usage.as_ref().map(|u| {
            u.input.saturating_add(u.cached_input).saturating_add(u.cache_write)
        });
        {
            let Some(marker) = self
                .trace
                .markers
                .iter_mut()
                .rev()
                .find(|marker| matches!(marker.end, GrokEnd::Open))
            else {
                return;
            };
            marker.completed_at = at;
            let reason = update
                .get("stop_reason")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let end = match reason.as_str() {
                "cancelled" | "interrupted" | "aborted" => GrokEnd::Interrupted,
                "error" | "failed" | "fail" => {
                    let message = grok_stop_message(update);
                    let class = classify_error(&message);
                    marker.items.push((
                        at,
                        TurnItem::Error {
                            class: class.clone(),
                            message,
                        },
                    ));
                    GrokEnd::Failed(class)
                }
                _ => GrokEnd::Completed,
            };
            marker.end = end;
            if let Some(usage) = usage {
                marker.usage = Some(usage);
            }
        }
        if let Some(used) = context_used {
            self.trace.context_used = used;
        }
    }

    /// 途中の再試行。終端は変えない。後の `end_turn` は Completed のまま。
    fn note_retry(&mut self, update: &Value, at: u64) {
        let Some(marker) = self.trace.markers.last_mut() else {
            return;
        };
        let kind = update
            .get("error_type")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let detail = grok_field_text(update.get("message"));
        let reason = grok_field_text(update.get("reason"));
        let message = if !detail.is_empty() {
            detail
        } else if !reason.is_empty() {
            reason.clone()
        } else {
            "error".into()
        };
        let class = grok_retry_class(&kind, &message, &reason);
        marker.items.push((at, TurnItem::Error { class, message }));
    }

    /// `plan` の entries。空なら積まない。呼び出しごとに別の Plan。
    fn note_plan(&mut self, update: &Value, at: u64) {
        let steps = plan_steps(update);
        if steps.is_empty() {
            return;
        }
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        self.trace.markers[marker_idx]
            .items
            .push((at, TurnItem::Plan { steps }));
    }

    /// todo_write / think。同じ toolCallId の再更新は置き換える。
    fn note_plan_tool(&mut self, update: &Value, at: u64) -> bool {
        let id = update.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("");
        if !id.is_empty() {
            if let Some((marker_idx, item_idx)) = self.tools.get(id).copied() {
                let is_plan = self
                    .trace
                    .markers
                    .get(marker_idx)
                    .and_then(|marker| marker.items.get(item_idx))
                    .is_some_and(|(_, item)| matches!(item, TurnItem::Plan { .. }));
                if !is_plan {
                    return false;
                }
                if grok_is_plan_tool(update) {
                    if let Some(raw) = update.get("rawInput") {
                        let steps = plan_steps(raw);
                        if !steps.is_empty() {
                            if let Some((_, item)) = self
                                .trace
                                .markers
                                .get_mut(marker_idx)
                                .and_then(|marker| marker.items.get_mut(item_idx))
                            {
                                *item = TurnItem::Plan { steps };
                            }
                        }
                    }
                }
                return true;
            }
        }
        if !grok_is_plan_tool(update) {
            return false;
        }
        let steps = update.get("rawInput").map(plan_steps).unwrap_or_default();
        if steps.is_empty() {
            return true;
        }
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return true;
        };
        let item_idx = self.trace.markers[marker_idx].items.len();
        self.trace.markers[marker_idx]
            .items
            .push((at, TurnItem::Plan { steps }));
        if !id.is_empty() {
            self.tools.insert(id.to_string(), (marker_idx, item_idx));
        }
        true
    }

    /// execute / run_terminal_command。開始と更新は toolCallId で対にする。
    fn note_command(&mut self, update: &Value, at: u64) {
        let id = update.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("");
        if !id.is_empty() {
            if let Some(&(marker_idx, item_idx)) = self.tools.get(id) {
                self.fill_command(marker_idx, item_idx, update);
                return;
            }
        }
        if !grok_is_exec(update) {
            return;
        }
        let Some(command) = grok_command_line(update) else {
            return;
        };
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        let item_idx = self.trace.markers[marker_idx].items.len();
        self.trace.markers[marker_idx].items.push((
            at,
            TurnItem::Command {
                command,
                context: command_context(at, update.get("rawInput")),
                exit_code: None,
                output: None,
                end: crate::session::CommandEnd::Unspecified,
            },
        ));
        self.fill_command(marker_idx, item_idx, update);
        if !id.is_empty() {
            self.tools.insert(id.to_string(), (marker_idx, item_idx));
        }
    }

    /// edit / search_replace / write。失敗した更新はファイルを変えていないので外す。
    fn note_file(&mut self, update: &Value, at: u64) -> bool {
        let id = update.get("toolCallId").and_then(|x| x.as_str()).unwrap_or("");
        let found = if id.is_empty() {
            None
        } else {
            self.tools.get(id).copied()
        };
        if let Some((marker_idx, item_idx)) = found {
            let is_file = self
                .trace
                .markers
                .get(marker_idx)
                .and_then(|marker| marker.items.get(item_idx))
                .is_some_and(|(_, item)| matches!(item, TurnItem::FileChange { .. }));
            if !is_file {
                return false;
            }
            if grok_tool_failed(update) {
                self.remove_tool_item(marker_idx, item_idx, id);
            }
            return true;
        }
        let Some(change) = grok_file_change(update) else {
            return false;
        };
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return true;
        };
        let item_idx = self.trace.markers[marker_idx].items.len();
        self.trace.markers[marker_idx].items.push((at, change));
        if !id.is_empty() {
            self.tools.insert(id.to_string(), (marker_idx, item_idx));
        }
        if grok_tool_failed(update) {
            self.remove_tool_item(marker_idx, item_idx, id);
        }
        true
    }

    fn remove_tool_item(&mut self, marker_idx: usize, item_idx: usize, id: &str) {
        let Some(marker) = self.trace.markers.get_mut(marker_idx) else {
            return;
        };
        if item_idx >= marker.items.len() {
            return;
        }
        marker.items.remove(item_idx);
        for (marker, index) in self.tools.values_mut() {
            if *marker == marker_idx && *index > item_idx {
                *index -= 1;
            }
        }
        if !id.is_empty() {
            self.tools.remove(id);
        }
    }

    fn fill_command(&mut self, marker_idx: usize, item_idx: usize, update: &Value) {
        let Some(marker) = self.trace.markers.get_mut(marker_idx) else {
            return;
        };
        let Some((_, item)) = marker.items.get_mut(item_idx) else {
            return;
        };
        let TurnItem::Command { exit_code, output, end, .. } = item else {
            return;
        };
        match update.get("status").and_then(Value::as_str) {
            Some("failed") => {
                *exit_code = Some(1);
                *end = crate::session::CommandEnd::Failed;
            }
            Some("completed") => *end = crate::session::CommandEnd::Succeeded,
            _ => {}
        }
        if output.is_none() {
            if let Some(text) = grok_command_output(update) {
                *output = Some(text);
            }
        }
    }
}

/// `costUsdTicks` と `totalTokens` は読まない。
fn grok_turn_usage(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: json_num(usage.get("inputTokens")),
        cached_input: json_num(usage.get("cachedReadTokens")),
        cache_write: json_num(usage.get("cacheCreationTokens")),
        output: json_num(usage.get("outputTokens")),
        reasoning: json_num(usage.get("reasoningTokens")),
    }
}

fn grok_is_plan_tool(update: &Value) -> bool {
    if grok_meta_tool(update) == "todo_write" {
        return true;
    }
    if update.get("kind").and_then(|x| x.as_str()) == Some("think") {
        return true;
    }
    update
        .get("rawInput")
        .and_then(|raw| raw.get("todos"))
        .and_then(|todos| todos.as_array())
        .is_some()
}

fn grok_is_exec(update: &Value) -> bool {
    update.get("kind").and_then(|x| x.as_str()) == Some("execute")
        || grok_command_line(update).is_some()
        || update
            .get("_meta")
            .and_then(|meta| meta.get("x.ai/tool"))
            .and_then(|tool| tool.get("name"))
            .and_then(|name| name.as_str())
            == Some("run_terminal_command")
}

fn grok_tool_failed(update: &Value) -> bool {
    update.get("status").and_then(|x| x.as_str()) == Some("failed")
}

fn grok_meta_tool(update: &Value) -> &str {
    update
        .get("_meta")
        .and_then(|meta| meta.get("x.ai/tool"))
        .and_then(|tool| tool.get("name"))
        .and_then(|name| name.as_str())
        .unwrap_or("")
}

/// kind `edit`、または search_replace / write。行数は `line_count`。
fn grok_file_change(update: &Value) -> Option<TurnItem> {
    let name = grok_meta_tool(update);
    let kind = update.get("kind").and_then(|x| x.as_str()).unwrap_or("");
    let raw = update.get("rawInput");
    let file_path = raw
        .and_then(|raw| raw.get("file_path"))
        .and_then(|path| path.as_str())
        .unwrap_or("");
    let old = raw.and_then(|raw| raw.get("old_string")).and_then(|text| text.as_str());
    let new = raw.and_then(|raw| raw.get("new_string")).and_then(|text| text.as_str());
    let content = raw.and_then(|raw| raw.get("content")).and_then(|text| text.as_str());
    let has_edit = old.is_some() || new.is_some();
    let has_content = content.is_some();
    let named = matches!(name, "search_replace" | "write" | "edit");
    let shaped = !file_path.is_empty() && (has_edit || has_content);
    if !named && kind != "edit" && !shaped {
        return None;
    }
    let path = if !file_path.is_empty() {
        file_path
    } else {
        update
            .get("locations")
            .and_then(|locs| locs.as_array())
            .and_then(|locs| locs.first())
            .and_then(|loc| loc.get("path"))
            .and_then(|path| path.as_str())
            .unwrap_or("")
    };
    if path.is_empty() {
        return None;
    }
    let as_write = name == "write" || (has_content && !has_edit && name != "search_replace" && name != "edit");
    let (additions, deletions) = if as_write {
        (Some(line_count(content.unwrap_or(""))), None)
    } else {
        (Some(line_count(new.unwrap_or(""))), Some(line_count(old.unwrap_or(""))))
    };
    Some(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    })
}

fn grok_command_line(update: &Value) -> Option<String> {
    let command = update
        .get("rawInput")
        .and_then(|raw| raw.get("command"))
        .and_then(|command| command.as_str())
        .unwrap_or("")
        .trim();
    if command.is_empty() {
        None
    } else {
        Some(command.to_string())
    }
}

fn grok_command_output(update: &Value) -> Option<String> {
    let text = grok_output_text(update.get("content")?);
    if text.is_empty() {
        None
    } else {
        Some(trunc_output(&text))
    }
}

fn grok_output_text(content: &Value) -> String {
    let mut out = String::new();
    grok_collect_text(content, &mut out);
    out
}

fn grok_collect_text(value: &Value, out: &mut String) {
    if let Some(text) = value.as_str() {
        grok_push_piece(out, text);
        return;
    }
    if let Some(blocks) = value.as_array() {
        for block in blocks {
            grok_collect_text(block, out);
        }
        return;
    }
    if let Some(inner) = value.get("content") {
        grok_collect_text(inner, out);
        return;
    }
    if let Some(text) = value.get("text").and_then(|text| text.as_str()) {
        grok_push_piece(out, text);
    }
}

fn grok_push_piece(out: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(text);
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
    use crate::provider_paths::ProviderPaths;

    let mut roots = Vec::new();
    let native = ProviderPaths::native(home);
    #[cfg(windows)]
    let (distros, wsl_homes) = wsl_homes();
    #[cfg(windows)]
    let wsl: Vec<_> = distros.iter().filter_map(|distro| {
        let location = crate::agent::location::Location::Wsl { distro: distro.clone() };
        ProviderPaths::resolve(home, &location).ok()
    }).collect();
    for plugin in crate::plugins::load(home) {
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
                ("cursor", crate::plugins::CURSOR_DESKTOP_DB) => {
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
                    add(crate::plugins::expand_root(home, spec), kind);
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

fn claude_status_dir(root: &ScanRoot) -> Option<PathBuf> {
    if root.runtime != "claude" {
        return None;
    }
    if root.path.ends_with("projects") {
        return root.path.parent().map(|path| path.join("sessions"));
    }
    root.path.ancestors()
        .find(|path| path.ends_with(".claude"))
        .map(|path| path.join("sessions"))
}

pub(crate) fn claude_status_roots(roots: &[ScanRoot]) -> Vec<ScanRoot> {
    let mut seen = HashSet::new();
    roots
        .iter()
        .filter_map(claude_status_dir)
        .filter(|path| seen.insert(path.clone()))
        .map(|path| ScanRoot {
            path,
            runtime: String::new(),
            kind: "claude-status".into(),
        })
        .collect()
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

    pub(crate) fn collect(
        &mut self,
        roots: &[ScanRoot],
        changed: &HashSet<PathBuf>,
        budget: usize,
        claude: &ClaudeStatuses,
    ) -> Vec<Agent> {
        // 監視の差分は他の走査の一覧で代用できない。共有キャッシュが空くまで待つ。
        let _scan = SCANNING.lock().unwrap_or_else(|error| error.into_inner());
        self.collect_locked(roots, changed, budget, claude, false)
    }

    pub(crate) fn external_sessions(
        &mut self, roots: &[ScanRoot], changed: &HashSet<PathBuf>, claude: &ClaudeStatuses,
    ) -> Vec<Agent> {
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
        if provider_scan {
            if let Ok(mut warnings) = WARNINGS.lock() {
                warnings.clear();
            }
        }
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

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum ClaudeStatus {
    Idle,
    Busy,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeSessionRecord {
    pid: u32,
    session_id: String,
    proc_start: Option<String>,
    status: ClaudeStatus,
    updated_at: Option<u64>,
    status_updated_at: Option<u64>,
    #[serde(skip)]
    stopped: bool,
}

impl ClaudeSessionRecord {
    fn alive(&self, proc_root: Option<&Path>) -> bool {
        if let Some(proc_root) = proc_root {
            self.proc_start.as_deref().is_some_and(|start| {
                fs::read_to_string(proc_root.join(self.pid.to_string()).join("stat"))
                    .ok()
                    .and_then(|stat| {
                        // comm に空白や括弧が入る。最後の ')' の後は field 3 から。
                        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
                        let state = fields.next()?;
                        Some(!matches!(state, "Z" | "X") && fields.nth(18) == Some(start))
                    })
                    .unwrap_or(false)
            })
        } else {
            cfg!(any(windows, target_os = "macos")) && crate::sys::pid_alive(self.pid)
        }
    }
}

#[derive(Default)]
struct ClaudeSessions {
    proc_root: Option<PathBuf>,
    records: HashMap<u32, ClaudeSessionRecord>,
    statuses: HashMap<String, ClaudeStatus>,
}

pub(crate) struct ClaudeStatuses {
    dirs: HashMap<PathBuf, ClaudeSessions>,
    next_check: Instant,
}

impl ClaudeStatuses {
    pub(crate) fn new(now: Instant) -> Self {
        Self { dirs: HashMap::new(), next_check: now + CLAUDE_STATUS_REFRESH }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        (!self.dirs.is_empty()).then_some(self.next_check)
    }

    fn status(&self, dir: &Path, id: &str) -> Option<ClaudeStatus> {
        self.dirs.get(dir)?.statuses.get(id).copied()
    }

    pub(crate) fn refresh(
        &mut self,
        roots: &[ScanRoot],
        changed: &HashSet<PathBuf>,
        fallback: &HashSet<PathBuf>,
        now: Instant,
        proc_root: impl Fn(&Path) -> Option<PathBuf>,
    ) -> bool {
        let previous = self.dirs.len();
        self.dirs.retain(|dir, _| roots.iter().any(|root| root.kind == "claude-status" && &root.path == dir));
        let mut updated = previous != self.dirs.len();
        let due = now >= self.next_check;
        if due {
            self.next_check = now + CLAUDE_STATUS_REFRESH;
        }
        for root in roots.iter().filter(|root| root.kind == "claude-status") {
            let first = !self.dirs.contains_key(&root.path);
            let sessions = self.dirs.entry(root.path.clone()).or_insert_with(|| ClaudeSessions {
                proc_root: proc_root(&root.path),
                ..ClaudeSessions::default()
            });
            let refresh_records = first || changed.contains(&root.path);
            if refresh_records || due && fallback.contains(&root.path) {
                sessions.reload(&root.path, refresh_records);
            } else if !due || !sessions.recheck_busy() {
                continue;
            }
            let statuses = sessions.effective_statuses();
            if statuses != sessions.statuses {
                sessions.statuses = statuses;
                updated = true;
            }
        }
        updated
    }
}

pub(crate) fn claude_proc_root(_dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    return Some(PathBuf::from("/proc"));
    #[cfg(windows)]
    return wsl_linux_path(_dir).map(|(distro, _)| PathBuf::from(format!(r"\\wsl.localhost\{distro}\proc")));
    #[cfg(not(any(target_os = "linux", windows)))]
    None
}

impl ClaudeSessions {
    fn reload(&mut self, dir: &Path, check_idle: bool) {
        let mut records = HashMap::new();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(pid) = path.file_stem().and_then(|name| name.to_str()).and_then(|name| name.parse::<u32>().ok()) else {
                continue;
            };
            let Some(mut record) = fs::File::open(&path).ok().and_then(|file| {
                serde_json::from_reader::<_, ClaudeSessionRecord>(BufReader::new(file).take(16 * 1024)).ok()
            }) else {
                continue;
            };
            if pid == 0 || record.pid != pid {
                continue;
            }
            // 監視中に終わった busy は、ログが新しくても実行中に戻さない。
            if (record.status == ClaudeStatus::Busy || check_idle)
                && !record.alive(self.proc_root.as_deref())
            {
                if record.status != ClaudeStatus::Busy || !self.records.get(&pid).is_some_and(|old| {
                    old.status == ClaudeStatus::Busy
                        && old.session_id == record.session_id && old.proc_start == record.proc_start
                }) {
                    continue;
                }
                record.stopped = true;
            }
            records.insert(pid, record);
        }
        self.records = records;
    }

    fn recheck_busy(&mut self) -> bool {
        let mut stopped = false;
        for record in self.records.values_mut() {
            if record.status == ClaudeStatus::Busy
                && !record.stopped && !record.alive(self.proc_root.as_deref())
            {
                record.stopped = true;
                stopped = true;
            }
        }
        stopped
    }

    fn effective_statuses(&self) -> HashMap<String, ClaudeStatus> {
        let mut statuses = HashMap::new();
        for record in self.records.values() {
            let at = record.status_updated_at.or(record.updated_at).unwrap_or_default();
            let status = if record.stopped { ClaudeStatus::Idle } else { record.status };
            let state = (!record.stopped, at, status);
            statuses.entry(record.session_id.clone()).and_modify(|current| {
                *current = state.max(*current);
            }).or_insert(state);
        }
        statuses.into_iter().map(|(id, (_, _, status))| (id, status)).collect()
    }
}

fn apply_claude_status(agent: &mut Agent, status: ClaudeStatus) {
    agent.status = if !agent.permit.kind.is_empty() {
        "waiting"
    } else {
        match status {
            ClaudeStatus::Busy => "running",
            ClaudeStatus::Idle => "idle",
        }
    }.into();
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

// 走査で見つけた健全性の警告(DB/WAL の異常肥大など)。UI がバナーで出す。
static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn warnings() -> Vec<String> {
    WARNINGS.lock().map(|w| w.clone()).unwrap_or_default()
}

fn warn_push(msg: String) {
    if let Ok(mut g) = WARNINGS.lock() {
        if !g.contains(&msg) {
            g.push(msg);
        }
    }
}

// WAL が異常に育っている=チェックポイントが滞っている可能性。
fn wal_note(db: &Path) {
    let Ok(m) = fs::metadata(wal_path(db)) else {
        return;
    };
    const WAL_WARN: u64 = 512 * 1024 * 1024;
    if m.len() > WAL_WARN {
        warn_push(format!(
            "{}: WAL が {:.1}GB あります。DB 側のチェックポイントが滞っている可能性があります",
            db.display(),
            m.len() as f64 / 1_073_741_824.0
        ));
    }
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

pub(crate) fn skip_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules"
            | ".git"
            | ".svn"
            | ".hg"
            | "dist"
            | "build"
            | "target"
            | ".next"
            | ".turbo"
            | ".cache"
            | "Cache"
            | "logs"
            | "log"
            | "vendor"
            | "__pycache__"
            | ".venv"
            | "venv"
            | "coverage"
            | "DerivedData"
            | ".gradle"
            | ".yarn"
            | "tmp"
            | "temp"
            | ".idea"
            | "Pods"
            | "bower_components"
            | "workspaceStorage"
            | "globalStorage"
            | "CachedData"
            | "GPUCache"
            | "Code Cache"
            | "Service Worker"
            | "blob_storage"
            | "CacheStorage"
            | "DawnCache"
            | "GrShaderCache"
            | ".pnpm"
            | ".output"
    )
}

// Windows: WSL distro のホーム UNC (\\wsl.localhost\<distro>\home\<user>) を列挙
#[cfg(windows)]
fn wsl_homes() -> (Vec<String>, Vec<PathBuf>) {
    type Homes = (Vec<String>, Vec<PathBuf>);
    static CACHE: Mutex<Option<(Instant, Homes)>> = Mutex::new(None);
    let mut cached = CACHE.lock().unwrap();
    if let Some((_, homes)) = cached.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(120)) {
        return homes.clone();
    }
    let mut distros = Vec::new();
    for base in [r"\\wsl.localhost", r"\\wsl$"] {
        if let Ok(rd) = fs::read_dir(base) {
            for d in rd.flatten() {
                let name = d.file_name().to_string_lossy().into_owned();
                if crate::agent::location::is_user_distro(&name) {
                    distros.push(name);
                }
            }
        }
        if !distros.is_empty() {
            break;
        }
    }
    // 9P サーバによってはルート列挙が空を返すので wsl.exe -l -q にフォールバック
    if distros.is_empty() {
        use crate::agent::location::{capture_wsl, is_user_distro, parse_quiet_distros, quiet_distro_query};
        if let Ok(out) = capture_wsl(&quiet_distro_query().args) {
            for name in parse_quiet_distros(&out) {
                if is_user_distro(&name) {
                    distros.push(name);
                }
            }
        }
    }
    let mut out = Vec::new();
    for d in &distros {
        let before = out.len();
        for base in [r"\\wsl.localhost", r"\\wsl$"] {
            if let Ok(users) = fs::read_dir(format!(r"{base}\{d}\home")) {
                for u in users.flatten() {
                    out.push(u.path());
                }
            }
            if out.len() > before {
                break;
            }
        }
    }
    distros.sort_unstable();
    distros.dedup();
    out.sort_unstable();
    out.dedup();
    crate::dlog::kv(
        "wsl.homes",
        &[
            ("distros", &distros.join(",")),
            ("homes", &out.len().to_string()),
        ],
    );
    let homes = (distros, out);
    *cached = Some((Instant::now(), homes.clone()));
    homes
}

/// sai の run.json 探索。<dir>/.sai/runs/<id>/run.json を探す。
/// .sai はプロジェクトルート直下にしか置かれないので、.git/.sai を持つ
/// ディレクトリ(=プロジェクトルート)より深くは降りない。9P 越しの
/// WSL ファイルシステムでも全ファイル列挙せずに済む。
fn walk_sai_runs(root: &Path, now: u128) -> Vec<Cand> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut visited = HashMap::new();
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH + 4 || !visit_session_dir(&dir, depth, &mut visited) {
            continue;
        }
        if dir.file_name().and_then(|n| n.to_str()) == Some(".sai") {
            collect_sai_run_jsons(&dir, now, &mut out);
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut boundary = false;
        let mut subs = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_str().unwrap_or("");
            let path = e.path();
            let ft = e.file_type().and_then(|kind| {
                if kind.is_symlink() { fs::metadata(&path).map(|meta| meta.file_type()) } else { Ok(kind) }
            }).map(|kind| (kind.is_dir(), kind.is_file())).unwrap_or_default();
            if name == ".git" && ft.0 || name == ".sai" && ft.0 {
                boundary = true;
                if name == ".sai" {
                    collect_sai_run_jsons(&path, now, &mut out);
                }
            } else if name == ".git" && ft.1 {
                boundary = true;
            } else if ft.0 && !name.starts_with('.') && !skip_dir(name) {
                subs.push(path);
            }
        }
        if boundary {
            continue;
        }
        for s in subs {
            stack.push((s, depth + 1));
        }
    }
    // 新しい順に400件まで(走査順打ち切りだと新しい run が番外に落ちる)
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    out.truncate(400);
    out
}

fn collect_sai_run_jsons(sai_dir: &Path, now: u128, out: &mut Vec<Cand>) {
    let Ok(runs) = fs::read_dir(sai_dir.join("runs")) else {
        return;
    };
    for r in runs.flatten() {
        let p = r.path().join("run.json");
        let Ok(meta) = fs::metadata(&p) else {
            continue;
        };
        if meta.len() == 0 {
            continue;
        }
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        if now.saturating_sub(modified) > walk_ms() {
            continue;
        }
        out.push(Cand {
            path: p,
            mtime: modified,
            len: meta.len(),
        });
    }
}

#[derive(Clone, Copy)]
enum FileKind {
    Jsonl,
    Json,
    Db,
    SaiRun,
}

pub(crate) fn visit_session_dir(
    path: &Path,
    depth: usize,
    visited: &mut HashMap<PathBuf, usize>,
) -> bool {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let shortest = visited.entry(canonical).or_insert(usize::MAX);
    if depth >= *shortest {
        return false;
    }
    *shortest = depth;
    true
}

fn walk_files(root: &Path, kind: FileKind, now: u128, history: bool) -> Vec<Cand> {
    if !root.exists() {
        return vec![];
    }
    let mut out = Vec::new();
    // sai の run は <repo>/.sai/runs/<id>/run.json。ghq 配下なら root から深い
    let depth = if matches!(kind, FileKind::SaiRun) {
        MAX_DEPTH + 4
    } else {
        MAX_DEPTH
    };
    let mut visited = HashMap::new();
    let walker = WalkDir::new(root)
        .max_depth(depth)
        .follow_links(true)
        .sort_by(|a, b| a.path_is_symlink().cmp(&b.path_is_symlink()).then_with(|| a.file_name().cmp(b.file_name())))
        .into_iter()
        .filter_entry(|e| {
            if e.file_type().is_dir() {
                if e.depth() == 0 {
                    return visit_session_dir(e.path(), e.depth(), &mut visited);
                }
                let name = e.file_name().to_str().unwrap_or("");
                // sai 探索では .sai 以外の隠し dir は入らない(9P/ネットワーク経由でも軽くする)
                if matches!(kind, FileKind::SaiRun) && name.starts_with('.') && name != ".sai" {
                    return false;
                }
                !skip_dir(name) && visit_session_dir(e.path(), e.depth(), &mut visited)
            } else {
                true
            }
        });
    let mut logged_err = false;
    let mut seen_files = HashSet::new();
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                if !logged_err && e.loop_ancestor().is_none() {
                    logged_err = true;
                    crate::dlog::kv(
                        "walk.err",
                        &[("r", &root.to_string_lossy()), ("e", &e.to_string())],
                    );
                }
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_file() {
            continue;
        }
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let ok = match kind {
            FileKind::Jsonl => path.extension().and_then(|s| s.to_str()) == Some("jsonl"),
            FileKind::Json => {
                path.extension().and_then(|s| s.to_str()) == Some("json") && name != "auth.json"
            }
            FileKind::Db => name == "store.db" || name == "opencode.db",
            FileKind::SaiRun => {
                name == "run.json" && {
                    // <root>/.sai/runs/<runId>/run.json — 親から順に <runId>, runs, .sai
                    let mut a = path.ancestors();
                    a.next();
                    a.next();
                    a.next().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("runs")
                        && a.next().and_then(|p| p.file_name()).and_then(|n| n.to_str())
                            == Some(".sai")
                }
            }
        };
        if !ok {
            continue;
        }
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let len = meta.len();
        if len == 0 {
            continue;
        }
        if matches!(kind, FileKind::Json) && len > MAX_JSON {
            continue;
        }
        // Db は store.db / opencode.db の2名だけで、読むのはインデックス済みテーブル。
        // サイズで弾くと大きい DB の runtime が丸ごと見えなくなる(opencode.db は GB 級になりうる)
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        if (!history && now.saturating_sub(modified) > walk_ms())
            || !seen_files.insert(fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()))
        {
            continue;
        }
        out.push(Cand {
            path: path.to_path_buf(),
            mtime: modified,
            len,
        });
    }
    // 新しい順に400件まで。走査順で打ち切ると、大量ファイルのある
    // root(codex等)では新しいセッションが番外に落ちて見えなくなる
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    if !history { out.truncate(400); }
    out
}

fn take_cached_or_parse(
    mut cands: Vec<Cand>,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    kind: FileKind,
) -> Vec<Agent> {
    cands.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    let mut out = Vec::new();
    let mut miss = Vec::new();
    {
        let cache = match cache().lock() {
            Ok(c) => c,
            Err(_) => return out,
        };
        for c in cands {
            let key = c.path.to_string_lossy().into_owned();
            seen.insert(key.clone());
            let sidecar = claude_subagent_parent(&c.path, runtime)
                .and_then(|_| file_stamp(&c.path.with_extension("meta.json")));
            if let Some(hit) = cache.files.get(&key) {
                if hit.mtime == c.mtime && hit.len == c.len && hit.sidecar == sidecar {
                    let mut s = hit.agent.clone();
                    touch_status(&mut s, now);
                    out.push(s);
                    continue;
                }
            }
            miss.push((key, c, sidecar));
        }
    }
    for (key, c, sidecar) in miss {
        if *budget == 0 {
            if let Ok(cache) = cache().lock() {
                if let Some(hit) = cache.files.get(&key) {
                    let mut s = hit.agent.clone();
                    touch_status(&mut s, now);
                    out.push(s);
                }
            }
            continue;
        }
        *budget = budget.saturating_sub(1);
        let parsed = match kind {
            FileKind::Jsonl => parse_jsonl(&c.path, runtime, c.mtime, now, false),
            FileKind::Json => parse_json_file(&c.path, runtime, c.mtime, now),
            FileKind::Db => None,
            FileKind::SaiRun => parse_sai_run(&c.path, c.mtime, now),
        };
        if let Some(mut agent) = parsed {
            agent.runtime = runtime.into();
            let slim = slim_agent(&agent);
            if let Ok(mut cache) = cache().lock() {
                cache.files.insert(
                    key,
                    CachedFile {
                        mtime: c.mtime,
                        len: c.len,
                        agent: slim.clone(),
                        sidecar,
                    },
                );
            }
            out.push(slim);
        }
    }
    out
}

fn parse_json_file(path: &Path, runtime: &str, modified: u128, now: u128) -> Option<Agent> {
    let raw = fs::read_to_string(path).ok()?;
    parse_hisyocode(&raw, path, now).or_else(|| parse_loose_json(&raw, path, runtime, modified, now))
}

// sai(SuperAIAgent)の run.json — RunRecord { id,status,task,cwd,pid,model,createdAt,updatedAt,result,error }
fn parse_sai_run(path: &Path, modified: u128, now: u128) -> Option<Agent> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let rid = v.get("id").and_then(|x| x.as_str())?.to_string();
    let cwd = v.get("cwd").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let task = v.get("task").and_then(|x| x.as_str()).unwrap_or("");
    let model = v
        .get("model")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let created = v
        .get("createdAt")
        .and_then(|x| x.as_str())
        .and_then(datetime_ms)
        .unwrap_or(modified as u64);
    let beat = v
        .get("updatedAt")
        .and_then(|x| x.as_str())
        .and_then(datetime_ms)
        .unwrap_or(modified as u64)
        .max(created);
    let raw_status = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
    let pid = v
        .get("pid")
        .and_then(|x| x.as_u64())
        .map(|p| p as u32)
        .filter(|p| *p > 0);
    // run.json が running のまま残ってもプロセスが死んでいれば放置された残骸
    let alive = pid.map(pid_alive).unwrap_or(false);
    let fresh = now.saturating_sub(beat as u128) < RUNNING_MS;
    let status = match raw_status {
        "running" => {
            if alive && fresh {
                "running"
            } else if alive {
                "waiting"
            } else {
                "idle"
            }
        }
        "waiting_approval" => {
            if alive {
                "waiting"
            } else {
                "idle"
            }
        }
        "failed" => "error",
        // cancelled を done にすると session 側が Completed になる。
        "cancelled" => "interrupted",
        "completed" => "done",
        _ => "idle",
    };
    let result_text = v.get("result").and_then(|x| x.as_str());
    let error_text = v
        .get("error")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty());
    let last = error_text.or(result_text).unwrap_or("—");
    let mut turns = Vec::new();
    if !task.is_empty() {
        turns.push(Turn {
            id: format!("{rid}:user"),
            at: created,
            role: "user".into(),
            text: task.to_string(),
            reasoning: String::new(),
            images: vec![],
        });
    }
    if let Some(text) = result_text.filter(|s| !s.is_empty()) {
        turns.push(Turn {
            id: format!("{rid}:assistant"),
            at: beat,
            role: "assistant".into(),
            text: text.to_string(),
            reasoning: String::new(),
            images: vec![],
        });
    }
    if raw_status == "failed" {
        if let Some(text) = error_text {
            turns.push(Turn {
                id: format!("{rid}:error"),
                at: beat,
                role: "error".into(),
                text: text.to_string(),
                reasoning: String::new(),
                images: vec![],
            });
        }
    }
    let slug = Path::new(&cwd)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| rid.clone());
    let name = if task.is_empty() {
        slug.clone()
    } else {
        clip(task, 60)
    };
    Some(Agent {
        id: format!("sai:{rid}"),
        name,
        title_from_provider: false,
        slug,
        status: status.into(),
        runtime: "sai".into(),
        model,
        provider: String::new(),
        task: clip(task, 80),
        last_event: clip(last, 100),
        started_at: created,
        last_beat_at: beat,
        tokens_in: 0,
        tokens_out: 0,
        token_stats: TokenUse::default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[created, beat], now),
        waiting_notified: false,
        session_id: format!("{cwd}:{rid}"),
        cwd,
        path: path.to_string_lossy().into(),
        turns,
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}

fn link_parents(mut agents: Vec<Agent>) -> Vec<Agent> {
    for agent in &mut agents {
        if !is_spawned_sub(agent) {
            agent.parent_id.clear();
        }
    }
    let mut by_sid: HashMap<String, usize> = HashMap::new();
    for (i, s) in agents.iter().enumerate() {
        if !s.session_id.is_empty() {
            if is_spawned_sub(s) {
                by_sid.entry(s.session_id.clone()).or_insert(i);
            } else {
                by_sid.insert(s.session_id.clone(), i);
            }
        }
        by_sid.entry(s.id.clone()).or_insert(i);
    }
    link_logged_parents(&mut agents);
    let mut occupied: HashMap<usize, usize> = HashMap::new();
    for i in 0..agents.len() {
        let pid = agents[i].parent_id.clone();
        if pid.is_empty() {
            continue;
        }
        if let Some(&j) = by_sid.get(&pid) {
            if j != i {
                *occupied.entry(j).or_default() += 1;
            }
        }
    }
    let mut pending: Vec<usize> = agents
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            is_spawned_sub(s)
                && s.parent_id.is_empty()
        })
        .map(|(i, _)| i)
        .collect();
    pending.sort_by_key(|&i| agents[i].started_at);
    for i in pending {
        let key = link_key(&agents[i]);
        let t = agents[i].started_at;
        let mut best: Option<(usize, usize, u64)> = None;
        for (j, s) in agents.iter().enumerate() {
            if j == i || is_spawned_sub(s) || s.runtime != agents[i].runtime {
                continue;
            }
            if link_key(s) != key {
                continue;
            }
            if s.started_at > t {
                continue;
            }
            let occ = occupied.get(&j).copied().unwrap_or(0);
            let dt = t.saturating_sub(s.started_at);
            match best {
                Some((_, bocc, bdt)) if (occ, dt) >= (bocc, bdt) => {}
                _ => best = Some((j, occ, dt)),
            }
        }
        if let Some((j, _, _)) = best {
            let pid = if !agents[j].session_id.is_empty() {
                agents[j].session_id.clone()
            } else {
                agents[j].id.clone()
            };
            agents[i].parent_id = pid;
            *occupied.entry(j).or_default() += 1;
            if agents[i].agent_kind.is_empty() {
                agents[i].agent_kind = "サブ".into();
            }
        }
    }
    agents
}

pub(crate) fn scan_session_id(agent: &Agent) -> &str {
    if agent.session_id.is_empty() { &agent.id } else { &agent.session_id }
}

#[path = "agy_scan.rs"]
mod agy_scan;

#[derive(PartialEq, Eq)]
struct EvidenceSource {
    path: String,
    file: (SystemTime, u64),
    wal: Option<(SystemTime, u64)>,
}

struct ParentEvidence {
    sources: Vec<EvidenceSource>,
    candidates: Vec<String>,
    found: HashMap<String, u64>,
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn link_logged_parents(agents: &mut [Agent]) {
    let mut matches = vec![Vec::new(); agents.len()];
    let mut evidence = cache().lock().map(|mut c| std::mem::take(&mut c.parent_evidence))
        .unwrap_or_default();
    let mut next_evidence = HashMap::new();
    for (parent_index, parent) in agents.iter().enumerate() {
        let mut candidates: Vec<_> = agents.iter().enumerate().filter(|(_, child)| {
            parent.runtime != child.runtime
                && child.parent_id.is_empty()
                && !child.session_id.is_empty()
                && parent.started_at > 0
                && parent.started_at < child.started_at
                && child.started_at <= parent.last_beat_at
        }).map(|(i, child)| (child.session_id.as_str(), i)).collect();
        if candidates.is_empty() {
            continue;
        }

        let sources: Vec<_> = if parent.chain.len() > 1 {
            parent.chain.iter().collect()
        } else {
            vec![&parent.path]
        }.into_iter().filter_map(|path| {
            let p = Path::new(path);
            let wal = match p.extension().and_then(|ext| ext.to_str()) {
                Some("jsonl") => None,
                _ if parent.runtime == "opencode" => file_stamp(&wal_path(p)),
                Some("db") if parent.runtime == "agy" => file_stamp(&wal_path(p)),
                _ => return None,
            };
            Some(EvidenceSource { path: path.clone(), file: file_stamp(p)?, wal })
        }).collect();
        if sources.is_empty() {
            continue;
        }

        candidates.sort_unstable();
        let names: Vec<_> = candidates.iter().map(|(id, _)| *id).collect();
        let proof = match evidence.remove(&parent.id) {
            Some(hit) if hit.sources == sources && hit.candidates == names => hit,
            _ => {
                let mut found = HashMap::<String, u64>::new();
                for source in &sources {
                    let mut mentioned = HashSet::new();
                    let active_until = visit_logged_tools(parent, Path::new(&source.path), &mut |text| {
                        for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
                            if names.binary_search(&token).is_ok() {
                                mentioned.insert(token.to_owned());
                            }
                        }
                    });
                    for id in mentioned {
                        let until = found.entry(id).or_default();
                        *until = (*until).max(active_until);
                    }
                }
                ParentEvidence {
                    sources,
                    candidates: names.into_iter().map(str::to_owned).collect(),
                    found,
                }
            }
        };
        for (id, child) in candidates {
            if proof.found.get(id).is_some_and(|&until| agents[child].started_at <= until) {
                matches[child].push(parent_index);
            }
        }
        next_evidence.insert(parent.id.clone(), proof);
    }
    if let Ok(mut c) = cache().lock() {
        c.parent_evidence = next_evidence;
    }

    let mut linked = 0;
    for (child, sources) in matches.into_iter().enumerate() {
        if let [parent] = sources.as_slice() {
            agents[child].parent_id = scan_session_id(&agents[*parent]).to_owned();
            agents[child].agent_kind = "サブ".into();
            linked += 1;
        }
    }
    if linked > 0 {
        crate::dlog::kv("scan.parents", &[("linked", &linked.to_string())]);
    }
}

fn visit_logged_tools(parent: &Agent, path: &Path, observe: &mut impl FnMut(&str)) -> u64 {
    if path.extension().is_some_and(|ext| ext == "jsonl") {
        let Ok(file) = fs::File::open(path) else { return 0 };
        let mut last_timestamped_row = String::new();
        let mut last_tool_at = 0;
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if line.contains(r#""timestamp""#) {
                last_timestamped_row.clone_from(&line);
            }
            // 一覧の head/tail に入らないツール応答も照合する。
            if !["tool_use", "tool_result", "function_call", "custom_tool_call"]
                .iter().any(|kind| line.contains(kind))
            {
                continue;
            }
            let Ok(row) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(at) = parse_time(row.get("timestamp")) else { continue };
            if at < parent.started_at || at > parent.last_beat_at {
                continue;
            }
            last_tool_at = last_tool_at.max(at);
            if let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) {
                for block in blocks {
                    let field = match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => "input",
                        Some("tool_result") => "content",
                        _ => continue,
                    };
                    if let Some(tool) = block.get(field) {
                        visit_tool_text(tool, observe);
                    }
                }
            }
            if row.get("type").and_then(Value::as_str) == Some("response_item") {
                let payload = &row["payload"];
                let field = match payload.get("type").and_then(Value::as_str) {
                    Some("function_call") => "arguments",
                    Some("custom_tool_call") => "input",
                    Some("function_call_output" | "custom_tool_call_output") => "output",
                    _ => continue,
                };
                if let Some(tool) = payload.get(field) {
                    visit_tool_text(tool, observe);
                }
            }
        }
        return serde_json::from_str::<Value>(&last_timestamped_row).ok()
            .and_then(|row| parse_time(row.get("timestamp")))
            .unwrap_or(last_tool_at);
    }
    if parent.runtime == "agy" {
        agy_scan::tools(path, observe);
    } else if parent.runtime == "opencode" {
        let Ok(conn) = open_scan_db(path) else { return 0 };
        let Ok(mut stmt) = conn.prepare("SELECT data FROM part WHERE session_id=?1 AND json_extract(data,'$.type')='tool'") else { return 0 };
        let Ok(rows) = stmt.query_map([&parent.session_id], |row| row.get::<_, String>(0)) else { return 0 };
        for row in rows.flatten() {
            let Ok(part) = serde_json::from_str::<Value>(&row) else { continue };
            for field in ["/state/input", "/state/output"] {
                if let Some(tool) = part.pointer(field) {
                    visit_tool_text(tool, observe);
                }
            }
        }
    }
    parent.last_beat_at
}

fn visit_tool_text(value: &Value, observe: &mut impl FnMut(&str)) {
    match value {
        Value::String(text) => observe(text),
        Value::Object(object) => {
            for value in object.values() {
                visit_tool_text(value, observe);
            }
        }
        Value::Array(array) => {
            for value in array {
                visit_tool_text(value, observe);
            }
        }
        _ => {}
    }
}

fn link_key(s: &Agent) -> String {
    let cwd = s.cwd.trim();
    if !cwd.is_empty() {
        if let Some(b) = Path::new(cwd).file_name().and_then(|x| x.to_str()) {
            if !looks_like_year(b) {
                return format!("cwd:{cwd}");
            }
        } else {
            return format!("cwd:{cwd}");
        }
    }
    Path::new(&s.path)
        .parent()
        .map(|p| format!("dir:{}", p.to_string_lossy()))
        .unwrap_or_else(|| s.runtime.clone())
}

pub(crate) fn is_spawned_sub(s: &Agent) -> bool {
    spawned_sub(&s.agent_kind, &s.model, &s.runtime)
}

fn spawned_sub(kind: &str, model: &str, runtime: &str) -> bool {
    let k = kind.to_ascii_lowercase();
    let md = model.to_ascii_lowercase();
    let rt = runtime.to_ascii_lowercase();
    rt.contains("auto-review")
        || rt.contains("subagent")
        || md.contains("auto-review")
        || md.contains("subagent")
        || k.contains("auto-review")
        || k.contains("subagent")
        || k.contains("sub_agent")
        || k.contains("sidechain")
        || k == "サブ"
}

fn looks_like_sub_kind(s: &str) -> bool {
    let s = s.to_ascii_lowercase();
    s.contains("auto-review")
        || s.contains("subagent")
        || s.contains("sub_agent")
        || s.contains("sidechain")
        || s == "sub"
        || s == "worker"
}

// resume/fork で会話が別ファイルに裂けたとき、後続ファイルを元のエージェントに畳み込む。
// 手がかりは2つ: hisyocode が送った記録(~/.hisyocode/sends.jsonl)と、
// claude 系のファイルが持つ fork 元を指す leafUuid/parentUuid。
fn link_continuations(agents: &mut Vec<Agent>) {
    link_continuations_inner(agents, &crate::send::marks());
}

fn link_continuations_inner(agents: &mut Vec<Agent>, marks: &[crate::send::SentMark]) {
    for a in agents.iter_mut() {
        if is_spawned_sub(a) || a.session_id.is_empty() || a.first_text.is_empty() {
            continue;
        }
        if let Some(m) = marks.iter().rev().find(|m| {
            !m.session_id.is_empty()
                && m.runtime == a.runtime
                && m.session_id != a.session_id
                && same_cwd(&m.cwd, &a.cwd)
                && a.started_at + 60_000 >= m.at
                && text_match(&a.first_text, &m.text)
        }) {
            a.continues = m.session_id.clone();
        }
    }
    let mut tail_map: HashMap<String, String> = HashMap::new();
    for a in agents.iter() {
        if !is_spawned_sub(a) && !a.tail_uuid.is_empty() && !a.session_id.is_empty() {
            tail_map.insert(a.tail_uuid.clone(), a.session_id.clone());
        }
    }
    for a in agents.iter_mut() {
        if !is_spawned_sub(a) && a.continues.is_empty() && !a.head_uuid.is_empty() {
            if let Some(sid) = tail_map.get(&a.head_uuid) {
                if *sid != a.session_id {
                    a.continues = sid.clone();
                }
            }
        }
    }
}

fn same_cwd(a: &str, b: &str) -> bool {
    let a = a.trim().trim_end_matches('/');
    let b = b.trim().trim_end_matches('/');
    !a.is_empty() && a == b
}

fn norm_head(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

fn text_match(first: &str, sent: &str) -> bool {
    let a = norm_head(first);
    let b = norm_head(sent);
    a.chars().count() >= 8 && b.chars().count() >= 8 && (a.starts_with(&b) || b.starts_with(&a))
}

fn dedupe(agents: Vec<Agent>) -> Vec<Agent> {
    let mut by_sid: HashMap<(String, String), usize> = HashMap::new();
    for (i, a) in agents.iter().enumerate() {
        if !a.session_id.is_empty() {
            by_sid
                .entry((a.runtime.clone(), a.session_id.clone()))
                .or_insert(i);
        }
    }
    // continues を辿って根の session_id を取る。根が今回の一覧に居なくても
    // 辿れた最後の id を使う(畳み込みキーとしては十分)
    let roots: Vec<String> = agents
        .iter()
        .map(|a| {
            let mut cur = a.session_id.clone();
            let mut next = a.continues.clone();
            let mut seen = HashSet::new();
            while !next.is_empty() && seen.insert(next.clone()) {
                cur = next.clone();
                next = by_sid
                    .get(&(a.runtime.clone(), cur.clone()))
                    .map(|&i| agents[i].continues.clone())
                    .unwrap_or_default();
            }
            cur
        })
        .collect();
    let mut map: std::collections::BTreeMap<String, Agent> = std::collections::BTreeMap::new();
    for (mut a, root) in agents.into_iter().zip(roots) {
        let key = if a.agent_kind == "サブ" && a.runtime == "claude" {
            format!("{}:{}", a.runtime, a.path)
        } else if !root.is_empty() && root != "store" && root != "updates" {
            format!("{}:{}", a.runtime, root)
        } else {
            format!("{}:{}:{}", a.runtime, a.slug, a.name)
        };
        if a.chain.is_empty() {
            a.chain = vec![a.path.clone()];
        }
        match map.get_mut(&key) {
            // 同じ会話のファイル版があれば、既存の詳細表示を使う。
            Some(prev) if is_cursor_desktop(prev) || is_cursor_desktop(&a) => {
                if !is_cursor_desktop(&a) || (is_cursor_desktop(prev) && a.last_beat_at > prev.last_beat_at) {
                    *prev = a;
                }
            }
            Some(prev) => merge_agent(prev, a, &root),
            None => {
                map.insert(key, a);
            }
        }
    }
    map.into_values().collect()
}

// 畳み込み。状態は新しい方、名札(id/name/session_id/cwd)は根のエージェントのまま。
fn merge_agent(prev: &mut Agent, next: Agent, root_sid: &str) {
    let (mut head, tail) = if next.last_beat_at >= prev.last_beat_at {
        (next, std::mem::take(prev))
    } else {
        (std::mem::take(prev), next)
    };
    // 連鎖は各側が既に時系列順なので、古い側→新しい側で繋ぐだけでよい。
    // started_at の比較は head が根の値に上書きされる前の値で行う
    let (old, new) = if head.started_at <= tail.started_at {
        (&head.chain, &tail.chain)
    } else {
        (&tail.chain, &head.chain)
    };
    let mut chain: Vec<String> = Vec::with_capacity(old.len() + new.len());
    let mut seen = HashSet::new();
    for p in old.iter().chain(new.iter()) {
        if seen.insert(p.clone()) {
            chain.push(p.clone());
        }
    }
    let root = [&head, &tail]
        .into_iter()
        .find(|a| a.session_id == root_sid && a.continues.is_empty());
    if let Some(r) = root {
        let r = (
            r.id.clone(),
            r.name.clone(),
            r.session_id.clone(),
            r.slug.clone(),
            r.cwd.clone(),
            r.started_at,
            r.parent_id.clone(),
            r.agent_kind.clone(),
            r.goal.clone(),
        );
        head.id = r.0;
        if usable_name(&r.1) {
            head.name = r.1;
        }
        head.session_id = r.2;
        head.slug = r.3;
        if !r.4.is_empty() {
            head.cwd = r.4;
        }
        head.started_at = r.5;
        head.parent_id = r.6;
        head.agent_kind = r.7;
        if head.goal.is_empty() {
            head.goal = r.8;
        }
    }
    head.token_stats.add(&tail.token_stats);
    head.tokens_in = head.token_stats.input;
    head.tokens_out = head.token_stats.output + head.token_stats.reason;
    for f in tail.files {
        match head.files.iter_mut().find(|x| x.path == f.path) {
            Some(x) => {
                x.additions += f.additions;
                x.deletions += f.deletions;
            }
            None => head.files.push(f),
        }
    }
    head.chain = chain;
    *prev = head;
}

fn status_rank(status: &str) -> u8 {
    match status {
        "running" => 0,
        "waiting" => 1,
        "error" => 2,
        "watching" => 3,
        "idle" => 4,
        "done" | "interrupted" => 5,
        _ => 6,
    }
}

fn prune_idle(mut agents: Vec<Agent>, now: u128) -> Vec<Agent> {
    let keep = keep_ms();
    agents.sort_by(|a, b| {
        status_rank(&a.status)
            .cmp(&status_rank(&b.status))
            .then(b.last_beat_at.cmp(&a.last_beat_at))
    });
    let by_id: HashMap<_, _> = agents.iter().enumerate().map(|(i, agent)| {
        (scan_session_id(agent), i)
    }).collect();
    let roots: Vec<_> = agents.iter().enumerate().map(|(i, _)| {
        let mut root = i;
        // Native links are acyclic. Bound the walk even if a damaged log contains a cycle.
        for _ in 0..agents.len() {
            let Some(&parent) = by_id.get(agents[root].parent_id.as_str()) else { return root };
            root = parent;
        }
        i
    }).collect();
    let mut retained = HashSet::new();
    // idle 枠はランタイムごとに数える。子を含むツリーは親の枠を使う。
    let idle_cap = if keep == 0 { 40u32 } else { 8u32 };
    let mut idle_left: HashMap<_, u32> = HashMap::new();
    for (s, &root) in agents.iter().zip(&roots) {
        if matches!(s.status.as_str(), "running" | "waiting" | "error") {
            retained.insert(root);
            continue;
        }
        if retained.contains(&root) || (keep > 0 && now.saturating_sub(s.last_beat_at as u128) > keep) {
            continue;
        }
        let left = idle_left.entry(agents[root].runtime.as_str()).or_insert(idle_cap);
        if *left > 0 {
            *left -= 1;
            retained.insert(root);
        }
    }
    agents.into_iter().zip(roots).filter_map(|(agent, root)| {
        retained.contains(&root).then_some(agent)
    }).collect()
}

fn scan_sqlite_walk(
    root: PathBuf,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    scan_database_candidates(walk_files(&root, FileKind::Db, now, history), runtime, now, budget, seen, false, history)
}

fn db_candidate(path: PathBuf) -> Option<Cand> {
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let wal_mtime = fs::metadata(wal_path(&path)).ok().and_then(|meta| meta.modified().ok());
    let recent = meta.modified().ok().max(wal_mtime)?;
    let mtime = recent.duration_since(UNIX_EPOCH).ok()?.as_millis();
    Some(Cand { path, mtime, len: meta.len() })
}

fn scan_database_candidates(
    candidates: impl IntoIterator<Item = Cand>,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    opencode_file: bool,
    history: bool,
) -> Vec<Agent> {
    let mut out = Vec::new();
    for c in candidates {
        if history {
            let key = fs::canonicalize(&c.path).unwrap_or_else(|_| c.path.clone());
            if seen.insert(key.to_string_lossy().into_owned()) {
                match scan_opencode_db(&c.path, now, true) {
                    Ok(agents) => out.extend(agents),
                    Err(error) => crate::dlog::kv("terminal_history.opencode", &[
                        ("path", &c.path.to_string_lossy()), ("error", &error.to_string()),
                    ]),
                }
            }
            continue;
        }
        let key = c.path.to_string_lossy().into_owned();
        seen.insert(key.clone());
        wal_note(&c.path);
        // WAL モードでは書き込みは -wal に行き本体の mtime は checkpoint まで動かない
        let wal_mtime = fs::metadata(wal_path(&c.path))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mtime = c.mtime.max(wal_mtime);
        let mut stale_hit: Option<Vec<Agent>> = None;
        if let Ok(cache) = cache().lock() {
            if let Some(hit) = cache.dbs.get(&key) {
                if hit.mtime == mtime && hit.len == c.len {
                    for mut s in hit.agents.clone() {
                        touch_status(&mut s, now);
                        out.push(s);
                    }
                    continue;
                }
                stale_hit = Some(hit.agents.clone());
            }
        }
        if *budget == 0 {
            if let Some(agents) = stale_hit {
                for mut s in agents {
                    touch_status(&mut s, now);
                    out.push(s);
                }
            }
            continue;
        }
        *budget = budget.saturating_sub(1);
        let name = c.path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let mut agents = if opencode_file || name == "opencode.db" {
            scan_opencode_db(&c.path, now, false).unwrap_or_default()
        } else if runtime == "cursor" && name == "state.vscdb" {
            match scan_cursor_desktop(&c.path, now) {
                Ok(agents) => agents,
                Err(error) => {
                    crate::dlog::kv("scan.cursor.list", &[("path", &key), ("err", &error.to_string())]);
                    out.extend(stale_hit.into_iter().flatten());
                    continue;
                }
            }
        } else if let Some(mut agent) = scan_cursor_store(&c.path, runtime, c.mtime, now) {
            agent.runtime = runtime.into();
            vec![agent]
        } else {
            vec![]
        };
        for s in &mut agents {
            s.logs.clear();
            s.turns.clear();
        }
        if let Ok(mut cache) = cache().lock() {
            cache.dbs.insert(
                key,
                CachedDb {
                    mtime,
                    len: c.len,
                    agents: agents.clone(),
                },
            );
        }
        out.extend(agents);
    }
    out
}

fn scan_jsonl(
    root: PathBuf,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    let candidates = walk_files(&root, FileKind::Jsonl, now, history);
    if history {
        return candidates.into_iter().filter_map(|candidate| {
            parse_jsonl_mode(&candidate.path, runtime, candidate.mtime, now, JsonlMode::TerminalList)
        }).collect();
    }
    take_cached_or_parse(
        candidates,
        runtime,
        now,
        budget,
        seen,
        FileKind::Jsonl,
    )
}

fn scan_json_dir(
    root: PathBuf,
    runtime: &str,
    now: u128,
    budget: &mut usize,
    seen: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    if history {
        return Vec::new();
    }
    take_cached_or_parse(
        walk_files(&root, FileKind::Json, now, false),
        runtime,
        now,
        budget,
        seen,
        FileKind::Json,
    )
}

fn scan_opencode_storage(
    root: PathBuf,
    now: u128,
    budget: &mut usize,
    seen_files: &mut HashSet<String>,
    history: bool,
) -> Vec<Agent> {
    let mut out = scan_jsonl(root.join("project"), "opencode", now, budget, seen_files, history);
    out.extend(scan_json_dir(root.join("project"), "opencode", now, budget, seen_files, history));
    out.extend(scan_json_dir(root.join("data"), "opencode", now, budget, seen_files, history));
    out
}

pub(crate) fn is_cursor_desktop(agent: &Agent) -> bool {
    agent.runtime == "cursor" && Path::new(&agent.path).ends_with("state.vscdb")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorComposer {
    name: Option<String>,
    created_at: Option<u64>,
    last_updated_at: Option<u64>,
    model_config: Option<Value>,
    workspace_identifier: Option<Value>,
    #[serde(default)]
    full_conversation_headers_only: Vec<CursorBubbleHeader>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorBubbleHeader {
    bubble_id: String,
    #[serde(rename = "type")]
    role: Option<u64>,
    created_at: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorBubble {
    #[serde(rename = "type")]
    role: u64,
    text: Option<String>,
    created_at: Option<Value>,
}

fn scan_cursor_desktop(path: &Path, now: u128) -> rusqlite::Result<Vec<Agent>> {
    let started = Instant::now();
    let conn = open_scan_db(path)?;
    let mut stmt = conn.prepare(
        "SELECT key, CAST(value AS BLOB) FROM cursorDiskKV WHERE key GLOB 'composerData:*'",
    )?;
    let mut rows = stmt.query([])?;
    let path = path.to_string_lossy();
    let db_id = hash(&path);
    let mut agents = Vec::new();
    let mut skipped = 0;
    let mut without_prompt = 0;
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let session_id = key.strip_prefix("composerData:").unwrap_or_default();
        let raw = row.get_ref(1)?.as_blob_or_null()?;
        let Some(composer) = raw.and_then(|raw| serde_json::from_slice::<CursorComposer>(raw).ok()) else {
            skipped += 1;
            continue;
        };
        let headers = &composer.full_conversation_headers_only;
        if session_id.is_empty() {
            skipped += 1;
            continue;
        }
        // 発言前の状態やツールだけの記録は一覧に出さない。
        if !headers.iter().any(|header| header.role == Some(1)) {
            without_prompt += 1;
            continue;
        }
        let created = composer.created_at.unwrap_or_default();
        let last_beat_at = headers.iter().filter_map(|header| parse_time(header.created_at.as_ref())).max()
            .max(composer.last_updated_at).unwrap_or_default().max(created);
        let cwd = composer.workspace_identifier.as_ref().and_then(|workspace| workspace.get("uri"))
            .filter(|uri| uri["scheme"].as_str() == Some("file"))
            .and_then(|uri| uri["fsPath"].as_str().or_else(|| uri["path"].as_str()))
            .unwrap_or_default();
        let model = composer.model_config.as_ref().and_then(|config| config["modelName"].as_str())
            .unwrap_or_default();
        agents.push(Agent {
            id: format!("cursor:{db_id}:{session_id}"),
            name: composer.name.filter(|name| !name.trim().is_empty()).unwrap_or_else(|| session_id.into()),
            slug: basename(cwd).unwrap_or_default(),
            status: "idle".into(),
            runtime: "cursor".into(),
            model: model.into(),
            started_at: created,
            last_beat_at,
            heartbeat: heartbeat_from(&[created, last_beat_at], now),
            session_id: session_id.into(),
            cwd: cwd.into(),
            path: path.to_string(),
            ..Agent::default()
        });
    }
    crate::dlog::kv("scan.cursor.list", &[
        ("path", &path), ("n", &agents.len().to_string()),
        ("invalid", &skipped.to_string()), ("without_prompt", &without_prompt.to_string()),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    Ok(agents)
}

fn cursor_desktop_detail(agent: &mut Agent) -> rusqlite::Result<()> {
    use rusqlite::types::Type;
    use rusqlite::OptionalExtension;

    let started = Instant::now();
    let conn = open_scan_db(Path::new(&agent.path))?;
    // WAL の同じ時点からヘッダーと発言を読む。
    let tx = conn.unchecked_transaction()?;
    let mut stmt = tx.prepare("SELECT CAST(value AS BLOB) FROM cursorDiskKV WHERE key = ?1")?;
    let key = format!("composerData:{}", agent.session_id);
    let composer: CursorComposer = stmt.query_row([key], |row| {
        serde_json::from_slice(row.get_ref(0)?.as_blob()?)
            .map_err(|error| rusqlite::Error::FromSqlConversionFailure(0, Type::Blob, Box::new(error)))
    })?;
    let headers = composer.full_conversation_headers_only.len();
    let mut turns = Vec::new();
    let mut unavailable = 0;
    for header in composer.full_conversation_headers_only {
        let key = format!("bubbleId:{}:{}", agent.session_id, header.bubble_id);
        let bubble = stmt.query_row([key], |row| {
            let raw = row.get_ref(0)?.as_blob_or_null()?;
            Ok(raw.and_then(|raw| serde_json::from_slice::<CursorBubble>(raw).ok()))
        }).optional()?.flatten();
        let Some(bubble) = bubble else {
            unavailable += 1;
            continue;
        };
        let role = match bubble.role {
            1 => "user",
            2 => "assistant",
            _ => continue,
        };
        let Some(text) = bubble.text.filter(|text| !text.trim().is_empty()) else {
            continue;
        };
        turns.push(Turn {
            id: header.bubble_id,
            at: parse_time(header.created_at.as_ref()).or_else(|| parse_time(bubble.created_at.as_ref()))
                .unwrap_or_default(),
            role: role.into(),
            text,
            reasoning: String::new(),
            images: vec![],
        });
    }
    crate::dlog::kv("scan.cursor.detail", &[
        ("path", &agent.path), ("id", &agent.session_id), ("headers", &headers.to_string()),
        ("messages", &turns.len().to_string()), ("unavailable", &unavailable.to_string()),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    agent.turns = turns;
    Ok(())
}

fn scan_cursor_store(path: &Path, runtime: &str, modified: u128, now: u128) -> Option<Agent> {
    let conn = open_scan_db(path).ok()?;
    let mut title = String::new();
    let mut model = String::new();
    let mut created = modified as u64;
    if let Ok(mut stmt) = conn.prepare("SELECT * FROM meta LIMIT 32") {
        let cols: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(row)) = rows.next() {
                if let Some(k) = sql_str(row, &cols, &["key"]) {
                    let val = sql_str(row, &cols, &["value"]).unwrap_or_default();
                    match k.as_str() {
                        "name" => title = val,
                        "lastUsedModel" | "model" => model = val,
                        "createdAt" => {
                            if let Ok(n) = val.parse::<u64>() {
                                created = if n < 1_000_000_000_000 { n * 1000 } else { n };
                            }
                        }
                        _ => {}
                    }
                } else {
                    if let Some(n) = sql_str(row, &cols, &["name", "title"]) {
                        title = n;
                    }
                    if let Some(m) = sql_str(row, &cols, &["lastUsedModel", "model"]) {
                        model = m;
                    }
                    if let Some(t) = sql_time(row, &cols, &["createdAt", "created_at"]) {
                        created = t;
                    }
                }
            }
        }
    }
    let title_from_provider = crate::provider_titles::usable(&title).is_some();
    if !title_from_provider {
        title = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into())
            .unwrap_or_else(|| "cursor".into());
    }
    let composer = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into())
        .unwrap_or_else(|| title.clone());
    let project = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into())
        .unwrap_or_else(|| composer.clone());
    let name = if title == project || title.is_empty() {
        composer.clone()
    } else {
        title
    };
    Some(Agent {
        id: format!("{runtime}:{}", hash(&path.to_string_lossy())),
        name,
        title_from_provider,
        slug: project,
        status: "idle".into(),
        runtime: runtime.into(),
        model,
        provider: String::new(),
        task: "—".into(),
        last_event: "—".into(),
        started_at: created,
        last_beat_at: created.max(modified as u64),
        tokens_in: 0,
        tokens_out: 0,
        token_stats: TokenUse::default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[created, modified as u64], now),
        waiting_notified: false,
        session_id: composer,
        cwd: String::new(),
        path: path.to_string_lossy().into(),
        turns: vec![],
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}

pub(crate) struct ScanDb {
    conn: rusqlite::Connection,
    _snapshot: Option<Arc<ScanDbSnapshot>>,
}

impl std::ops::Deref for ScanDb {
    type Target = rusqlite::Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

struct ScanDbSnapshot(PathBuf);

impl Drop for ScanDbSnapshot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static SCAN_DB_CACHE: Mutex<ScanDbCache> = Mutex::new(ScanDbCache(VecDeque::new()));

fn scan_db_cache() -> Option<&'static Mutex<ScanDbCache>> {
    static CLEANUP_REGISTERED: OnceLock<bool> = OnceLock::new();
    // Rust statics do not run Drop. Release the cache on normal process exit too.
    extern "C" fn cleanup() {
        if let Ok(mut cache) = SCAN_DB_CACHE.try_lock() {
            cache.0.clear();
        }
    }
    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
    }
    (*CLEANUP_REGISTERED.get_or_init(|| unsafe { atexit(cleanup) == 0 })).then_some(&SCAN_DB_CACHE)
}

pub(crate) fn open_scan_db(path: &Path) -> rusqlite::Result<ScanDb> {
    use rusqlite::{Connection, OpenFlags};
    if is_unc_scan_db(path) {
        static CLEANED_STALE: OnceLock<()> = OnceLock::new();
        CLEANED_STALE.get_or_init(|| clean_stale_scan_snapshots(&std::env::temp_dir(), crate::sys::pid_state));
        // UNC のロックを避け、チェックポイント前の WAL も手元で読む。
        let cache = scan_db_cache();
        let snapshot = match cache {
            Some(cache) => cache.lock().unwrap().snapshot(path),
            None => ScanDbCache::default().snapshot(path),
        }.map_err(|error| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(format!("SQLite の一時コピーを作れません: {error}")),
            )
        })?;
        return match Connection::open_with_flags(snapshot.0.join("scan.db"), OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => Ok(ScanDb { conn, _snapshot: Some(snapshot) }),
            Err(error) => {
                if let Some(cache) = cache {
                    cache.lock().unwrap().0.retain(|entry| !Arc::ptr_eq(&entry.snapshot, &snapshot));
                }
                Err(error)
            }
        };
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(ScanDb { conn, _snapshot: None })
}

fn is_unc_scan_db(path: &Path) -> bool {
    let path = path.to_string_lossy();
    let network = path.strip_prefix(r"\\?\UNC\")
        .or_else(|| path.strip_prefix(r"\\"))
        .or_else(|| path.strip_prefix("//"));
    network.and_then(|path| path.split_once(['\\', '/']))
        .is_some_and(|(server, share)| !matches!(server, "" | "." | "?") && !share.is_empty())
}

pub(crate) fn wal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-wal");
    name.into()
}

#[derive(PartialEq, Eq)]
struct ScanDbFileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(windows)]
    created: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl ScanDbFileStamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path)?;
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(windows)]
            created: meta.creation_time(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[derive(PartialEq, Eq)]
struct ScanDbStamp {
    db: ScanDbFileStamp,
    wal: Option<ScanDbFileStamp>,
}

impl ScanDbStamp {
    fn read(path: &Path) -> std::io::Result<Self> {
        let db = ScanDbFileStamp::read(path)?;
        let wal = match ScanDbFileStamp::read(&wal_path(path)) {
            Ok(stamp) => Some(stamp),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self { db, wal })
    }

    fn bytes(&self) -> u64 {
        self.db.len.saturating_add(self.wal.as_ref().map_or(0, |wal| wal.len))
    }
}

struct ScanDbCacheEntry {
    path: PathBuf,
    stamp: ScanDbStamp,
    snapshot: Arc<ScanDbSnapshot>,
}

#[derive(Default)]
struct ScanDbCache(VecDeque<ScanDbCacheEntry>);

impl ScanDbCache {
    fn snapshot(&mut self, path: &Path) -> std::io::Result<Arc<ScanDbSnapshot>> {
        const MAX_ENTRIES: usize = 16;
        const MAX_BYTES: u64 = 512 * 1024 * 1024;

        let Ok(canonical) = path.canonicalize() else {
            return copy_scan_db(path, ScanDbStamp::read(path)?).map(|(_, snapshot)| Arc::new(snapshot));
        };
        let stamp = ScanDbStamp::read(&canonical)?;
        if let Some(index) = self.0.iter().position(|entry| entry.path == canonical) {
            let entry = self.0.remove(index).unwrap();
            if entry.stamp == stamp {
                let snapshot = Arc::clone(&entry.snapshot);
                self.0.push_back(entry);
                return Ok(snapshot);
            }
        }

        let started = Instant::now();
        let (stamp, snapshot) = copy_scan_db(&canonical, stamp)?;
        let bytes = stamp.bytes();
        crate::dlog::kv("scan.db-snapshot", &[
            ("bytes", &bytes.to_string()),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        let snapshot = Arc::new(snapshot);
        if bytes <= MAX_BYTES {
            while self.0.len() >= MAX_ENTRIES
                || self.0.iter().map(|entry| entry.stamp.bytes()).sum::<u64>() > MAX_BYTES - bytes
            {
                self.0.pop_front();
            }
            self.0.push_back(ScanDbCacheEntry { path: canonical, stamp, snapshot: Arc::clone(&snapshot) });
        }
        Ok(snapshot)
    }
}

fn clean_stale_scan_snapshots(temp: &Path, mut pid_state: impl FnMut(u32) -> PidState) {
    let entries = match fs::read_dir(temp) {
        Ok(entries) => entries,
        Err(error) => {
            crate::dlog::err("scan.db-snapshot.cleanup", &error.to_string());
            return;
        }
    };
    let current = std::process::id();
    let mut states = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((pid, serial)) = name.strip_prefix("hisyocode-scan-")
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        let (Ok(pid), Ok(serial)) = (pid.parse::<u32>(), serial.parse::<u64>()) else { continue };
        if pid != 0 && pid != current && name == format!("hisyocode-scan-{pid}-{serial}")
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && *states.entry(pid).or_insert_with(|| pid_state(pid)) == PidState::Dead
        {
            if let Err(error) = fs::remove_dir_all(entry.path()) {
                crate::dlog::err("scan.db-snapshot.cleanup", &format!("pid={pid} {error}"));
            }
        }
    }
}

fn copy_scan_db(path: &Path, mut before: ScanDbStamp) -> std::io::Result<(ScanDbStamp, ScanDbSnapshot)> {
    use std::io::{Error, ErrorKind};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temp = std::env::temp_dir();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    let dir = loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = temp.join(format!("hisyocode-scan-{}-{serial}", std::process::id()));
        match builder.create(&dir) {
            Ok(()) => break dir,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let snapshot = ScanDbSnapshot(dir);
    let target = snapshot.0.join("scan.db");
    let source_wal = wal_path(path);
    let target_wal = wal_path(&target);
    let copy = |from: &Path, to: &Path| -> std::io::Result<u64> {
        let mut source = fs::File::open(from)?;
        std::io::copy(&mut source, &mut fs::File::create(to)?)
    };
    for _ in 0..2 {
        copy(path, &target)?;
        if before.wal.is_some() {
            match copy(&source_wal, &target_wal) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    before = ScanDbStamp::read(path)?;
                    continue;
                }
                Err(error) => return Err(error),
            }
        } else if target_wal.exists() {
            fs::remove_file(&target_wal)?;
        }
        let after = ScanDbStamp::read(path)?;
        if before == after {
            return Ok((after, snapshot));
        }
        before = after;
    }
    Err(Error::new(ErrorKind::WouldBlock, "コピー中に SQLite が更新されました"))
}

fn scan_opencode_db(path: &Path, now: u128, history: bool) -> Result<Vec<Agent>, rusqlite::Error> {
    let conn = open_scan_db(path)?;
    let has_table = |table: &str| conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)", [table], |row| row.get::<_, bool>(0),
    ).unwrap_or(false);
    let mut out = Vec::new();
    if history && has_table("session_v2") {
        out = opencode_session_rows(&conn, path, "session_v2", now, history)?;
    }
    if let Some(table) = ["session", "sessions"].into_iter().find(|table| has_table(table)) {
        let mut legacy = opencode_session_rows(&conn, path, table, now, history)?;
        if !out.is_empty() {
            let migrated: HashSet<_> = out.iter().map(|agent| agent.session_id.as_str()).collect();
            legacy.retain(|agent| !migrated.contains(agent.session_id.as_str()));
        }
        out.extend(legacy);
    }
    if history {
        let mut excerpts = OpenCodeExcerpts::new(&conn)?;
        out.retain_mut(|agent| match excerpts.fill(agent) {
            Ok(has_prompt) => has_prompt,
            Err(error) => {
                crate::dlog::kv("terminal_history.opencode.excerpts", &[
                    ("id", &agent.session_id), ("error", &error.to_string()),
                ]);
                false
            }
        });
        return Ok(out);
    }
    // セッション設定の更新と、直近メッセージの処理を区別する。
    let mut activity = conn.prepare(
        "SELECT max(m.time_updated, coalesce((SELECT max(p.time_updated) FROM part p \
         WHERE p.message_id=m.id), 0)), json_extract(m.data,'$.role'), \
         json_extract(m.data,'$.time.completed'), json_extract(m.data,'$.finish'), \
         json_type(m.data,'$.error') \
         FROM message m WHERE m.session_id=?1 ORDER BY m.time_created DESC, m.id DESC LIMIT 1",
    ).ok();
    // 最新の text part を last_event に。part は session_id 索引で軽い
    for s in &mut out {
        if let Some(stmt) = &mut activity {
            if let Ok((beat, open)) = stmt.query_row([s.session_id.as_str()], |row| {
                let beat: u64 = row.get(0)?;
                let role: Option<String> = row.get(1)?;
                let completed: Option<u64> = row.get(2)?;
                let finish: Option<String> = row.get(3)?;
                let error: Option<String> = row.get(4)?;
                let open = match role.as_deref() {
                    Some("user") => true,
                    Some("assistant") => {
                        (completed.is_none() || finish.as_deref() == Some("tool-calls"))
                            && error.as_deref().is_none_or(|kind| kind == "null")
                    }
                    _ => false,
                };
                Ok((beat, open))
            }) {
                s.last_beat_at = beat;
                if open && now.saturating_sub(beat as u128) < RUNNING_MS {
                    s.status = "running".into();
                }
                pulse_heartbeat(&mut s.heartbeat, beat, now);
            }
        }
        let ev = conn
            .query_row(
                "SELECT p.data FROM part p WHERE p.session_id=?1 \
                 AND json_extract(p.data,'$.type')='text' \
                 ORDER BY p.time_created DESC LIMIT 1",
                [s.session_id.as_str()],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|d| serde_json::from_str::<Value>(&d).ok())
            .and_then(|v| {
                v.get("text")
                    .and_then(|x| x.as_str())
                    .map(|t| t.to_string())
            });
        if let Some(ev) = ev {
            let ev = strip_wrapper(&ev);
            if !ev.is_empty() {
                s.task = clip(&ev, 80);
                s.last_event = clip(&ev, 100);
            }
        }
    }
    Ok(out)
}

fn opencode_session_rows(
    conn: &rusqlite::Connection, path: &Path, table: &str, now: u128, history: bool,
) -> rusqlite::Result<Vec<Agent>> {
    let mut stmt = conn.prepare(&format!("SELECT * FROM {table}"))?;
    let cols: Vec<String> = stmt.column_names().iter().map(|name| name.to_string()).collect();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if let Some(mut agent) = agent_from_sql_row(row, &cols, now, history) {
            agent.path = path.to_string_lossy().into_owned();
            out.push(agent);
        }
    }
    Ok(out)
}

fn agent_from_sql_row(row: &rusqlite::Row<'_>, cols: &[String], now: u128, history: bool) -> Option<Agent> {
    let id = sql_str(row, cols, &["id", "session_id", "sessionID"]).unwrap_or_else(|| "oc".into());
    let archived = sql_i64(row, cols, &["time_archived", "archived_at", "archived"]);
    if archived.map(|v| v > 0).unwrap_or(false) {
        return None;
    }
    let updated = sql_time(row, cols, &["time_updated", "updated_at", "updated", "mtime", "time"]);
    let created = sql_time(row, cols, &["time_created", "created_at", "created"]).unwrap_or(updated.unwrap_or(now as u64));
    let beat = updated.unwrap_or(created);
    if !history && now.saturating_sub(beat as u128) > walk_ms() {
        return None;
    }
    let cwd = sql_str(row, cols, &["directory", "cwd", "project", "path"]).unwrap_or_default();
    let stored_title = sql_str(row, cols, &["title", "name", "summary"]);
    let title_from_provider = stored_title.as_deref().and_then(crate::provider_titles::opencode_title).is_some();
    let title = stored_title
        .as_deref()
        .and_then(crate::provider_titles::opencode_title)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            Path::new(&cwd)
                .file_name()
                .map(|s| s.to_string_lossy().into())
                .unwrap_or_else(|| id.clone())
        });
    let tokens_in = sql_i64(row, cols, &["tokens_input", "input_tokens"])
        .map(|v| v.max(0) as u64)
        .unwrap_or(0);
    let tokens_out = sql_i64(row, cols, &["tokens_output", "output_tokens"])
        .map(|v| v.max(0) as u64)
        .unwrap_or(0);
    let cached = sql_i64(row, cols, &["tokens_cache_read", "cache_read_tokens"])
        .map(|v| v.max(0) as u64)
        .unwrap_or(0);
    let mut token_stats = TokenUse {
        input: tokens_in,
        cached,
        output: tokens_out,
        ..TokenUse::default()
    };
    token_stats.fill();
    let parent = sql_str(row, cols, &["parent_id", "parent_session_id"]).unwrap_or_default();
    let model_raw = sql_str(row, cols, &["model"]);
    let model_json = model_raw.as_deref().and_then(|m| serde_json::from_str::<Value>(m).ok());
    Some(Agent {
        id: format!("opencode:{id}"),
        name: title.clone(),
        title_from_provider,
        slug: Path::new(&cwd)
            .file_name()
            .map(|s| s.to_string_lossy().into())
            .unwrap_or(title),
        status: "idle".into(),
        runtime: "opencode".into(),
        // model カラムは {"id":"deepseek-v4-flash","providerID":..} の JSON
        model: model_json
            .as_ref()
            .and_then(|v| v.get("id").or_else(|| v.get("modelID")).and_then(|x| x.as_str()))
            .map(String::from)
            .or(model_raw.clone())
            .unwrap_or_default(),
        provider: model_json
            .as_ref()
            .and_then(|v| v.get("providerID").and_then(|x| x.as_str()))
            .unwrap_or_default()
            .into(),
        task: "—".into(),
        last_event: "—".into(),
        started_at: created,
        last_beat_at: beat,
        tokens_in,
        tokens_out,
        token_stats,
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[created, beat], now),
        waiting_notified: false,
        session_id: id.clone(),
        cwd,
        path: String::new(),
        turns: vec![],
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: parent.clone(),
        agent_kind: if parent.is_empty() {
            String::new()
        } else {
            "サブ".into()
        },
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}

// Devin CLI は ~/.local/share/devin/cli/sessions.db に全セッションを持つ。
// ファイルを歩かず固定の1本だけ読む。
fn scan_devin(root: PathBuf, now: u128, seen: &mut HashSet<String>) -> Vec<Agent> {
    let db = root.join("sessions.db");
    let Ok(meta) = fs::metadata(&db) else {
        return vec![];
    };
    wal_note(&db);
    // sessions.db は message_nodes に全文が入って数GBになりうるが、
    // 読むのは sessions テーブルとインデックス済みの直近メッセージだけなのでサイズは見ない
    // WAL モードでは書き込みは -wal に行き本体は checkpoint まで変わらない。
    // 本体が止まっていても -wal が動いていれば再スキャンするよう、mtime は大きい方を取る
    let wal_mtime = fs::metadata(db.with_extension("db-wal"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(now)
        .max(wal_mtime);
    let key = db.to_string_lossy().into_owned();
    seen.insert(key.clone());
    if let Ok(cache) = cache().lock() {
        if let Some(hit) = cache.dbs.get(&key) {
            if hit.mtime == mtime && hit.len == meta.len() {
                let mut out = hit.agents.clone();
                for s in &mut out {
                    touch_status(s, now);
                }
                return out;
            }
        }
    }
    // WSL の db は UNC 越しに開けない(WAL ロック)ので wsl.exe でクエリする
    #[cfg(windows)]
    let via_wsl = wsl_linux_path(&db).and_then(|(d, p)| scan_devin_wsl(&d, &p, &db, now));
    #[cfg(not(windows))]
    let via_wsl: Option<Vec<Agent>> = None;
    let mut agents = match via_wsl {
        Some(s) => s,
        None => match scan_devin_db(&db, now) {
            Ok(s) => s,
            Err(e) => {
                crate::dlog::kv("scan.devin", &[("err", &e.to_string())]);
                vec![]
            }
        },
    };
    for s in &mut agents {
        s.logs.clear();
        s.turns.clear();
    }
    if let Ok(mut cache) = cache().lock() {
        cache.dbs.insert(
            key,
            CachedDb {
                mtime,
                len: meta.len(),
                agents: agents.clone(),
            },
        );
    }
    agents
}

struct DevinRow {
    id: String,
    cwd: String,
    model: String,
    created: u64,
    beat: u64,
    title: String,
    hidden: bool,
    // wsl.exe sqlite3 経路ではクエリで一括取得済み
    tokens: Option<(u64, u64, u64)>,
    last_msg: Option<String>,
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        return crate::sys::cmd("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }
    #[cfg(windows)]
    {
        return crate::sys::cmd("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!(",\"{pid}\"")))
            .unwrap_or(false);
    }
    #[allow(unreachable_code)]
    false
}

// Windows: \\wsl.localhost\<distro>\home\... → (distro, /home/...)
#[cfg(windows)]
pub(crate) fn wsl_linux_path(p: &Path) -> Option<(String, String)> {
    crate::agent::location::unc_linux(&p.to_string_lossy())
}

// WSL 内の pid 群の生存を wsl.exe 1回で判定(Windows の tasklist には Linux pid は出ない)。
// wsl.exe は引数中の $VAR を Windows 環境変数として展開してしまうので、
// シェルスクリプトは渡さず /proc 列挙で済ませる
#[cfg(windows)]
fn pids_alive_wsl(distro: &str, pids: &[u32]) -> HashSet<u32> {
    if pids.is_empty() {
        return HashSet::new();
    }
    let Ok(out) = crate::sys::cmd("wsl.exe")
        .args(["-d", distro, "--", "ls", "/proc"])
        .output()
    else {
        return HashSet::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let existing: HashSet<u32> = text
        .split_whitespace()
        .filter_map(|t| t.parse::<u32>().ok())
        .collect();
    pids.iter().copied().filter(|p| existing.contains(p)).collect()
}

// devin の lock(<sid>.lock に acp backend の pid)とログ/transcript の mtime で生存と活動時刻を拾う。
// last_activity_at はメッセージ確定時しか動かないので、長いターン中は lock/log が命綱。
// relevant には結果に出しうる sid だけ渡す(9P 越しでも読むのは対象の lock だけ)
fn devin_liveness(
    root: &Path,
    relevant: &HashSet<String>,
    alive: impl Fn(&[u32]) -> HashSet<u32>,
) -> (HashSet<String>, HashMap<String, u64>) {
    let mut live = HashSet::new();
    let mut beats: HashMap<String, u64> = HashMap::new();
    let mut lock_pid: Vec<(String, u32)> = Vec::new();
    if let Ok(rd) = fs::read_dir(root.join("session_locks")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("lock") {
                continue;
            }
            let sid = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !relevant.contains(&sid) {
                continue;
            }
            if let Some(pid) = fs::read_to_string(&p)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                lock_pid.push((sid, pid));
            }
        }
    }
    let pids: Vec<u32> = lock_pid.iter().map(|(_, p)| *p).collect();
    let alive_pids = alive(&pids);
    crate::dlog::kv(
        "devin.liveness",
        &[
            ("locks", &lock_pid.len().to_string()),
            ("alive", &alive_pids.len().to_string()),
        ],
    );
    let mut log_beat: HashMap<u32, u64> = HashMap::new();
    if !alive_pids.is_empty() {
        if let Ok(rd) = fs::read_dir(root.join("logs")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !(name.starts_with("devin_") && name.ends_with(".log")) {
                    continue;
                }
                let Some(pid) = name
                    .trim_end_matches(".log")
                    .rsplit('_')
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if !alive_pids.contains(&pid) {
                    continue;
                }
                let mt = fs::metadata(e.path())
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let cur = log_beat.entry(pid).or_insert(0);
                if mt > *cur {
                    *cur = mt;
                }
            }
        }
    }
    for (sid, pid) in lock_pid {
        if !alive_pids.contains(&pid) {
            continue;
        }
        let mut b = log_beat.get(&pid).copied().unwrap_or(0);
        let tp = root.join("transcripts").join(format!("{sid}.json"));
        if let Ok(t) = fs::metadata(&tp).and_then(|m| m.modified()) {
            if let Ok(d) = t.duration_since(UNIX_EPOCH) {
                b = b.max(d.as_millis() as u64);
            }
        }
        live.insert(sid.clone());
        beats.insert(sid, b);
    }
    (live, beats)
}

fn scan_devin_db(path: &Path, now: u128) -> Result<Vec<Agent>, rusqlite::Error> {
    let conn = open_scan_db(path)?;
    let root_dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let has_sessions = match conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name='sessions'")
        .and_then(|mut s| s.exists([]))
    {
        Ok(v) => v,
        Err(e) => {
            crate::dlog::kv("scan.devin", &[("stage", "has_sessions"), ("err", &e.to_string())]);
            return Ok(vec![]);
        }
    };
    if !has_sessions {
        crate::dlog::kv("scan.devin", &[("stage", "no_table"), ("p", &path.to_string_lossy())]);
        return Ok(vec![]);
    }
    let mut stmt = conn.prepare(
        "SELECT id, working_directory, model, created_at, last_activity_at, title, hidden FROM sessions",
    )?;
    let mut rows = stmt.query([])?;
    let mut list = Vec::new();
    while let Some(row) = rows.next()? {
        let sec = |i: usize| -> u64 {
            let n = row.get::<_, i64>(i).unwrap_or(0).max(0) as u64;
            if n < 1_000_000_000_000 {
                n * 1000
            } else {
                n
            }
        };
        list.push(DevinRow {
            id: row.get::<_, String>(0).unwrap_or_default(),
            cwd: row.get::<_, String>(1).unwrap_or_default(),
            model: row.get::<_, String>(2).unwrap_or_default(),
            created: sec(3),
            beat: sec(4),
            title: row.get::<_, Option<String>>(5).ok().flatten().unwrap_or_default(),
            hidden: row.get::<_, i64>(6).unwrap_or(0) != 0,
            tokens: None,
            last_msg: None,
        });
    }
    drop(rows);
    drop(stmt);
    let relevant: HashSet<String> = list
        .iter()
        .filter(|r| !r.hidden && !r.id.is_empty())
        .map(|r| r.id.clone())
        .collect();
    let (live, live_beats) = devin_liveness(&root_dir, &relevant, |pids| {
        pids.iter().copied().filter(|p| pid_alive(*p)).collect()
    });
    let detail = |sid: &str| (devin_tokens(&conn, sid), devin_last_event(&conn, sid));
    devin_build_agents(list, now, &live, &live_beats, path, detail)
}

// DevinRow → Agent 変換の共通部。detail は (tokens, 最終イベント文字列) を返す
fn devin_build_agents(
    list: Vec<DevinRow>,
    now: u128,
    live: &HashSet<String>,
    live_beats: &HashMap<String, u64>,
    path: &Path,
    detail: impl Fn(&str) -> ((u64, u64, u64), String),
) -> Result<Vec<Agent>, rusqlite::Error> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let rows_n = list.len();
    for r in list {
        if r.hidden || r.id.is_empty() {
            continue;
        }
        let beat = r
            .beat
            .max(live_beats.get(&r.id).copied().unwrap_or(0));
        if now.saturating_sub(beat as u128) > walk_ms() && !live.contains(&r.id) {
            skipped += 1;
            continue;
        }
        let ((tokens_in, tokens_out, cached), ev_raw) = if let Some(t) = r.tokens {
            (t, r.last_msg.as_deref().map(devin_event_text).unwrap_or_default())
        } else {
            detail(&r.id)
        };
        let ev = {
            let s = strip_wrapper(&ev_raw);
            if s.is_empty() {
                "—".into()
            } else {
                s
            }
        };
        let slug = Path::new(&r.cwd)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| r.id.clone());
        // Devin のサブエージェントは /tmp 配下の一時 cwd で <role-instructions> 始まり。
        // 名前はタグの中のロール名(タグでない末尾の単語)。title は途中で切れていることがある
        let (agent_kind, name) = if r.title.starts_with("<role-instructions") {
            let role = r
                .title
                .split("</role-instructions>")
                .next()
                .and_then(|s| s.split('>').nth(1))
                .and_then(|s| s.split_whitespace().filter(|w| !w.contains('<')).last())
                .unwrap_or("サブ");
            ("サブ", role.to_string())
        } else if r.title.is_empty() {
            ("", slug.clone())
        } else {
            let title = strip_wrapper(&r.title);
            if title.is_empty() {
                ("", slug.clone())
            } else {
                ("", title)
            }
        };
        let age = now.saturating_sub(beat as u128);
        // プロセスが生きていれば open 中。活動が新しければ実行中、古ければ入力待ち
        let status = if age < RUNNING_MS {
            "running"
        } else if live.contains(&r.id) && age < WAITING_MS {
            "waiting"
        } else {
            "idle"
        };
        let mut token_stats = TokenUse {
            input: tokens_in,
            cached,
            output: tokens_out,
            ..TokenUse::default()
        };
        token_stats.fill();
        out.push(Agent {
            id: format!("devin:{}", r.id),
            title_from_provider: agent_kind.is_empty() && crate::provider_titles::usable(&r.title).is_some(),
            name,
            slug,
            status: status.into(),
            runtime: "devin".into(),
            model: r.model,
            provider: String::new(),
            task: clip(&ev, 80),
            last_event: clip(&ev, 100),
            started_at: r.created,
            last_beat_at: beat,
            tokens_in,
            tokens_out,
            token_stats,
            files: vec![],
            logs: vec![],
            heartbeat: heartbeat_from(&[r.created, beat], now),
            waiting_notified: false,
            session_id: r.id.clone(),
            cwd: r.cwd,
            path: path.to_string_lossy().into(),
            turns: vec![],
            goal: String::new(),
            thread_goal: None,
            permit: Permit::default(),
            parent_id: String::new(),
            agent_kind: agent_kind.into(),
            touching: String::new(),
            host: String::new(),
            host_ip: String::new(),
            host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
        });
    }
    crate::dlog::kv(
        "scan.devin",
        &[
            ("rows", &rows_n.to_string()),
            ("kept", &out.len().to_string()),
            ("skipped", &skipped.to_string()),
            ("live", &live.len().to_string()),
        ],
    );
    Ok(out)
}

// WSL 側の sessions.db を wsl.exe 経由で読む。
// UNC 越しの rusqlite は WAL の共有ロックが取れず database is locked になるため、
// クエリは WSL 内で実行して JSON だけ受け取る。要 WSL 側の sqlite3
#[cfg(windows)]
const DEVIN_WSL_SQL: &str = "SELECT s.id, s.working_directory AS cwd, s.model, \
 s.created_at, s.last_activity_at, s.title, s.hidden, \
 (SELECT COALESCE(SUM(json_extract(m.chat_message,'$.metadata.metrics.input_tokens')),0) FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role')='assistant') AS tin, \
 (SELECT COALESCE(SUM(json_extract(m.chat_message,'$.metadata.metrics.output_tokens')),0) FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role')='assistant') AS tout, \
 (SELECT COALESCE(SUM(json_extract(m.chat_message,'$.metadata.metrics.cache_read_tokens')),0) FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role')='assistant') AS tcache, \
 (SELECT m.chat_message FROM message_nodes m WHERE m.session_id=s.id AND json_extract(m.chat_message,'$.role') IN ('user','assistant') ORDER BY m.row_id DESC LIMIT 1) AS lastmsg \
 FROM sessions s";

#[cfg(windows)]
fn scan_devin_wsl(distro: &str, linux_db: &str, db_path: &Path, now: u128) -> Option<Vec<Agent>> {
    let out = crate::sys::cmd("wsl.exe")
        .args([
            "-d",
            distro,
            "--exec",
            "sqlite3",
            "-readonly",
            "-json",
            linux_db,
            DEVIN_WSL_SQL,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        crate::dlog::kv(
            "scan.devin",
            &[("stage", "wsl"), ("err", &String::from_utf8_lossy(&out.stderr))],
        );
        return None;
    }
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout).ok()?;
    let sec = |v: Option<&Value>| -> u64 {
        let n = v.and_then(|x| x.as_i64()).unwrap_or(0).max(0) as u64;
        if n < 1_000_000_000_000 {
            n * 1000
        } else {
            n
        }
    };
    let mut list = Vec::new();
    for r in rows {
        let g = |k: &str| r.get(k);
        let f64u = |k: &str| g(k).and_then(|x| x.as_f64()).unwrap_or(0.0) as u64;
        list.push(DevinRow {
            id: g("id").and_then(|x| x.as_str()).unwrap_or("").into(),
            cwd: g("cwd").and_then(|x| x.as_str()).unwrap_or("").into(),
            model: g("model").and_then(|x| x.as_str()).unwrap_or("").into(),
            created: sec(g("created_at")),
            beat: sec(g("last_activity_at")),
            title: g("title").and_then(|x| x.as_str()).unwrap_or("").into(),
            hidden: g("hidden").and_then(|x| x.as_i64()).unwrap_or(0) != 0,
            tokens: Some((f64u("tin"), f64u("tout"), f64u("tcache"))),
            last_msg: g("lastmsg").and_then(|x| x.as_str()).map(|s| s.to_string()),
        });
    }
    let root_dir = db_path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let relevant: HashSet<String> = list
        .iter()
        .filter(|r| !r.hidden && !r.id.is_empty())
        .map(|r| r.id.clone())
        .collect();
    let d = distro.to_string();
    let (live, live_beats) = devin_liveness(&root_dir, &relevant, move |pids| {
        pids_alive_wsl(&d, pids)
    });
    devin_build_agents(list, now, &live, &live_beats, db_path, |_| {
        ((0, 0, 0), "—".into())
    })
    .ok()
}

fn devin_tokens(conn: &rusqlite::Connection, sid: &str) -> (u64, u64, u64) {
    conn.query_row(
        "SELECT COALESCE(SUM(json_extract(chat_message,'$.metadata.metrics.input_tokens')),0), \
         COALESCE(SUM(json_extract(chat_message,'$.metadata.metrics.output_tokens')),0), \
         COALESCE(SUM(json_extract(chat_message,'$.metadata.metrics.cache_read_tokens')),0) \
         FROM message_nodes WHERE session_id=?1 AND json_extract(chat_message,'$.role')='assistant'",
        [sid],
        |row| {
            Ok((
                row.get::<_, f64>(0).unwrap_or(0.0) as u64,
                row.get::<_, f64>(1).unwrap_or(0.0) as u64,
                row.get::<_, f64>(2).unwrap_or(0.0) as u64,
            ))
        },
    )
    .unwrap_or((0, 0, 0))
}

fn devin_event_text(raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return clip(raw, 100);
    };
    // assistant のツール呼び出しは title("Ran …" / "Read file")が一番簡潔
    if let Some(tools) = v
        .get("metadata")
        .and_then(|m| m.get("extensions"))
        .and_then(|e| e.get("chisel/tool_call_content"))
        .and_then(|t| t.as_object())
    {
        if let Some(title) = tools
            .values()
            .filter_map(|t| t.get("title").and_then(|x| x.as_str()))
            .last()
        {
            return title.into();
        }
    }
    let raw = devin_msg_text(&v);
    if raw.is_empty() {
        "—".into()
    } else {
        clip(&raw, 100)
    }
}

fn devin_last_event(conn: &rusqlite::Connection, sid: &str) -> String {
    let raw: Option<String> = conn
        .query_row(
            "SELECT chat_message FROM message_nodes WHERE session_id=?1 \
             AND json_extract(chat_message,'$.role') IN ('user','assistant') \
             ORDER BY row_id DESC LIMIT 1",
            [sid],
            |row| row.get(0),
        )
        .ok();
    match raw {
        Some(r) => devin_event_text(&r),
        None => "—".into(),
    }
}

// assistant 応答は {"status":"completed","summary":"…"} の封筒に包まれることがある
fn devin_msg_text(v: &Value) -> String {
    let raw = match v.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|x| x.as_str()))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    if let Ok(inner) = serde_json::from_str::<Value>(&raw) {
        for k in ["summary", "text", "message", "result"] {
            if let Some(t) = inner.get(k).and_then(|x| x.as_str()) {
                return t.into();
            }
        }
    }
    raw
}

// 詳細を開いたときだけ message_nodes から会話を組み立てる。
// 一覧では重いので拾わない（scan_devin で turns/logs はクリアしてある）。
fn devin_detail(s: &mut Agent) {
    let Ok(conn) = open_scan_db(Path::new(&s.path)) else {
        return;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT chat_message FROM message_nodes WHERE session_id=?1 \
         AND json_extract(chat_message,'$.role') IN ('user','assistant','tool') \
         ORDER BY row_id DESC LIMIT 400",
    ) else {
        return;
    };
    let rows: Vec<String> = stmt
        .query_map([s.session_id.as_str()], |r| r.get(0))
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    for (i, raw) in rows.iter().rev().enumerate() {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let role = v.get("role").and_then(|x| x.as_str()).unwrap_or("");
        let at = v
            .pointer("/metadata/created_at")
            .and_then(|x| x.as_str())
            .and_then(|t| datetime_ms(t))
            .unwrap_or(0);
        let text = devin_msg_text(&v);
        if role == "assistant" {
            // ツール呼び出しはタイトルを動作ログへ
            let ev = devin_event_text(raw);
            if ev != "—" && ev != text {
                s.logs.push(LogLine {
                    id: format!("{}:t:{}", s.id, i),
                    at,
                    stream: "tool".into(),
                    text: clip(&ev, 800),
                    role: "assistant".into(),
                });
            }
        } else if role == "tool" {
            s.logs.push(LogLine {
                id: format!("{}:t:{}", s.id, i),
                at,
                stream: "tool".into(),
                text: clip(&devin_event_text(raw), 800),
                role: "tool".into(),
            });
            continue;
        }
        let reasoning = v
            .get("thinking")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if text.is_empty() && reasoning.is_empty() {
            continue;
        }
        let text = if role == "user" {
            strip_wrapper(&text)
        } else {
            human_text(&text)
        };
        if text.is_empty() && reasoning.is_empty() {
            continue;
        }
        s.turns.push(Turn {
            id: format!("{}:{}", s.id, i),
            at,
            role: role.into(),
            text: clip_body(&text, 4000),
            reasoning: clip_reason(&reasoning, 8000),
            images: vec![],
        });
    }
}

// 一覧の抜粋は先頭のユーザー発言と末尾の発言を取得する。
struct OpenCodeExcerpts<'a> {
    v2: Option<ExcerptQueries<'a>>,
    legacy: Option<ExcerptQueries<'a>>,
}

struct ExcerptQueries<'a> {
    first: rusqlite::Statement<'a>,
    last: rusqlite::Statement<'a>,
}

fn sqlite_has_table(conn: &rusqlite::Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )
}

impl<'a> OpenCodeExcerpts<'a> {
    fn new(conn: &'a rusqlite::Connection) -> rusqlite::Result<Self> {
        let v2 = if sqlite_has_table(conn, "session_message")? {
            let split = if sqlite_has_table(conn, "session_part")? {
                "(SELECT json_extract(p.data,'$.text') FROM session_part p
                  WHERE p.message_id=m.id AND p.type='text' ORDER BY p.ordinal LIMIT 1),"
            } else {
                ""
            };
            Some(ExcerptQueries {
                first: conn.prepare(
                    "SELECT substr(json_extract(data,'$.text'), 1, 240)
                     FROM session_message WHERE session_id=?1 AND type='user' ORDER BY seq LIMIT 1",
                )?,
                last: conn.prepare(&format!(
                    "SELECT substr(coalesce(json_extract(m.data,'$.text'), {split}
                            (SELECT json_extract(block.value,'$.text')
                             FROM json_each(m.data,'$.content') block
                             WHERE json_extract(block.value,'$.type')='text' LIMIT 1)), 1, 240)
                     FROM session_message m WHERE m.session_id=?1 AND m.type IN ('user','assistant')
                     ORDER BY m.seq DESC LIMIT 1",
                ))?,
            })
        } else {
            None
        };
        let legacy = if sqlite_has_table(conn, "part")? && sqlite_has_table(conn, "message")? {
            Some(ExcerptQueries {
                first: conn.prepare(
                    "SELECT substr(json_extract(p.data,'$.text'), 1, 240)
                     FROM part p JOIN message m ON m.id=p.message_id
                     WHERE p.session_id=?1 AND json_extract(p.data,'$.type')='text'
                       AND json_extract(m.data,'$.role')='user' ORDER BY p.time_created, p.id LIMIT 1",
                )?,
                last: conn.prepare(
                    "SELECT substr(json_extract(p.data,'$.text'), 1, 240)
                     FROM part p WHERE p.session_id=?1 AND json_extract(p.data,'$.type')='text'
                     ORDER BY p.time_created DESC, p.id DESC LIMIT 1",
                )?,
            })
        } else {
            None
        };
        Ok(Self { v2, legacy })
    }

    fn fill(&mut self, agent: &mut Agent) -> rusqlite::Result<bool> {
        use rusqlite::OptionalExtension;
        let id = agent.session_id.as_str();
        for queries in [&mut self.v2, &mut self.legacy].into_iter().flatten() {
            let Some(first) = queries.first.query_row([id], |row| row.get::<_, Option<String>>(0))
                .optional()?.flatten().filter(|text| !text.trim().is_empty()) else { continue };
            agent.first_text = strip_wrapper(&first);
            agent.last_event = queries.last.query_row([id], |row| row.get::<_, Option<String>>(0))
                .optional()?.flatten().unwrap_or_default();
            return Ok(true);
        }
        Ok(false)
    }
}

// OpenCode 2.x は発言を session_message と session_part に記録する。
fn opencode_terminal_v2_detail(conn: &rusqlite::Connection, agent: &mut Agent) -> rusqlite::Result<()> {
    if !sqlite_has_table(conn, "session_message")? {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT id, type, time_created, data FROM session_message WHERE session_id=?1
         AND type IN ('user','assistant') ORDER BY seq",
    )?;
    let mut rows = stmt.query([agent.session_id.as_str()])?;
    let mut parts = sqlite_has_table(conn, "session_part")?.then(|| conn.prepare(
        "SELECT json_extract(data,'$.text') FROM session_part WHERE message_id=?1 AND type='text' ORDER BY ordinal",
    )).transpose()?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let role: String = row.get(1)?;
        let at = row.get(2)?;
        let data: String = row.get(3)?;
        let Ok(data) = serde_json::from_str::<Value>(&data) else { continue };
        let text = if role == "user" {
            strip_wrapper(data["text"].as_str().unwrap_or_default())
        } else {
            let mut blocks = match &mut parts {
                Some(parts) => parts.query_map([id.as_str()], |row| row.get::<_, Option<String>>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?.into_iter().flatten().collect(),
                None => Vec::new(),
            };
            blocks.extend(data["content"].as_array().into_iter().flatten()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str().map(str::to_owned)));
            human_text(&blocks.join("\n"))
        };
        if !text.is_empty() {
            agent.turns.push(Turn { id, at, role, text, reasoning: String::new(), images: Vec::new() });
        }
    }
    Ok(())
}

fn opencode_terminal_legacy_detail(conn: &rusqlite::Connection, agent: &mut Agent) -> rusqlite::Result<()> {
    if !sqlite_has_table(conn, "part")? || !sqlite_has_table(conn, "message")? {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT p.id, p.time_created, coalesce(json_extract(m.data,'$.role'), 'assistant'),
                json_extract(p.data,'$.text')
         FROM part p LEFT JOIN message m ON m.id=p.message_id
         WHERE p.session_id=?1 AND json_extract(p.data,'$.type')='text'
         ORDER BY p.time_created, p.id",
    )?;
    let mut rows = stmt.query([agent.session_id.as_str()])?;
    while let Some(row) = rows.next()? {
        let role: String = row.get(2)?;
        let Some(raw): Option<String> = row.get(3)? else { continue };
        let text = match role.as_str() {
            "user" => strip_wrapper(&raw),
            "assistant" => human_text(&raw),
            _ => continue,
        };
        if !text.is_empty() {
            agent.turns.push(Turn {
                id: row.get(0)?, at: row.get(1)?, role, text, reasoning: String::new(), images: Vec::new(),
            });
        }
    }
    Ok(())
}

// OpenCode 1.x の詳細は part テーブルから組み立てる。
fn opencode_detail(s: &mut Agent) {
    let Ok(conn) = open_scan_db(Path::new(&s.path)) else {
        return;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT p.data, m.data, p.time_created, m.id FROM part p \
         LEFT JOIN message m ON m.id = p.message_id \
         WHERE p.session_id = ?1 ORDER BY p.time_created DESC LIMIT 400",
    ) else {
        return;
    };
    let rows: Vec<(String, Option<String>, i64, Option<String>)> = stmt
        .query_map([s.session_id.as_str()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    let mut pending_reason = String::new();
    let mut seen_message = HashSet::new();
    for (i, (pdata, mdata, at, message_id)) in rows.iter().rev().enumerate() {
        let Ok(pv) = serde_json::from_str::<Value>(pdata) else {
            continue;
        };
        let message = mdata.as_deref().and_then(|m| serde_json::from_str::<Value>(m).ok());
        let role = message
            .as_ref()
            .and_then(|v| v.get("role").and_then(|x| x.as_str()).map(|x| x.to_string()))
            .unwrap_or_else(|| "assistant".into());
        let typ = pv.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let at = (*at).max(0) as u64;
        if let Some(id) = message_id.as_deref().filter(|id| !id.is_empty()) {
            if seen_message.insert(id.to_string()) {
                if let Some(message) = message.as_ref() {
                    opencode_note_message(&mut s.opencode, message, at);
                    if let Some((class, text)) = opencode_message_failure(message) {
                        s.opencode.items.push((
                            at,
                            TurnItem::Error {
                                class: class.clone(),
                                message: text,
                            },
                        ));
                        s.opencode.failed.push((at, class));
                    }
                }
            }
        }
        match typ {
            "text" => {
                let text = pv.get("text").and_then(|x| x.as_str()).unwrap_or("");
                let text = if role == "user" {
                    strip_wrapper(text)
                } else {
                    human_text(text)
                };
                if text.is_empty() && pending_reason.is_empty() {
                    continue;
                }
                let mut t = Turn {
                    id: format!("{}:{}", s.id, i),
                    at,
                    role: if role == "user" { "user".into() } else { "assistant".into() },
                    text: clip_body(&text, 4000),
                    reasoning: clip_reason(&pending_reason, 8000),
                    images: vec![],
                };
                if t.role == "user" {
                    t.reasoning.clear();
                    if !text.is_empty() {
                        s.opencode.markers.push(OpenCodeMarker {
                            started_at: at,
                            completed_at: 0,
                            end: OpenCodeEnd::Open,
                            usage: None,
                        });
                    }
                }
                pending_reason.clear();
                s.turns.push(t);
                s.logs.push(LogLine {
                    id: format!("{}:{}", s.id, i),
                    at,
                    stream: "stdout".into(),
                    text: clip(&text, 800),
                    role: role.clone(),
                });
            }
            "reasoning" => {
                let chunk = pv.get("text").and_then(|x| x.as_str()).unwrap_or("");
                if !chunk.is_empty() {
                    if !pending_reason.is_empty() {
                        pending_reason.push('\n');
                    }
                    pending_reason.push_str(chunk);
                    s.logs.push(LogLine {
                        id: format!("{}:r:{}", s.id, i),
                        at,
                        stream: "system".into(),
                        text: clip_reason(chunk, 8000),
                        role: "reasoning".into(),
                    });
                }
            }
            "tool" => {
                let tool = pv.get("tool").and_then(|x| x.as_str()).unwrap_or("");
                let input = pv
                    .pointer("/state/input")
                    .and_then(|i| {
                        i.get("command")
                            .or_else(|| i.get("description"))
                            .or_else(|| i.get("filePath"))
                            .or_else(|| i.get("path"))
                            .or_else(|| i.get("pattern"))
                    })
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                s.logs.push(LogLine {
                    id: format!("{}:t:{}", s.id, i),
                    at,
                    stream: "tool".into(),
                    text: clip(&format!("{tool} {input}").trim().to_string(), 800),
                    role: "tool".into(),
                });
                if let Some(item) = opencode_shell_command(&pv, at) {
                    s.opencode.items.push((at, item));
                }
                if let Some(item) = opencode_file_change(&pv) {
                    s.opencode.items.push((at, item));
                }
                if let Some(item) = opencode_plan(&pv) {
                    s.opencode.items.push((at, item));
                }
                if let Some(item) = opencode_tool_error(&pv) {
                    s.opencode.items.push((at, item));
                }
            }
            _ => {}
        }
    }
}

/// 開いている発話へ assistant `message.data` を一度だけ載せる。
/// `completed_at` は `time.completed`。finish=stop だけで時刻が無いときは 0 のまま。
/// `tokens` は発話へ足す。`cost` は読まない。context は最後の `tokens` だけ。
fn opencode_note_message(trace: &mut OpenCodeTrace, message: &Value, at: u64) {
    if message.get("role").and_then(|x| x.as_str()) != Some("assistant") {
        return;
    }
    let Some(last) = trace.markers.len().checked_sub(1) else {
        return;
    };
    let usage = opencode_message_usage(message);
    if let Some(usage) = usage.as_ref() {
        trace.context_used = usage
            .input
            .saturating_add(usage.cached_input)
            .saturating_add(usage.cache_write);
    }
    let marker = &mut trace.markers[last];
    let clock = parse_time(message.pointer("/time/completed"));
    let finish = message.get("finish").and_then(|x| x.as_str()).unwrap_or("");
    let err = message.get("error").and_then(opencode_error_text).unwrap_or_default();
    if opencode_message_interrupted(finish, &err) {
        marker.end = OpenCodeEnd::Interrupted;
        marker.completed_at = clock.unwrap_or(at);
    } else if finish.eq_ignore_ascii_case("stop") || clock.is_some() {
        marker.end = OpenCodeEnd::Completed;
        marker.completed_at = clock.unwrap_or(0);
    } else {
        marker.end = OpenCodeEnd::Open;
        marker.completed_at = 0;
    }
    let Some(usage) = usage else {
        return;
    };
    match &mut marker.usage {
        Some(total) => {
            total.input = total.input.saturating_add(usage.input);
            total.cached_input = total.cached_input.saturating_add(usage.cached_input);
            total.cache_write = total.cache_write.saturating_add(usage.cache_write);
            total.output = total.output.saturating_add(usage.output);
            total.reasoning = total.reasoning.saturating_add(usage.reasoning);
        }
        None => marker.usage = Some(usage),
    }
}

/// assistant `message.data.tokens`。`cache.read` が cached_input、`cache.write` が cache_write。
fn opencode_message_usage(message: &Value) -> Option<TokenUsage> {
    let tokens = message.get("tokens").filter(|value| value.is_object())?;
    let cache = tokens.get("cache");
    Some(TokenUsage {
        input: json_num(tokens.get("input")),
        cached_input: json_num(cache.and_then(|value| value.get("read"))),
        cache_write: json_num(cache.and_then(|value| value.get("write"))),
        output: json_num(tokens.get("output")),
        reasoning: json_num(tokens.get("reasoning")),
    })
}

/// Read omitted usage from the OpenCode database for the session's location.
pub fn complete_opencode_usage(home: &Path, session: &mut crate::session::Session) -> Result<(), String> {
    use crate::agent::location::Location;
    let location = session.location.as_ref().unwrap_or(&Location::Native);
    let paths = crate::provider_paths::ProviderPaths::resolve(home, location)
        .map_err(|error| error.to_string())?;
    let needs_usage = |session: &crate::session::Session| {
        session.turns.iter().filter(|turn| turn.usage.is_none()).count()
    };
    let missing = needs_usage(session);
    let mut error = None;
    for path in paths.opencode_databases().into_iter().filter(|path| path.is_file()) {
        match read_opencode_usage(&path, session) {
            Ok(()) if needs_usage(session) < missing => return Ok(()),
            Ok(()) => {}
            Err(err) => error = Some(err.to_string()),
        }
    }
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}

/// OpenCode の記録にあるそのセッションの最後のメッセージの時刻（OpenCode 側の時計）。
/// ターンの前後を hisyocode の時計と比べないための区切りで、読めないときは `None`。
pub fn opencode_usage_baseline(
    home: &Path,
    location: &crate::agent::location::Location,
    native_id: &str,
) -> Option<u64> {
    opencode_turn_usage(home, location, native_id, None).ok()?.last_message_ms
}

/// ターンの終わりに OpenCode の記録から読んだ分。
pub struct OpenCodeTurnUsage {
    pub records: Vec<crate::session::ReportedUsage>,
    /// 読んだ時点の最後のメッセージの時刻。次のターンの区切りで、全部の記録を読めたときだけ入る。
    pub last_message_ms: Option<u64>,
}

/// OpenCode の記録から、`since_ms` より後の assistant メッセージごとの使用量を読む。
/// `since_ms` が `None` のときは使用量を読まず、最後のメッセージの時刻だけを返す。
/// 費用は OpenCode が計上した（0 より大きい）ものだけを渡し、それ以外は料金表で見積もる。
pub fn opencode_turn_usage(
    home: &Path,
    location: &crate::agent::location::Location,
    native_id: &str,
    since_ms: Option<u64>,
) -> Result<OpenCodeTurnUsage, String> {
    let paths = crate::provider_paths::ProviderPaths::resolve(home, location)
        .map_err(|error| error.to_string())?;
    let mut records = Vec::new();
    let mut last = None;
    let mut error = None;
    for path in paths.opencode_databases().into_iter().filter(|path| path.is_file()) {
        let read = open_scan_db(&path).and_then(|db| {
            let newest: Option<i64> = db.conn.query_row(
                "SELECT MAX(time_created) FROM message WHERE session_id = ?1", [native_id], |row| row.get(0),
            )?;
            let found = match since_ms {
                Some(since) if records.is_empty() => opencode_message_records(&db.conn, native_id, since)?,
                _ => Vec::new(),
            };
            Ok((newest, found))
        });
        match read {
            Ok((newest, found)) => {
                last = last.max(newest.map(|at| at.max(0) as u64));
                if records.is_empty() {
                    records = found;
                }
            }
            Err(err) => error = Some(err.to_string()),
        }
    }
    match error {
        Some(error) if records.is_empty() => Err(error),
        Some(_) => Ok(OpenCodeTurnUsage { records, last_message_ms: None }),
        None => Ok(OpenCodeTurnUsage { records, last_message_ms: Some(last.unwrap_or(0)) }),
    }
}

fn opencode_message_records(
    conn: &rusqlite::Connection,
    native_id: &str,
    since_ms: u64,
) -> rusqlite::Result<Vec<crate::session::ReportedUsage>> {
    let mut stmt = conn.prepare(
        "SELECT id, data FROM message WHERE session_id = ?1 AND time_created > ?2 ORDER BY time_created, id",
    )?;
    let mut rows = stmt.query(rusqlite::params![native_id, since_ms as i64])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let data: String = row.get(1)?;
        let Ok(message) = serde_json::from_str::<Value>(&data) else { continue };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(usage) = opencode_message_usage(&message).filter(|usage| *usage != TokenUsage::default()) else {
            continue;
        };
        let Some(model) = message.get("modelID").and_then(Value::as_str).filter(|model| !model.is_empty()) else {
            continue;
        };
        let cost_usd = message.get("cost").and_then(Value::as_f64)
            .filter(|cost| cost.is_finite() && *cost > 0.)
            .and_then(serde_json::Number::from_f64);
        records.push(crate::session::ReportedUsage {
            request: Some((id, String::new())),
            model: model.to_owned(),
            usage,
            cost_usd,
            service_tier: None,
        });
    }
    Ok(records)
}

/// Fill usage omitted by ACP from messages for a single owned OpenCode session.
pub fn read_opencode_usage(path: &Path, session: &mut crate::session::Session) -> rusqlite::Result<()> {
    let db = open_scan_db(path)?;
    opencode_usage_from(&db.conn, session)
}

fn opencode_usage_from(conn: &rusqlite::Connection, session: &mut crate::session::Session) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "SELECT time_created, data FROM message WHERE session_id = ?1
         AND (?2 IS NULL OR time_created >= ?2)
         AND (?3 IS NULL OR time_created <= ?3)
         ORDER BY time_created",
    )?;
    let mut rows = stmt.query(rusqlite::params![
        session.id.0,
        session.started_at.map(|v| v as i64),
        session.updated_at.map(|v| v as i64),
    ])?;
    let mut timeline: Vec<(u64, Option<TokenUsage>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let at: i64 = row.get(0)?;
        let at = at.max(0) as u64;
        let data: String = row.get(1)?;
        if let Ok(message) = serde_json::from_str::<Value>(&data) {
            let role = message.get("role").and_then(Value::as_str);
            if role == Some("assistant") {
                if let Some(usage) = opencode_message_usage(&message) {
                    timeline.push((at, Some(usage)));
                }
            } else if role == Some("user") {
                timeline.push((at, None));
            }
        }
    }
    let mut last_context = None;
    let mut messages = timeline.into_iter().peekable();
    let turn_count = session.turns.len();
    for idx in 0..turn_count {
        let Some(start) = session.turns[idx].started_at else {
            continue;
        };
        let next_start = session.turns[idx + 1..]
            .iter()
            .find_map(|next| next.started_at);
        let completed = session.turns[idx].completed_at;
        let mut usage: Option<TokenUsage> = None;
        while let Some(&(at, _)) = messages.peek() {
            if next_start.is_some_and(|next| at >= next) {
                break;
            }
            if completed.is_some_and(|end| at > end) {
                break;
            }
            if at < start {
                messages.next();
                continue;
            }
            let is_user = messages.peek().is_some_and(|(_, u)| u.is_none());
            if is_user && usage.is_some() {
                break;
            }
            if let Some((at, Some(next))) = messages.next() {
                last_context = Some((
                    at,
                    next.input
                        .saturating_add(next.cached_input)
                        .saturating_add(next.cache_write),
                ));
                usage.get_or_insert_with(TokenUsage::default).add(&next);
            }
        }
        if session.turns[idx].usage.is_none() {
            if let Some(usage) = &usage {
                session.usage.add(usage);
            }
            session.turns[idx].usage = usage;
        }
    }
    if let Some((at, used)) = last_context.filter(|_| session.context.is_none()) {
        session.context = Some(crate::session::ContextWindow { used, max: None, auto_compact_threshold: None });
        session.context_updated_at = Some(at);
    }
    Ok(())
}

fn opencode_message_interrupted(finish: &str, err: &str) -> bool {
    let finish = finish.trim().to_ascii_lowercase();
    if matches!(
        finish.as_str(),
        "abort" | "aborted" | "cancelled" | "canceled" | "interrupted"
    ) {
        return true;
    }
    let err = err.to_ascii_lowercase();
    err.contains("tool execution aborted") || err.contains("task cancelled")
}

/// assistant の `finish` が error/fail、または `error` が空でないときだけ発話を落とす。
/// `message.data` にセッション単位の別エラーキーは無い。
fn opencode_message_failure(message: &Value) -> Option<(ErrorClass, String)> {
    if message.get("role").and_then(|x| x.as_str()) != Some("assistant") {
        return None;
    }
    let finish = message.get("finish").and_then(|x| x.as_str()).unwrap_or("");
    let err = message.get("error").and_then(opencode_error_text).unwrap_or_default();
    if !opencode_finish_fails(finish) && err.is_empty() {
        return None;
    }
    let text = if err.is_empty() { finish.trim().to_string() } else { err };
    Some((classify_error(&text), text))
}

fn opencode_finish_fails(finish: &str) -> bool {
    let finish = finish.trim();
    finish.eq_ignore_ascii_case("error")
        || finish.eq_ignore_ascii_case("fail")
        || finish.eq_ignore_ascii_case("failed")
}

/// `status` が error のツール。中断は Error にしない。本文は `state.error`、無ければ output。
fn opencode_tool_error(part: &Value) -> Option<TurnItem> {
    let state = part.get("state")?;
    if !opencode_failed(state) && !opencode_failed(part) {
        return None;
    }
    if opencode_tool_interrupted(state) {
        return None;
    }
    let message = opencode_tool_error_message(state);
    Some(TurnItem::Error {
        class: classify_error(&message),
        message,
    })
}

fn opencode_tool_interrupted(state: &Value) -> bool {
    if state.pointer("/metadata/interrupted").and_then(|x| x.as_bool()) == Some(true) {
        return true;
    }
    let text = opencode_tool_error_message(state).to_ascii_lowercase();
    text.contains("tool execution aborted") || text.contains("task cancelled")
}

fn opencode_tool_error_message(state: &Value) -> String {
    if let Some(text) = state.get("error").and_then(opencode_error_text) {
        if !text.is_empty() {
            return text;
        }
    }
    state.get("output").and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

fn opencode_error_text(value: &Value) -> Option<String> {
    error_field_text(value).or_else(|| {
        value
            .pointer("/data/message")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    })
}

fn opencode_shell_command(part: &Value, at: u64) -> Option<TurnItem> {
    let tool = part.get("tool").and_then(|x| x.as_str()).unwrap_or("");
    let name = part.get("name").and_then(|x| x.as_str()).unwrap_or("");
    if !opencode_shell_id(tool) && !opencode_shell_id(name) {
        return None;
    }
    let command = part
        .pointer("/state/input/command")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    if command.is_empty() {
        return None;
    }
    let state = part.get("state");
    let exit_code = opencode_exit_code(part, state);
    let end = match state.and_then(|state| state.get("status")).and_then(Value::as_str) {
        Some("completed") => crate::session::CommandEnd::Succeeded,
        Some("failed" | "error") => crate::session::CommandEnd::Failed,
        _ => crate::session::CommandEnd::Unspecified,
    };
    Some(TurnItem::Command {
        command: command.to_string(),
        context: command_context(
            parse_time(part.pointer("/state/time/start")).unwrap_or(at),
            part.pointer("/state/input"),
        ),
        exit_code,
        output: state.and_then(opencode_output),
        end,
    })
}

fn opencode_shell_id(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("bash") || name.eq_ignore_ascii_case("shell")
}

/// edit / write / patch。失敗はファイルを変えていない。行数は `line_count`。
fn opencode_file_change(part: &Value) -> Option<TurnItem> {
    let tool = part.get("tool").and_then(|x| x.as_str()).unwrap_or("");
    let name = part.get("name").and_then(|x| x.as_str()).unwrap_or("");
    if !opencode_file_tool(tool) && !opencode_file_tool(name) {
        return None;
    }
    if opencode_failed(part)
        || part.get("state").is_some_and(opencode_failed)
        || part.pointer("/state/metadata").is_some_and(opencode_failed)
    {
        return None;
    }
    let input = part.pointer("/state/input").unwrap_or(&Value::Null);
    let path = input
        .get("filePath")
        .or_else(|| input.get("path"))
        .or_else(|| input.get("file"))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        return None;
    }
    let old = input
        .get("oldString")
        .or_else(|| input.get("oldText"))
        .and_then(|value| value.as_str());
    let new = input
        .get("newString")
        .or_else(|| input.get("content"))
        .or_else(|| input.get("newText"))
        .and_then(|value| value.as_str());
    let (additions, deletions) = if old.is_some() {
        (Some(line_count(new.unwrap_or(""))), Some(line_count(old.unwrap_or(""))))
    } else if new.is_some() {
        (Some(line_count(new.unwrap_or(""))), None)
    } else {
        (None, None)
    };
    Some(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    })
}

fn opencode_file_tool(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    // todowrite は "write" を含むがファイル変更ではない。
    if name.contains("todowrite") {
        return false;
    }
    name.contains("edit") || name.contains("write") || name.contains("patch")
}

/// `todowrite` の todos。空なら積まない。part ごとに別の Plan。
fn opencode_plan(part: &Value) -> Option<TurnItem> {
    let tool = part.get("tool").and_then(|x| x.as_str()).unwrap_or("");
    let name = part.get("name").and_then(|x| x.as_str()).unwrap_or("");
    if !opencode_todo_tool(tool) && !opencode_todo_tool(name) {
        return None;
    }
    let source = part
        .pointer("/state/input")
        .filter(|value| value.get("todos").is_some())
        .or_else(|| part.pointer("/state/metadata").filter(|value| value.get("todos").is_some()))?;
    let mut args = source.clone();
    if let Some(Value::Array(steps)) = args.get_mut("todos") {
        steps.retain(|step| {
            let status = step.get("status").and_then(|value| value.as_str()).unwrap_or("");
            !status.eq_ignore_ascii_case("cancelled")
        });
    }
    let steps = plan_steps(&args);
    if steps.is_empty() {
        None
    } else {
        Some(TurnItem::Plan { steps })
    }
}

fn opencode_todo_tool(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("todowrite")
}

fn opencode_output(state: &Value) -> Option<String> {
    let text = state
        .get("output")
        .and_then(|x| x.as_str())
        .or_else(|| state.pointer("/metadata/output").and_then(|x| x.as_str()))?;
    if text.is_empty() {
        None
    } else {
        Some(trunc_output(text))
    }
}

fn opencode_exit_code(part: &Value, state: Option<&Value>) -> Option<i32> {
    let state = state.unwrap_or(&Value::Null);
    let meta = state.get("metadata").unwrap_or(&Value::Null);
    if let Some(code) = opencode_numeric_exit(meta).or_else(|| opencode_numeric_exit(state)) {
        return Some(code);
    }
    if opencode_failed(part) || opencode_failed(state) || opencode_failed(meta) {
        Some(1)
    } else {
        None
    }
}

fn opencode_numeric_exit(v: &Value) -> Option<i32> {
    v.get("exit").and_then(i32_value).or_else(|| exit_code_of(v))
}

fn opencode_failed(v: &Value) -> bool {
    if v.get("is_error").and_then(|x| x.as_bool()) == Some(true) {
        return true;
    }
    let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
    status.eq_ignore_ascii_case("failed") || status.eq_ignore_ascii_case("error")
}

fn i32_value(value: &Value) -> Option<i32> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
        .and_then(|n| i32::try_from(n).ok())
}

fn col_idx(cols: &[String], names: &[&str]) -> Option<usize> {
    cols.iter()
        .position(|c| names.iter().any(|n| c.eq_ignore_ascii_case(n)))
}

fn sql_str(row: &rusqlite::Row<'_>, cols: &[String], names: &[&str]) -> Option<String> {
    let i = col_idx(cols, names)?;
    row.get::<_, Option<String>>(i).ok().flatten().filter(|s| !s.is_empty())
}

fn sql_i64(row: &rusqlite::Row<'_>, cols: &[String], names: &[&str]) -> Option<i64> {
    let i = col_idx(cols, names)?;
    row.get::<_, Option<i64>>(i).ok().flatten()
}

fn sql_time(row: &rusqlite::Row<'_>, cols: &[String], names: &[&str]) -> Option<u64> {
    if let Some(n) = sql_i64(row, cols, names) {
        let u = n.max(0) as u64;
        return Some(if u < 1_000_000_000_000 { u * 1000 } else { u });
    }
    sql_str(row, cols, names).and_then(|s| datetime_ms(&s))
}

// bool は先頭と末尾の間に読んでいない範囲があるか。
fn read_prefix_and_tail(path: &Path, max_head_lines: usize, extra_head: usize, tail_n: usize) -> Option<(String, String, bool)> {
    const FIRST_CAP: usize = 512 * 1024;
    let (head, head_bytes) = {
        let f = fs::File::open(path).ok()?;
        let mut reader = BufReader::new(f);
        let mut head = String::new();
        let mut line = String::new();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        if line.len() > FIRST_CAP {
            let n = line.floor_char_boundary(FIRST_CAP);
            line.truncate(n);
            line.push('\n');
        }
        head.push_str(&line);
        let mut used = n;
        for _ in 1..max_head_lines {
            line.clear();
            let n = reader.read_line(&mut line).ok()?;
            if n == 0 {
                break;
            }
            used += n;
            head.push_str(&line);
            if used >= extra_head {
                break;
            }
        }
        (head, used)
    };
    let len = fs::metadata(path).ok()?.len() as usize;
    if len <= head_bytes && max_head_lines > 0 {
        return Some((head, String::new(), false));
    }
    let tail_start = len.saturating_sub(tail_n);
    let start = if max_head_lines == 0 { tail_start } else { head_bytes.max(tail_start) };
    let has_gap = start > head_bytes;
    // 途中から読むときは、UTF-8 に変換する前に途中の行を落とす。
    let check_boundary = start > 0 && (has_gap || max_head_lines == 0);
    let mut f = fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start((start - usize::from(check_boundary)) as u64)).ok()?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail).ok()?;
    let tail = if check_boundary {
        let start = tail.iter().position(|byte| *byte == b'\n').map_or(tail.len(), |i| i + 1);
        &tail[start..]
    } else {
        &tail
    };
    Some((head, String::from_utf8_lossy(tail).into_owned(), has_gap))
}

fn read_terminal_edges(path: &Path) -> Option<(String, String, bool)> {
    const HEAD_BYTES: u64 = 512 * 1024;
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut head = Vec::new();
    (&mut file).take(HEAD_BYTES).read_to_end(&mut head).ok()?;
    if len <= HEAD_BYTES {
        return Some((String::from_utf8_lossy(&head).into_owned(), String::new(), false));
    }

    let head_end = head.iter().rposition(|&byte| byte == b'\n').map_or(0, |index| index + 1);
    let start = (head_end as u64).max(len.saturating_sub(LIST_TAIL as u64));
    file.seek(SeekFrom::Start(start - 1)).ok()?;
    let mut tail = Vec::new();
    file.take(LIST_TAIL as u64 + 1).read_to_end(&mut tail).ok()?;
    let tail_start = tail.iter().position(|&byte| byte == b'\n').map_or(tail.len(), |index| index + 1);
    Some((
        String::from_utf8_lossy(&head[..head_end]).into_owned(),
        String::from_utf8_lossy(&tail[tail_start..]).into_owned(),
        start > head_end as u64,
    ))
}

fn push_terminal_message(turns: &mut Vec<Turn>, role: &str, text: String, at: u64) {
    // 同じ発言を記録する Codex の response_item と event_msg をまとめる。
    if let Some(previous) = turns.last_mut().filter(|turn| turn.role == role) {
        if previous.text == text {
            return;
        }
        if role == "assistant" && (text.starts_with(&previous.text) || previous.text.starts_with(&text)) {
            if text.len() > previous.text.len() {
                previous.text = text;
                previous.at = at;
            }
            return;
        }
    }
    turns.push(Turn {
        id: format!("terminal-{}", turns.len()),
        role: role.to_owned(),
        text,
        at,
        reasoning: String::new(),
        images: Vec::new(),
    });
}

pub(crate) fn usable_model(m: &str) -> bool {
    let t = m.trim();
    if t.is_empty() {
        return false;
    }
    let l = t.to_ascii_lowercase();
    !matches!(l.as_str(), "codex" | "gpt" | "claude" | "cursor" | "default" | "unknown" | "auto")
}

fn json_model(v: &Value) -> Option<String> {
    const PATHS: &[&str] = &[
        "/payload/model",
        "/payload/info/model",
        "/payload/config/model",
        "/payload/turn_context/model",
        "/item/model",
        "/message/model",
        "/model",
    ];
    for p in PATHS {
        if let Some(m) = v.pointer(p).and_then(|x| x.as_str()) {
            if usable_model(m) {
                return Some(m.trim().into());
            }
        }
    }
    None
}

fn sniff_model(s: &str) -> Option<String> {
    let key = "\"model\"";
    let mut from = 0;
    while let Some(at) = s[from..].find(key) {
        let i = from + at + key.len();
        let rest = s[i..].trim_start();
        if let Some(rest) = rest.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(r) = rest.strip_prefix('"') {
                if let Some(end) = r.find('"') {
                    let m = &r[..end];
                    if usable_model(m) {
                        return Some(m.into());
                    }
                }
            }
        }
        from = i;
    }
    None
}

fn parse_toml_model(raw: &str) -> String {
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with('#') {
            continue;
        }
        let lower = t.to_ascii_lowercase();
        if !(lower.starts_with("model=") || lower.starts_with("model =")) {
            continue;
        }
        let rest = t.split_once('=').map(|(_, r)| r.trim()).unwrap_or("");
        let m = rest.trim_matches('"').trim_matches('\'').trim();
        if usable_model(m) {
            return m.into();
        }
    }
    String::new()
}

fn codex_config_model(session_path: &Path) -> String {
    use crate::agent::location::{self, Location};
    let location = location::unc_linux(&session_path.to_string_lossy())
        .map_or(Location::Native, |(distro, _)| Location::Wsl { distro });
    let home = crate::sys::home_dir();
    crate::provider_paths::ProviderPaths::resolve(&home, &location)
        .ok()
        .and_then(|paths| fs::read_to_string(paths.codex().join("config.toml")).ok())
        .map_or_else(String::new, |raw| parse_toml_model(&raw))
}

fn json_num(v: Option<&Value>) -> u64 {
    let Some(v) = v else {
        return 0;
    };
    v.as_u64()
        .or_else(|| v.as_i64().map(|n| n.max(0) as u64))
        .or_else(|| v.as_f64().filter(|n| n.is_finite()).map(|n| n.max(0.0) as u64))
        .unwrap_or(0)
}

fn usage_of(u: &Value) -> TokenUse {
    let input = json_num(
        u.get("input_tokens")
            .or(u.get("inputTokens"))
            .or(u.get("prompt_tokens")),
    );
    let cached = json_num(u.get("cached_input_tokens").or(u.get("cachedInputTokens")))
        + json_num(u.get("cache_read_input_tokens"))
        + json_num(u.get("cache_creation_input_tokens"));
    let output = json_num(
        u.get("output_tokens")
            .or(u.get("outputTokens"))
            .or(u.get("completion_tokens")),
    );
    let reason = json_num(
        u.get("reasoning_output_tokens")
            .or(u.get("reasoning_tokens"))
            .or(u.get("output_reasoning_tokens")),
    );
    let mut t = TokenUse {
        input,
        cached,
        output,
        reason,
        total: json_num(u.get("total_tokens").or(u.get("totalTokens"))),
    };
    t.fill();
    t
}

enum Tok {
    Total(TokenUse),
    Delta(TokenUse),
}

fn pull_tokens(v: &Value) -> Option<Tok> {
    for p in [
        "/payload/info/total_token_usage",
        "/info/total_token_usage",
        "/payload/total_token_usage",
        "/total_token_usage",
    ] {
        if let Some(u) = v.pointer(p) {
            let t = usage_of(u);
            if t.weight() > 0 {
                return Some(Tok::Total(t));
            }
        }
    }
    for p in [
        "/payload/info/last_token_usage",
        "/info/last_token_usage",
        "/message/usage",
        "/usage",
        "/payload/usage",
        "/item/usage",
        "/params/update/usage",
        "/update/usage",
    ] {
        if let Some(u) = v.pointer(p) {
            let t = usage_of(u);
            if t.weight() > 0 {
                return Some(Tok::Delta(t));
            }
        }
    }
    None
}

fn harvest_codex_tokens(path: &Path) -> TokenUse {
    let Some((_, tail, _)) = read_prefix_and_tail(path, 0, 0, 768 * 1024) else {
        return TokenUse::default();
    };
    let mut stats = TokenUse::default();
    let mut have_total = false;
    for line in tail.lines() {
        if !(line.contains("token_count") || line.contains("total_token_usage") || line.contains("\"usage\"")) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match pull_tokens(&v) {
            Some(Tok::Total(t)) => {
                have_total = true;
                if t.weight() >= stats.weight() {
                    stats = t;
                }
            }
            Some(Tok::Delta(t)) if !have_total => stats.add(&t),
            _ => {}
        }
    }
    stats.fill();
    stats
}

const COMMAND_OUTPUT_MAX: usize = 2048;

#[derive(Default)]
struct CodexBuild {
    trace: CodexTrace,
    current: Option<usize>,
    commands: HashMap<String, usize>,
    pending: Vec<PendingPatch>,
    image_calls: std::collections::HashSet<String>,
    exec_image_views: Option<(String, Vec<usize>)>,
    preview_calls: std::collections::HashSet<String>,
}

// The desktop event log contains ImageView IDs and paths. Read only the image
// records from the matching Codex rollout, including results appended after a view.
#[derive(Default)]
pub(crate) struct CodexImages {
    path: PathBuf,
    offset: u64,
    scan: Option<Box<CodexBuild>>,
    views: HashMap<String, usize>,
}

impl CodexImages {
    pub(crate) fn refresh(&mut self, path: &Path) -> std::io::Result<()> {
        let mut file = fs::File::open(path)?;
        let len = file.metadata()?.len();
        if self.path != path || len < self.offset {
            *self = Self { path: path.to_owned(), ..Self::default() };
        }
        if len == self.offset {
            return Ok(());
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let scan = self.scan.get_or_insert_default();
        let mut reader = BufReader::with_capacity(128 * 1024, file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if !line.ends_with(b"\n") {
                return Ok(());
            }
            self.offset += n as u64;
            let Ok(text) = std::str::from_utf8(&line) else { continue };
            if !text.contains("custom_tool_call") && !text.contains("ImageView") && !text.contains("imageView") {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else { continue };
            let payload = &record["payload"];
            match (record["type"].as_str(), payload["type"].as_str()) {
                (Some("response_item"), Some("custom_tool_call")) if payload["name"] == "exec" =>
                    scan.note_item(payload, 0),
                (Some("response_item"), Some("custom_tool_call_output")) if scan.exec_image_views.as_ref().is_some_and(|(_, slots)| !slots.is_empty()) =>
                    scan.note_images(payload, 0),
                (Some("event_msg"), Some("item_completed")) if matches!(payload["item"]["type"].as_str(), Some("ImageView" | "imageView")) =>
                {
                    let item = &payload["item"];
                    let slot = scan.trace.extras.len();
                    scan.note_images(item, 0);
                    if let Some(id) = item["id"].as_str().filter(|_| scan.trace.extras.len() > slot) {
                        self.views.insert(id.to_owned(), slot);
                    }
                }
                _ => {}
            }
        }
    }

    pub(crate) fn embedded(&self, id: &str) -> Option<&crate::conversation_image::ImageSource> {
        let slot = *self.views.get(id)?;
        let TurnItem::OutputImages { images, .. } = &self.scan.as_ref()?.trace.extras.get(slot)?.1 else { return None };
        let source = &images.first()?.source;
        matches!(source, crate::conversation_image::ImageSource::Base64(_)).then_some(source)
    }
}

struct PendingPatch {
    call_id: String,
    at: u64,
    items: Vec<TurnItem>,
}

impl CodexBuild {
    fn note(&mut self, v: &Value, at: u64) {
        let top = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if top == "turn_context" {
            if let Some(payload) = v.get("payload") {
                if let Some(raw) = effort_raw(payload) {
                    self.trace.effort = Some(parse_effort(raw));
                }
            }
            return;
        }
        if top == "response_item" {
            if let Some(payload) = v.get("payload") {
                self.note_item(payload, at);
            }
            return;
        }
        if top == "event_msg" {
            if let Some(payload) = v.get("payload") {
                self.note_event(payload, at);
            }
        }
    }

    fn note_event(&mut self, payload: &Value, at: u64) {
        let kind = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match kind {
            "view_image_tool_call" | "image_generation_end" => self.note_images(payload, at),
            "mcp_tool_call_end" => {
                self.note_images(payload, at);
                self.note_previews(payload, at);
            },
            "task_started" => {
                self.trace.markers.push(CodexMarker {
                    at,
                    started_at: parse_time(payload.get("started_at")).or(Some(at)),
                    completed_at: None,
                    end: CodexEnd::Open,
                });
                self.current = Some(self.trace.markers.len() - 1);
            }
            "task_complete" => {
                let started = parse_time(payload.get("started_at"));
                let completed = parse_time(payload.get("completed_at")).or(Some(at));
                if let Some(message) = task_error_message(payload) {
                    let class = classify_error(&message);
                    self.push_error(at, class.clone(), message);
                    self.close(at, started, completed, CodexEnd::Failed(class));
                } else {
                    self.close(at, started, completed, CodexEnd::Completed);
                }
            }
            "turn_aborted" | "interrupted" => {
                let completed = parse_time(payload.get("completed_at")).or(Some(at));
                self.close(at, parse_time(payload.get("started_at")), completed, CodexEnd::Interrupted);
            }
            "error" | "stream_error" => {
                let message = error_text(payload);
                let class = classify_error(&message);
                self.push_error(at, class.clone(), message);
                self.fail_open(class);
            }
            "token_count" => {
                if let Some(info) = payload.get("info") {
                    self.note_tokens(info, at);
                }
            }
            "context_compacted" => {
                if self.trace.context_at.is_none_or(|sample_at| sample_at < at) {
                    self.trace.context_at = Some(at);
                    self.trace.context_used = None;
                }
            }
            "exec_command_end" => self.note_exec_end(payload, at),
            // 新しい書式では、コマンドの終わりは item_completed の CommandExecution に載る。
            "item_completed" => {
                if let Some(item) = payload.get("item") {
                    match item["type"].as_str() {
                        Some("CommandExecution") => self.note_exec_end(item, at),
                        Some("HookPrompt") => self.trace.extras.extend(
                            crate::session_prompts::codex_hook_contexts(item)
                                .map(|context| (at, TurnItem::HookContext(context)))
                        ),
                        _ => self.note_images(item, at),
                    }
                }
            }
            "patch_apply_begin" | "patch_apply_end" => self.note_patch(payload, at),
            _ => {}
        }
    }

    fn note_item(&mut self, payload: &Value, at: u64) {
        let kind = payload.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let name = payload.get("name").and_then(|x| x.as_str()).unwrap_or("");
        let name = name.to_ascii_lowercase();
        match kind {
            "custom_tool_call" if name == "exec" => {
                self.exec_image_views = payload["call_id"].as_str().map(|id| (id.to_owned(), Vec::new()));
            }
            "function_call" if name == "shell" || name == "exec_command" => self.note_shell(payload, at),
            "function_call" if name == "update_plan" => self.note_plan(payload, at),
            "function_call" | "custom_tool_call" if name == "apply_patch" => self.note_apply_patch(payload, at),
            _ => {
                self.note_images(payload, at);
                if matches!(kind, "function_call_output" | "custom_tool_call_output")
                    && self.command_index(&call_id_of(payload)).is_none()
                {
                    self.note_previews(payload, at);
                }
            },
        }
    }

    fn note_previews(&mut self, item: &Value, at: u64) {
        let previews = crate::conversation_preview::from_tool(item);
        let call_id = item["call_id"].as_str().or(item["id"].as_str());
        if !previews.is_empty()
            && call_id.is_none_or(|id| id.is_empty() || self.preview_calls.insert(id.into()))
        {
            self.trace.extras.push((at, TurnItem::OutputPreviews { previews }));
        }
    }

    fn note_images(&mut self, item: &Value, at: u64) {
        let mut images = crate::conversation_image::codex_images(item);
        if images.is_empty() && matches!(item["type"].as_str(), Some("function_call_output" | "custom_tool_call_output")) {
            images = crate::conversation_image::content_images(&item["output"]);
        }
        let kind = item["type"].as_str();
        let views = if kind == Some("custom_tool_call_output") {
            self.exec_image_views.take_if(|(id, _)| Some(id.as_str()) == item["call_id"].as_str())
        } else {
            None
        };
        if images.is_empty() {
            return;
        }
        let call_id = item["call_id"].as_str().or(item["id"].as_str());
        if call_id.is_some_and(|id| !id.is_empty() && !self.image_calls.insert(id.into())) {
            return;
        }
        // Codex records paths as ImageView events, then returns the pixels in order
        // in the enclosing exec result. Keep the original positions and filenames.
        if let Some((_, slots)) = views {
            if slots.len() == images.len() && images.iter().all(|image|
                matches!(image.source, crate::conversation_image::ImageSource::Base64(_)))
            {
                for (slot, image) in slots.into_iter().zip(images) {
                    if let TurnItem::OutputImages { images, .. } = &mut self.trace.extras[slot].1 {
                        images[0].label = images[0].filename();
                        images[0].source = image.source;
                    }
                }
                return;
            }
        }
        if matches!(kind, Some("ImageView" | "imageView")) {
            if let Some((_, slots)) = &mut self.exec_image_views {
                slots.push(self.trace.extras.len());
            }
        }
        self.trace.extras.push((at, TurnItem::OutputImages { images, tool: true }));
    }

    fn note_tokens(&mut self, info: &Value, at: u64) {
        let max = json_num(info.get("model_context_window"));
        if max > 0 {
            self.trace.context_max = max;
            self.trace.saw_window = true;
        }
        let Some(last) = info.get("last_token_usage") else {
            return;
        };
        if !last.is_object() {
            return;
        }
        let used = if last.get("total_tokens").is_some() {
            json_num(last.get("total_tokens"))
        } else {
            json_num(last.get("input_tokens"))
        };
        self.trace.context_used = Some(used);
        self.trace.context_at = Some(at);
        self.trace.usages.push((at, token_usage_from(last)));
    }

    fn note_shell(&mut self, payload: &Value, at: u64) {
        let call_id = call_id_of(payload);
        let args = arg_value(payload);
        let command = command_text(&args);
        let context = command_context(at, Some(&args));
        if let Some(idx) = self.command_index(&call_id) {
            self.fill_command(idx, context.cwd, command, None, None, crate::session::CommandEnd::Unspecified);
            return;
        }
        self.push_command(call_id, (at, context), command, None, None, crate::session::CommandEnd::Unspecified);
    }

    fn note_exec_end(&mut self, payload: &Value, at: u64) {
        let call_id = call_id_of(payload);
        let command = command_text(payload);
        let exit_code = exit_code_of(payload);
        let output = payload.get("aggregated_output").and_then(|x| x.as_str()).map(trunc_output);
        let end = match payload.get("status").and_then(Value::as_str) {
            Some("completed") if exit_code.is_none() => crate::session::CommandEnd::Succeeded,
            Some("failed") => crate::session::CommandEnd::Failed,
            Some("declined" | "rejected") => crate::session::CommandEnd::Rejected,
            _ => crate::session::CommandEnd::Finished,
        };
        let mut context = command_context(at, Some(payload));
        context.started_at = parse_time(payload.get("started_at"));
        if let Some(idx) = self.command_index(&call_id) {
            self.fill_command(idx, context.cwd, command, exit_code, output, end);
            return;
        }
        self.push_command(call_id, (at, context), command, exit_code, output, end);
    }

    fn note_plan(&mut self, payload: &Value, at: u64) {
        let steps = plan_steps(&arg_value(payload));
        if steps.is_empty() {
            return;
        }
        self.trace.extras.push((at, TurnItem::Plan { steps }));
    }

    fn note_apply_patch(&mut self, payload: &Value, at: u64) {
        let items = patch_items(payload);
        self.store_patch(call_id_of(payload), at, items);
    }

    fn note_patch(&mut self, payload: &Value, at: u64) {
        self.store_patch(call_id_of(payload), at, patch_items(payload));
    }

    fn push_command(&mut self, call_id: String, (at, context): (u64, CommandContext), command: String, exit_code: Option<i32>, output: Option<String>, end: crate::session::CommandEnd) {
        let idx = self.trace.extras.len();
        self.trace.extras.push((
            at,
            TurnItem::Command {
                command,
                context,
                exit_code,
                output,
                end,
            },
        ));
        if !call_id.is_empty() {
            self.commands.insert(call_id, idx);
        }
    }

    fn fill_command(&mut self, idx: usize, cwd: Option<PathBuf>, command: String, exit_code: Option<i32>, output: Option<String>, end: crate::session::CommandEnd) {
        let Some((_, item)) = self.trace.extras.get_mut(idx) else {
            return;
        };
        let TurnItem::Command {
            command: slot,
            context,
            exit_code: exit_slot,
            output: out_slot,
            end: end_slot,
        } = item
        else {
            return;
        };
        if slot.is_empty() && !command.is_empty() {
            *slot = command;
        }
        if context.cwd.is_none() {
            context.cwd = cwd;
        }
        if exit_slot.is_none() {
            *exit_slot = exit_code;
        }
        if out_slot.is_none() {
            *out_slot = output;
        }
        if !end.is_unspecified() {
            *end_slot = end;
        }
    }

    fn command_index(&self, call_id: &str) -> Option<usize> {
        if call_id.is_empty() {
            None
        } else {
            self.commands.get(call_id).copied()
        }
    }

    fn store_patch(&mut self, call_id: String, at: u64, items: Vec<TurnItem>) {
        if items.is_empty() {
            return;
        }
        if call_id.is_empty() {
            for item in items {
                self.trace.extras.push((at, item));
            }
            return;
        }
        if let Some(slot) = self.pending.iter_mut().find(|slot| slot.call_id == call_id) {
            slot.items = items;
            return;
        }
        self.pending.push(PendingPatch { call_id, at, items });
    }

    fn push_error(&mut self, at: u64, class: ErrorClass, message: String) {
        self.trace.extras.push((at, TurnItem::Error { class, message }));
    }

    fn fail_open(&mut self, class: ErrorClass) {
        let Some(i) = self.current else {
            return;
        };
        let marker = &mut self.trace.markers[i];
        if end_rank(&CodexEnd::Failed(class.clone())) >= end_rank(&marker.end) {
            marker.end = CodexEnd::Failed(class);
        }
    }

    fn close(&mut self, at: u64, started: Option<u64>, completed: Option<u64>, end: CodexEnd) {
        if let Some(i) = self.current {
            let marker = &mut self.trace.markers[i];
            if marker.started_at.is_none() {
                marker.started_at = started;
            }
            if marker.completed_at.is_none() {
                marker.completed_at = completed;
            }
            if end_rank(&end) >= end_rank(&marker.end) {
                marker.end = end;
            }
            return;
        }
        self.trace.markers.push(CodexMarker {
            at,
            started_at: started,
            completed_at: completed,
            end,
        });
        self.current = Some(self.trace.markers.len() - 1);
    }

    fn flush(&mut self) {
        for pending in self.pending.drain(..) {
            for item in pending.items {
                self.trace.extras.push((pending.at, item));
            }
        }
    }
}

fn end_rank(end: &CodexEnd) -> u8 {
    match end {
        CodexEnd::Open => 0,
        CodexEnd::Completed => 1,
        CodexEnd::Interrupted => 2,
        CodexEnd::Failed(_) => 3,
    }
}

fn effort_raw(payload: &Value) -> Option<&str> {
    for key in ["effort", "reasoning_effort", "model_reasoning_effort"] {
        if let Some(raw) = payload.get(key).and_then(|x| x.as_str()) {
            let raw = raw.trim();
            if !raw.is_empty() {
                return Some(raw);
            }
        }
    }
    payload
        .pointer("/collaboration_mode/settings/reasoning_effort")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
}

pub(crate) fn parse_effort(raw: &str) -> ReasoningEffort {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" => ReasoningEffort::Minimal,
        "low" => ReasoningEffort::Low,
        "medium" => ReasoningEffort::Medium,
        "high" => ReasoningEffort::High,
        "xhigh" => ReasoningEffort::XHigh,
        _ => ReasoningEffort::Other(raw.trim().to_string()),
    }
}

#[derive(Default)]
struct ClaudeBuild {
    trace: ClaudeTrace,
    pending_hook_context: Vec<(u64, TurnItem)>,
    /// tool_use id → (marker index, items index)
    bash: HashMap<String, (usize, usize)>,
    /// 同じ呼び出しの分割行は、最初の場所に項目ごとの最大値を積む。
    requests: HashMap<(String, String), (usize, TokenUsage)>,
    saw_per_turn_effort: bool,
}

impl ClaudeBuild {
    fn observe(&mut self, role: &str, text: &str, v: &Value, at: u64, new_turn: bool) {
        if role == "user" && new_turn {
            // Claude は中断を直後の user 行で知らせるので、直前の発話を中断にする。
            let end = if text.contains("[Request interrupted by user") {
                if let Some(prev) = self.trace.markers.last_mut() {
                    if !matches!(prev.end, ClaudeEnd::Failed(_)) {
                        prev.end = ClaudeEnd::Interrupted;
                    }
                }
                ClaudeEnd::Interrupted
            } else {
                ClaudeEnd::Open
            };
            self.trace.markers.push(ClaudeMarker {
                started_at: at,
                completed_at: at,
                end,
                errors: Vec::new(),
                items: std::mem::take(&mut self.pending_hook_context),
                usage: None,
                reported_usage: Vec::new(),
            });
            return;
        }
        if let Some((class, message)) = claude_error(v, text) {
            self.fail(at, class, message);
            return;
        }
        self.touch(at);
        if role == "assistant" && !text.is_empty() {
            if let Some(marker) = self.trace.markers.last_mut() {
                marker.end = ClaudeEnd::Completed;
            }
        }
    }

    fn note_hook_context(&mut self, record: &Value, at: u64) {
        for context in crate::session_prompts::claude_hook_contexts(record) {
            let target = self.trace.markers.last_mut()
                .filter(|marker| context.event != "SessionStart" || matches!(marker.end, ClaudeEnd::Open));
            let items = target.map_or(&mut self.pending_hook_context, |marker| &mut marker.items);
            if !items.iter().any(|(_, item)| matches!(item, TurnItem::HookContext(known) if *known == context)) {
                items.push((at, TurnItem::HookContext(context)));
            }
        }
    }

    fn note_error(&mut self, v: &Value, text: &str, at: u64) {
        if let Some((class, message)) = claude_error(v, text) {
            self.fail(at, class, message);
        }
    }

    fn fail(&mut self, at: u64, class: ErrorClass, message: String) {
        self.touch(at);
        let item = TurnItem::Error { class: class.clone(), message };
        let Some(marker) = self.trace.markers.last_mut() else {
            return;
        };
        marker.end = ClaudeEnd::Failed(class);
        marker.errors.push(item);
    }

    fn touch(&mut self, at: u64) {
        if let Some(marker) = self.trace.markers.last_mut() {
            if at > marker.completed_at {
                marker.completed_at = at;
            }
        }
    }

    /// Bash、Edit 系、TodoWrite の tool_use / tool_result。本文が空で turn に残らない行もここで見る。
    fn note_bash(&mut self, v: &Value, at: u64) {
        self.note_assistant_meta(v, at);
        let Some(blocks) = v.pointer("/message/content").and_then(|c| c.as_array()) else {
            return;
        };
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let role = v.pointer("/message/role").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "assistant" || role == "assistant" {
            for block in blocks {
                self.note_bash_use(block, at, v.get("cwd").and_then(Value::as_str));
                self.note_file_use(block, at);
                self.note_plan_use(block, at);
            }
            return;
        }
        if kind == "user" || role == "user" {
            let exit = claude_result_exit(v);
            for block in blocks {
                let open_images = self.note_bash_result(block, exit);
                if block["type"] == "tool_result" {
                    let previews = crate::conversation_preview::from_tool(&block["content"]);
                    if !previews.is_empty() {
                        self.push_item(block, at, TurnItem::OutputPreviews { previews });
                    }
                    let mut images = crate::conversation_image::content_images(&block["content"]);
                    images.extend(open_images);
                    if !images.is_empty() {
                        self.push_item(block, at, TurnItem::OutputImages { images, tool: true });
                    }
                }
            }
        }
    }

    /// assistant の usage と effort。本文が無いツール行も `note_bash` の入口で見る。
    fn note_assistant_meta(&mut self, v: &Value, at: u64) {
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "system" && v.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            if self.trace.context_at.is_none_or(|sample_at| sample_at < at) {
                self.trace.context_used = crate::usage::claude_post_compact_tokens(v);
                self.trace.context_at = Some(at);
            }
            return;
        }
        let role = v.pointer("/message/role").and_then(|x| x.as_str()).unwrap_or("");
        if kind != "assistant" && role != "assistant" {
            return;
        }
        self.note_effort(v);
        let Some(raw) = v.pointer("/message/usage").filter(|usage| usage.is_object()) else {
            return;
        };
        let usage = claude_usage(raw);
        let request = crate::usage::claude_usage_key(v);
        let duplicate = request.as_ref().and_then(|key| self.requests.get_mut(key));
        let input = usage.input
            .saturating_add(usage.cached_input)
            .saturating_add(usage.cache_write);
        if duplicate.is_none() && input > 0
            && v.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>")
        {
            self.trace.context_at = Some(at);
            self.trace.context_used = Some(input);
        }
        let Some(last) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        let (turn, additional) = match duplicate {
            Some((turn, held)) => {
                let previous = held.clone();
                held.keep_max(&usage);
                (*turn, held.saturating_sub(&previous))
            }
            None => {
                if let Some(key) = request {
                    self.requests.insert(key, (last, usage.clone()));
                }
                (last, usage.clone())
            }
        };
        let marker = &mut self.trace.markers[turn];
        marker.usage.get_or_insert_with(TokenUsage::default).add(&additional);
        if let Some(mut record) = crate::usage::claude_reported_usage(v, &usage) {
            if let Some((_, held)) = record.request.as_ref().and_then(|key| self.requests.get(key)) {
                record.usage = held.clone();
            }
            crate::usage::merge_reported_usage(&mut marker.reported_usage, record);
        } else if let Some(held) = marker.reported_usage.iter_mut().find(|held| {
            held.request.is_some() && held.request == crate::usage::claude_usage_key(v)
        }) {
            held.usage.keep_max(&usage);
        }
    }

    fn note_effort(&mut self, v: &Value) {
        let per_turn = v
            .get("perTurnEffort")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|raw| !raw.is_empty());
        if let Some(raw) = per_turn {
            self.trace.effort = Some(parse_effort(raw));
            self.saw_per_turn_effort = true;
            return;
        }
        if self.saw_per_turn_effort {
            return;
        }
        let Some(raw) = v.get("effort").and_then(|x| x.as_str()).map(str::trim).filter(|raw| !raw.is_empty()) else {
            return;
        };
        self.trace.effort = Some(parse_effort(raw));
    }

    fn note_bash_use(&mut self, block: &Value, at: u64, cwd: Option<&str>) {
        if block.get("type").and_then(|x| x.as_str()) != Some("tool_use") {
            return;
        }
        if block.get("name").and_then(|x| x.as_str()) != Some("Bash") {
            return;
        }
        let command = block.get("input").map(command_text).unwrap_or_default();
        if command.is_empty() {
            return;
        }
        self.push_item(
            block,
            at,
            TurnItem::Command {
                command,
                context: CommandContext { started_at: Some(at), cwd: cwd.map(PathBuf::from) },
                exit_code: None,
                output: None,
                end: crate::session::CommandEnd::Unspecified,
            },
        );
    }

    fn note_file_use(&mut self, block: &Value, at: u64) {
        let Some(item) = claude_file_change(block) else {
            return;
        };
        self.push_item(block, at, item);
    }

    fn note_plan_use(&mut self, block: &Value, at: u64) {
        if block.get("type").and_then(|x| x.as_str()) != Some("tool_use") {
            return;
        }
        if block.get("name").and_then(|x| x.as_str()) != Some("TodoWrite") {
            return;
        }
        let Some(input) = block.get("input") else {
            return;
        };
        let steps = plan_steps(input);
        if steps.is_empty() {
            return;
        }
        // 呼び出しごとに Plan を積む。まとめない。
        self.push_item(block, at, TurnItem::Plan { steps });
    }

    fn push_item(&mut self, block: &Value, at: u64, item: TurnItem) {
        let Some(marker_idx) = self.trace.markers.len().checked_sub(1) else {
            return;
        };
        let item_idx = {
            let items = &mut self.trace.markers[marker_idx].items;
            let item_idx = items.len();
            items.push((at, item));
            item_idx
        };
        let Some(id) = block.get("id").and_then(|x| x.as_str()).filter(|id| !id.is_empty()) else {
            return;
        };
        self.bash.entry(id.to_string()).or_insert((marker_idx, item_idx));
    }

    fn note_bash_result(
        &mut self,
        block: &Value,
        record_exit: Option<i32>,
    ) -> Vec<crate::conversation_image::ConversationImage> {
        if block.get("type").and_then(|x| x.as_str()) != Some("tool_result") {
            return Vec::new();
        }
        let Some(id) = block.get("tool_use_id").and_then(|x| x.as_str()) else {
            return Vec::new();
        };
        let Some(&(marker_idx, item_idx)) = self.bash.get(id) else {
            return Vec::new();
        };
        let error_flag = block.get("is_error").and_then(Value::as_bool);
        let is_error = error_flag == Some(true);
        let images = if error_flag == Some(false) && record_exit.is_none_or(|code| code == 0) {
            self.trace.markers.get(marker_idx)
                .and_then(|marker| marker.items.get(item_idx))
                .and_then(|(_, item)| match item {
                    TurnItem::Command { command, context, .. } => Some(
                        crate::subagents::external::output_images(
                            command,
                            context.cwd.as_deref(),
                            &crate::sys::home_dir(),
                        ),
                    ),
                    _ => None,
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if is_error {
            let file = self
                .trace
                .markers
                .get(marker_idx)
                .and_then(|marker| marker.items.get(item_idx))
                .is_some_and(|(_, item)| matches!(item, TurnItem::FileChange { .. }));
            if file {
                // 失敗した編集はファイルを変えていない。
                self.trace.markers[marker_idx].items.remove(item_idx);
                for (marker, index) in self.bash.values_mut() {
                    if *marker == marker_idx && *index > item_idx {
                        *index -= 1;
                    }
                }
                self.bash.remove(id);
                return Vec::new();
            }
        }
        let Some(marker) = self.trace.markers.get_mut(marker_idx) else {
            return Vec::new();
        };
        let Some((_, item)) = marker.items.get_mut(item_idx) else {
            return Vec::new();
        };
        let TurnItem::Command { exit_code, output, end, .. } = item else {
            return Vec::new();
        };
        *end = match error_flag {
            Some(true) => crate::session::CommandEnd::Failed,
            Some(false) => crate::session::CommandEnd::Succeeded,
            None => crate::session::CommandEnd::Finished,
        };
        if exit_code.is_none() {
            *exit_code = record_exit;
        }
        if output.is_none() {
            if let Some(text) = claude_result_text(block.get("content")) {
                *output = Some(trunc_output(&text));
            }
        }
        images
    }
}

/// Edit / MultiEdit / Write / NotebookEdit。行数は `line_count`。
fn claude_file_change(block: &Value) -> Option<TurnItem> {
    if block.get("type").and_then(|x| x.as_str()) != Some("tool_use") {
        return None;
    }
    let name = block.get("name").and_then(|x| x.as_str())?;
    let input = block.get("input")?;
    let (path, additions, deletions) = match name {
        "Edit" => {
            let path = input.get("file_path").and_then(|x| x.as_str()).unwrap_or("");
            let additions = line_count(input.get("new_string").and_then(|x| x.as_str()).unwrap_or(""));
            let deletions = line_count(input.get("old_string").and_then(|x| x.as_str()).unwrap_or(""));
            (path, Some(additions), Some(deletions))
        }
        "MultiEdit" => {
            let path = input.get("file_path").and_then(|x| x.as_str()).unwrap_or("");
            let mut additions = 0u32;
            let mut deletions = 0u32;
            if let Some(edits) = input.get("edits").and_then(|x| x.as_array()) {
                for edit in edits {
                    additions = additions.saturating_add(line_count(
                        edit.get("new_string").and_then(|x| x.as_str()).unwrap_or(""),
                    ));
                    deletions = deletions.saturating_add(line_count(
                        edit.get("old_string").and_then(|x| x.as_str()).unwrap_or(""),
                    ));
                }
            }
            (path, Some(additions), Some(deletions))
        }
        "Write" => {
            let path = input.get("file_path").and_then(|x| x.as_str()).unwrap_or("");
            let additions = line_count(input.get("content").and_then(|x| x.as_str()).unwrap_or(""));
            (path, Some(additions), None)
        }
        "NotebookEdit" => {
            let path = input.get("notebook_path").and_then(|x| x.as_str()).unwrap_or("");
            (path, None, None)
        }
        _ => return None,
    };
    if path.is_empty() {
        return None;
    }
    Some(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    })
}

/// Bash の `toolUseResult` に終了コードは無い。あれば `exit_code` / `exitCode` を使う。
fn claude_result_exit(v: &Value) -> Option<i32> {
    v.get("toolUseResult")
        .or(v.get("tool_use_result"))
        .and_then(exit_code_of)
}

fn claude_result_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    if let Some(text) = content.get("text").and_then(|x| x.as_str()) {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let mut out = String::new();
    for part in parts {
        let text = part
            .as_str()
            .or_else(|| part.get("text").and_then(|x| x.as_str()));
        let Some(text) = text else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(text);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// API エラー行の分類と本文。`error` が短いコードならそれで分け、無ければ本文の文言で分ける。
fn claude_error(v: &Value, text: &str) -> Option<(ErrorClass, String)> {
    let assistant = v.get("type").and_then(|x| x.as_str()) == Some("assistant")
        || v.pointer("/message/role").and_then(|x| x.as_str()) == Some("assistant");
    if !assistant {
        return None;
    }
    let flagged = v.get("isApiErrorMessage").and_then(|x| x.as_bool()) == Some(true);
    let field = v.get("error").filter(|err| !err.is_null());
    if !flagged && field.is_none() {
        return None;
    }
    let detail = field.and_then(error_field_text);
    let body = text.trim();
    let message = if body.is_empty() { detail.clone().unwrap_or_default() } else { body.to_string() };
    let class = detail
        .as_deref()
        .and_then(claude_error_code)
        .unwrap_or_else(|| claude_error_text(&message));
    Some((class, message))
}

fn claude_error_code(code: &str) -> Option<ErrorClass> {
    match code {
        "rate_limit" | "rate_limit_error" | "billing_error" => Some(ErrorClass::UsageLimit),
        "authentication_failed" | "authentication_error" | "permission_error" => Some(ErrorClass::Permission),
        "server_error" | "api_error" | "overloaded_error" | "invalid_request" | "invalid_request_error"
        | "max_output_tokens" => Some(ErrorClass::Provider),
        _ => None,
    }
}

fn claude_error_text(message: &str) -> ErrorClass {
    let lower = message.to_ascii_lowercase();
    let any = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if any(&["limit reached", "credit balance"]) {
        ErrorClass::UsageLimit
    } else if any(&["authentication", "invalid api key", "oauth", "/login", "401", "403"]) {
        ErrorClass::Permission
    } else if any(&["connection error", "econnreset", "econnrefused", "timed out", "timeout", "fetch failed", "network"]) {
        ErrorClass::Transport
    } else {
        classify_error(message)
    }
}

fn error_field_text(err: &Value) -> Option<String> {
    if let Some(message) = err.as_str() {
        let message = message.trim();
        if !message.is_empty() {
            return Some(message.to_string());
        }
    }
    if let Some(message) = err.get("message").and_then(|x| x.as_str()) {
        let message = message.trim();
        if !message.is_empty() {
            return Some(message.to_string());
        }
    }
    None
}

fn grok_field_text(v: Option<&Value>) -> String {
    v.and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

/// `agent_result` が空でない文字列ならそれ。無ければ `error.message`、`error` 文字列、最後は "error"。
fn grok_stop_message(update: &Value) -> String {
    if let Some(text) = update.get("agent_result").and_then(|x| x.as_str()) {
        let text = text.trim();
        if !text.is_empty() {
            return text.to_string();
        }
    }
    if let Some(err) = update.get("error") {
        if let Some(message) = err.get("message").and_then(|x| x.as_str()) {
            let message = message.trim();
            if !message.is_empty() {
                return message.to_string();
            }
        }
        if let Some(message) = err.as_str() {
            let message = message.trim();
            if !message.is_empty() {
                return message.to_string();
            }
        }
    }
    "error".to_string()
}

/// 本文の usage / rate limit を先に取る。それ以外は `http` が Transport、`api` が Provider。
fn grok_retry_class(error_type: &str, message: &str, reason: &str) -> ErrorClass {
    if classify_error(message) == ErrorClass::UsageLimit || classify_error(reason) == ErrorClass::UsageLimit {
        return ErrorClass::UsageLimit;
    }
    match error_type {
        "http" => ErrorClass::Transport,
        "api" => ErrorClass::Provider,
        _ => classify_error(message),
    }
}

pub(crate) fn classify_error(message: &str) -> ErrorClass {
    let lower = message.to_ascii_lowercase();
    if lower.contains("usage limit")
        || lower.contains("usage_limit")
        || (lower.contains("hit your") && lower.contains("limit"))
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("429")
        || lower.contains("quota")
    {
        ErrorClass::UsageLimit
    } else if message.is_empty() {
        ErrorClass::Unknown
    } else {
        ErrorClass::Provider
    }
}

fn error_text(payload: &Value) -> String {
    if let Some(message) = payload.get("message").and_then(|x| x.as_str()) {
        return message.trim().to_string();
    }
    if let Some(err) = payload.get("error") {
        if let Some(message) = err.as_str() {
            return message.trim().to_string();
        }
        if let Some(message) = err.get("message").and_then(|x| x.as_str()) {
            return message.trim().to_string();
        }
    }
    String::new()
}

fn task_error_message(payload: &Value) -> Option<String> {
    let err = payload.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(message) = err.as_str() {
        return Some(message.trim().to_string());
    }
    if err.is_object() {
        let message = err.get("message").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        return Some(message);
    }
    None
}

fn claude_usage(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: json_num(usage.get("input_tokens")),
        cached_input: json_num(usage.get("cache_read_input_tokens")),
        cache_write: json_num(usage.get("cache_creation_input_tokens")),
        output: json_num(usage.get("output_tokens")),
        reasoning: json_num(usage.pointer("/output_tokens_details/thinking_tokens")),
    }
}

fn token_usage_from(usage: &Value) -> TokenUsage {
    TokenUsage {
        input: json_num(usage.get("input_tokens")),
        cached_input: json_num(usage.get("cached_input_tokens")),
        cache_write: json_num(
            usage
                .get("cache_write_input_tokens")
                .or(usage.get("cache_creation_input_tokens")),
        ),
        output: json_num(usage.get("output_tokens")),
        reasoning: json_num(
            usage
                .get("reasoning_output_tokens")
                .or(usage.get("reasoning_tokens")),
        ),
    }
}

fn call_id_of(payload: &Value) -> String {
    payload
        .get("call_id")
        .or(payload.get("callId"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn arg_value(payload: &Value) -> Value {
    match payload.get("arguments").or(payload.get("input")) {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::String(text.clone())),
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

fn command_context(at: u64, args: Option<&Value>) -> CommandContext {
    CommandContext {
        started_at: (at != 0).then_some(at),
        cwd: args.and_then(|args| args.get("workdir").or_else(|| args.get("cwd")))
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.is_empty())
            .map(|cwd| PathBuf::from(cwd.strip_prefix("file://").unwrap_or(cwd))),
    }
}

fn command_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.trim().to_string();
    }
    let command = value.get("command").or(value.get("cmd"));
    if let Some(args) = command.and_then(Value::as_array) {
        if let Ok(command) = shlex::try_join(args.iter().filter_map(Value::as_str)) {
            return command;
        }
    }
    join_cmd(command)
}

fn exit_code_of(payload: &Value) -> Option<i32> {
    let value = payload.get("exit_code").or(payload.get("exitCode"))?;
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| value.as_f64().filter(|n| n.is_finite()).map(|n| n as i64))
        .and_then(|n| i32::try_from(n).ok())
}

fn trunc_output(text: &str) -> String {
    if text.chars().count() <= COMMAND_OUTPUT_MAX {
        return text.to_string();
    }
    let mut out: String = text.chars().take(COMMAND_OUTPUT_MAX - 1).collect();
    out.push('…');
    out
}

fn plan_steps(args: &Value) -> Vec<PlanStep> {
    let Some(steps) = args
        .get("plan")
        .and_then(|x| x.as_array())
        .or(args.get("todos").and_then(|x| x.as_array()))
        .or(args.get("entries").and_then(|x| x.as_array()))
        .or(args.as_array())
    else {
        return Vec::new();
    };
    steps
        .iter()
        .filter_map(|step| {
            let text = step
                .get("step")
                .or(step.get("text"))
                .or(step.get("content"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return None;
            }
            let status = match step
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("pending")
                .to_ascii_lowercase()
                .as_str()
            {
                "in_progress" | "in-progress" | "inprogress" => PlanStepStatus::InProgress,
                "completed" | "complete" | "done" => PlanStepStatus::Completed,
                _ => PlanStepStatus::Pending,
            };
            Some(PlanStep {
                text: text.to_string(),
                status,
            })
        })
        .collect()
}

fn patch_items(payload: &Value) -> Vec<TurnItem> {
    if let Some(changes) = payload.get("changes") {
        let items = file_items(changes);
        if !items.is_empty() {
            return items;
        }
    }
    let text = payload
        .get("input")
        .and_then(|x| x.as_str())
        .or(payload.get("arguments").and_then(|x| x.as_str()))
        .unwrap_or("");
    files_from_apply_patch(text)
}

fn file_items(changes: &Value) -> Vec<TurnItem> {
    let Some(map) = changes.as_object() else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(path, change)| {
            if path.is_empty() {
                return None;
            }
            let (additions, deletions) = change_counts(change);
            Some(TurnItem::FileChange {
                path: PathBuf::from(path),
                additions,
                deletions,
            })
        })
        .collect()
}

fn change_counts(change: &Value) -> (Option<u32>, Option<u32>) {
    if let Some(text) = change.as_str() {
        return counted_diff(text);
    }
    let kind = change.get("type").and_then(|x| x.as_str()).unwrap_or("");
    if kind == "add" {
        return match change.get("content").and_then(|x| x.as_str()) {
            Some(content) => (Some(line_count(content)), Some(0)),
            None => (None, None),
        };
    }
    if kind == "delete" {
        return match change.get("content").and_then(|x| x.as_str()) {
            Some(content) => (Some(0), Some(line_count(content))),
            None => (None, None),
        };
    }
    if let Some(diff) = change
        .get("unified_diff")
        .or(change.get("diff"))
        .or(change.get("patch"))
        .and_then(|x| x.as_str())
    {
        return counted_diff(diff);
    }
    (None, None)
}

fn counted_diff(text: &str) -> (Option<u32>, Option<u32>) {
    if text.is_empty() {
        return (None, None);
    }
    let (additions, deletions) = diff_counts(text);
    (Some(additions), Some(deletions))
}

fn diff_counts(text: &str) -> (u32, u32) {
    let mut additions = 0u32;
    let mut deletions = 0u32;
    for line in text.lines() {
        if line.starts_with("+++") || line.starts_with("---") || line.starts_with("***") {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    (additions, deletions)
}

fn line_count(text: &str) -> u32 {
    if text.is_empty() {
        0
    } else {
        text.lines().count() as u32
    }
}

fn files_from_apply_patch(text: &str) -> Vec<TurnItem> {
    let mut out = Vec::new();
    let mut path = String::new();
    let mut body = String::new();
    for line in text.lines() {
        if let Some(next) = patch_file_header(line) {
            if !path.is_empty() {
                push_patch_file(&path, &body, &mut out);
            }
            path = next;
            body.clear();
            continue;
        }
        if !path.is_empty() {
            body.push_str(line);
            body.push('\n');
        }
    }
    if !path.is_empty() {
        push_patch_file(&path, &body, &mut out);
    }
    out
}

fn patch_file_header(line: &str) -> Option<String> {
    for prefix in ["*** Update File:", "*** Add File:", "*** Delete File:"] {
        if let Some(rest) = line.trim().strip_prefix(prefix) {
            let path = rest.trim();
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

fn push_patch_file(path: &str, body: &str, out: &mut Vec<TurnItem>) {
    if path.is_empty() {
        return;
    }
    let (additions, deletions) = diff_counts(body);
    let (additions, deletions) = if additions == 0 && deletions == 0 {
        (None, None)
    } else {
        (Some(additions), Some(deletions))
    };
    out.push(TurnItem::FileChange {
        path: PathBuf::from(path),
        additions,
        deletions,
    });
}

fn claude_subagent_parent<'a>(path: &'a Path, runtime: &str) -> Option<&'a str> {
    if runtime != "claude" || !path.file_stem()?.to_str()?.starts_with("agent-") {
        return None;
    }
    let dir = path.parent().filter(|p| p.ends_with("subagents"))?;
    dir.parent()?.file_name()?.to_str()
}

pub(crate) fn claude_subagent_meta(path: &Path) -> Option<Value> {
    let bytes = fs::read(path.with_extension("meta.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn parse_jsonl(path: &Path, runtime: &str, modified: u128, now: u128, full: bool) -> Option<Agent> {
    let mode = if full { JsonlMode::Detail } else { JsonlMode::List };
    parse_jsonl_mode(path, runtime, modified, now, mode)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonlMode {
    List,
    Detail,
    TerminalList,
    TerminalDetail,
}

fn parse_jsonl_mode(path: &Path, runtime: &str, modified: u128, now: u128, mode: JsonlMode) -> Option<Agent> {
    let full = mode == JsonlMode::Detail;
    let terminal_list = mode == JsonlMode::TerminalList;
    let terminal_detail = mode == JsonlMode::TerminalDetail;
    let claude_parent = claude_subagent_parent(path, runtime);
    let mut child_failed = false;
    let mut cwd = String::new();
    let mut terminal_first_cwd: Option<String> = None;
    let mut terminal_first_entrypoint_seen = false;
    let mut title: Option<String> = None;
    let mut claude_title = crate::provider_titles::ClaudeTitle::default();
    let mut model = String::new();
    let mut last_text = String::new();
    let mut first_human = String::new();
    let mut recorded_branch = None;
    let mut last_role = String::new();
    let mut waiting = false;
    let mut first_ts = u64::MAX;
    let mut last_ts = modified as u64;
    let mut have_total = false;
    let mut token_stats = TokenUse::default();
    let mut logs: Vec<LogLine> = Vec::new();
    let mut turns: Vec<Turn> = Vec::new();
    let mut session_id = String::new();
    let mut beats: Vec<u64> = Vec::new();
    let mut pending_reason = String::new();
    use crate::session::ThreadGoal;
    let mut goal = String::new();
    let mut thread_goal = None;
    let mut permit: Option<Permit> = None;
    let mut parent_id = String::new();
    let mut agent_kind = String::new();
    let mut saw = false;
    let mut head_uuid = String::new();
    let mut tail_uuid = String::new();
    let from_tail = Cell::new(false);
    let terminal_excluded = Cell::new(false);
    let mut codex_build = CodexBuild::default();
    let mut codex_end_in_tail = None;
    let mut claude_build = ClaudeBuild::default();
    let mut grok_build = GrokBuild::default();

    let mut feed = |line: &str| {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if !terminal_detail && line.len() > 120_000
            && !(full && runtime == "codex" && line.contains("custom_tool_call_output") && line.contains("data:image/"))
            && !line.contains("user_message")
            && !line.contains("thread_goal")
            && !line.contains("\"role\":\"user\"")
            && !line.contains("/goal")
            && !line.contains("reason")
            && !line.contains("thinking")
            && !line.contains("summary_text")
            && !line.contains("\"model\"")
            && !line.contains("token_count")
            && !line.contains("total_token_usage")
            && !line.contains("exec_command")
            && !line.contains("patch_apply")
            && !line.contains("function_call")
            && !line.contains("apply_patch")
            && !line.contains("update_plan")
        {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            if model.is_empty() {
                if let Some(m) = sniff_model(line) {
                    model = m;
                }
            }
            return;
        };
        saw = true;
        if let Some(u) = v
            .get("uuid")
            .or(v.get("leafUuid"))
            .and_then(|x| x.as_str())
        {
            tail_uuid = u.to_string();
        }
        if head_uuid.is_empty() {
            if let Some(u) = v
                .get("leafUuid")
                .or(v.get("parentUuid"))
                .and_then(|x| x.as_str())
            {
                head_uuid = u.to_string();
            }
        }
        if let Some(t) = parse_time(v.get("timestamp")) {
            if t < first_ts {
                first_ts = t;
            }
            last_ts = t;
            if beats.len() < 80 {
                beats.push(t);
            }
        }
        if let Some(c) = v.get("cwd").and_then(|x| x.as_str()) {
            if terminal_list || terminal_detail {
                if terminal_first_cwd.is_none() {
                    terminal_first_cwd = Some(c.to_string());
                    cwd = c.to_string();
                }
            } else {
                cwd = c.to_string();
            }
        }
        if let Some(branch) = v.get("gitBranch").or_else(|| v.pointer("/payload/git/branch"))
            .and_then(Value::as_str)
            .filter(|branch| !branch.is_empty() && *branch != "HEAD")
        {
            recorded_branch = Some(branch.to_owned());
        }
        if runtime == "claude" && (terminal_list || terminal_detail) {
            if !terminal_first_entrypoint_seen {
                if let Some(entrypoint) = v.get("entrypoint").and_then(Value::as_str) {
                    terminal_first_entrypoint_seen = true;
                    claude_build.trace.non_interactive = matches!(entrypoint, "print" | "sdk-cli");
                }
            }
        } else if runtime == "claude" && matches!(v.get("entrypoint").and_then(Value::as_str), Some("print" | "sdk-cli")) {
            claude_build.trace.non_interactive = true;
        }
        if v.get("type").and_then(|x| x.as_str()) == Some("session_meta") {
            if let Some(c) = v.pointer("/payload/cwd").and_then(|x| x.as_str()) {
                if terminal_list || terminal_detail {
                    if terminal_first_cwd.is_none() {
                        terminal_first_cwd = Some(c.to_string());
                        cwd = c.to_string();
                    }
                } else {
                    cwd = c.to_string();
                }
            }
            if let Some(id) = v
                .pointer("/payload/id")
                .or(v.pointer("/payload/session_id"))
                .or(v.pointer("/payload/thread_id"))
                .and_then(|x| x.as_str())
            {
                session_id = id.to_string();
            }
            if title.is_none() {
                for key in [
                    "/payload/title",
                    "/payload/name",
                    "/payload/thread_title",
                    "/payload/thread_name",
                    "/payload/threadName",
                    "/payload/custom_title",
                ] {
                    if let Some(t) = v.pointer(key).and_then(|x| x.as_str()).map(str::trim).filter(|s| usable_name(s) && !looks_like_nudge(s) && !looks_like_identity(s)) {
                        title = Some(t.to_string());
                        break;
                    }
                }
            }
            if runtime == "codex" {
                codex_build.trace.non_interactive |= v.pointer("/payload/source").and_then(Value::as_str) == Some("exec")
                    || v.pointer("/payload/originator").and_then(Value::as_str) == Some("codex_exec");
                codex_build.trace.agent_role = v.pointer("/payload/agent_role")
                    .or_else(|| v.pointer("/payload/source/subagent/thread_spawn/agent_role"))
                    .and_then(Value::as_str)
                    .filter(|role| !role.is_empty())
                    .map(str::to_owned);
                if let Some(parent) = v.pointer("/payload/source/subagent/thread_spawn/parent_thread_id")
                    .and_then(Value::as_str)
                    .filter(|parent| !parent.is_empty() && *parent != session_id)
                {
                    parent_id = parent.to_owned();
                    agent_kind = "サブ".into();
                }
            }
            if let Some(s) = v
                .pointer("/payload/parent_thread_id")
                .or(v.pointer("/payload/parentSessionId"))
                .or(v.pointer("/payload/parent_session_id"))
                .or(v.pointer("/payload/parent_id"))
                .and_then(|x| x.as_str())
            {
                if parent_id.is_empty() && !s.is_empty() && s != session_id {
                    parent_id = s.to_string();
                }
            }
            if let Some(src) = v
                .pointer("/payload/source")
                .or(v.pointer("/payload/originator"))
                .and_then(|x| x.as_str())
            {
                if looks_like_sub_kind(src) && agent_kind.is_empty() {
                    agent_kind = "サブ".into();
                }
            }
            if v.pointer("/payload/subagent")
                .or(v.pointer("/payload/is_subagent"))
                .or(v.pointer("/payload/is_sub_agent"))
                .and_then(|x| x.as_bool())
                == Some(true)
                && agent_kind.is_empty()
            {
                agent_kind = "サブ".into();
            }
        }
        if (terminal_list || terminal_detail)
            && (claude_build.trace.non_interactive || codex_build.trace.non_interactive)
        {
            terminal_excluded.set(true);
            return;
        }
        if session_id.is_empty() {
            if let Some(id) = v
                .get("sessionId")
                .or(v.get("session_id"))
                .and_then(|x| x.as_str())
            {
                session_id = id.to_string();
            }
        }
        if runtime == "claude" {
            claude_title.observe(&v);
        }
        if runtime != "claude" && v.get("type").and_then(|x| x.as_str()) == Some("summary") {
            if let Some(t) = v
                .get("summary")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| usable_name(s) && !looks_like_nudge(s) && !looks_like_identity(s))
            {
                title = Some(t.to_string());
            }
        }
        if let Some(m) = json_model(&v) {
            model = m;
        }
        match pull_tokens(&v) {
            Some(Tok::Total(t)) => {
                have_total = true;
                if t.weight() >= token_stats.weight() {
                    token_stats = t;
                }
            }
            Some(Tok::Delta(t)) if !have_total => token_stats.add(&t),
            _ => {}
        }
        match extract_thread_goal(&v) {
            Some(updated) => {
                goal = updated.as_ref().map_or_else(String::new, goal_display_name);
                thread_goal = updated;
            }
            None => {
                if let Some(g) = extract_goal(&v) {
                    goal = g;
                }
            }
        }
        if let Some(p) = extract_permit(&v) {
            permit = Some(p);
        } else if clears_permit(&v) {
            permit = None;
        }
        if let Some(s) = v
            .get("parentSessionId")
            .or(v.get("parent_session_id"))
            .and_then(|x| x.as_str())
        {
            if parent_id.is_empty() && !s.is_empty() && s != session_id {
                parent_id = s.to_string();
            }
        }
        if let Some(s) = v
            .get("agentType")
            .or(v.get("agent_type"))
            .or(v.pointer("/payload/agent_type"))
            .or(v.pointer("/payload/agentType"))
            .and_then(|x| x.as_str())
        {
            if agent_kind.is_empty() && looks_like_sub_kind(s) {
                agent_kind = s.to_string();
            }
        }
        if v.get("isSidechain").and_then(|x| x.as_bool()) == Some(true) && agent_kind.is_empty() {
            agent_kind = "サブ".into();
        }
        let inner = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
        if inner.contains("sub_agent") && agent_kind.is_empty() {
            agent_kind = "サブ".into();
        }
        if runtime == "codex" {
            if v.get("type").and_then(Value::as_str) == Some("event_msg") {
                match inner {
                    "task_started" => codex_end_in_tail = None,
                    "task_complete" | "turn_aborted" | "interrupted" => {
                        codex_end_in_tail = Some(from_tail.get());
                    }
                    _ => {}
                }
            }
            if full {
                codex_build.note(&v, last_ts);
            }
        }
        if full && runtime == "claude" {
            claude_build.note_bash(&v, last_ts);
        }
        if runtime == "claude"
            && (v["attachment"]["type"] == "hook_additional_context"
                || matches!(v["subtype"].as_str(), Some("hook_started" | "hook_progress" | "hook_response")))
        {
            if full {
                claude_build.note_hook_context(&v, last_ts);
            }
            return;
        }
        if full && runtime == "grok" {
            grok_build.note(&v, last_ts);
        }
        let got = extract_msg(&v, runtime == "claude");
        if let Some(names) = got.tool_names.as_ref().filter(|names| !names.is_empty()) {
            if full {
                claude_build.touch(last_ts);
                for name in names {
                    logs.push(LogLine {
                        id: format!("{}:{}:{}", last_ts, hash(name), logs.len()),
                        at: last_ts,
                        stream: "tool".into(),
                        text: name.clone(),
                        role: "tool".into(),
                    });
                }
            }
        }
        let mut role = message_role(&v).or(got.role);
        if claude_parent.is_some() {
            if claude_error(&v, &got.text).is_some() {
                child_failed = true;
            } else if matches!(role, Some("user" | "assistant")) && !got.text.is_empty() {
                child_failed = false;
            }
        }
        if role.is_none() && !got.reasoning.is_empty() && got.text.is_empty() {
            role = Some("reasoning");
        }
        if got.text.is_empty() && got.reasoning.is_empty() && got.images.is_empty() {
            if full && runtime == "claude" {
                claude_build.note_error(&v, "", last_ts);
            }
            return;
        }
        let injected = runtime == "claude" && role == Some("user") && injected_user_turn(&got.text).is_some();
        let mut text = if injected {
            got.text.trim().to_owned()
        } else if role == Some("user") {
            strip_wrapper(&got.text)
        } else {
            human_text(&got.text)
        };
        let codex = runtime == "codex";
        if role == Some("user") && (!codex || text.trim().starts_with("/goal")) {
            match parse_goal_cmd(&text, codex) {
                Some(GoalCmd::Set(s)) => match thread_goal.as_ref() {
                    Some(current) if codex && current.objective == s => goal = goal_display_name(current),
                    _ => {
                        if codex {
                            thread_goal = Some(ThreadGoal::active(s.clone()));
                        }
                        goal = s;
                    }
                },
                Some(GoalCmd::Clear) => {
                    thread_goal = None;
                    goal.clear();
                }
                Some(GoalCmd::Status(status)) => {
                    if let Some(current) = thread_goal.as_mut() {
                        current.status = status;
                        goal = goal_display_name(current);
                    } else if !goal.is_empty() {
                        let mut current = ThreadGoal::active(goal.clone());
                        current.status = status;
                        goal = goal_display_name(&current);
                        thread_goal = Some(current);
                    }
                }
                None => {}
            }
        }
        if text.is_empty() && got.reasoning.is_empty() && got.images.is_empty() {
            if full && runtime == "claude" {
                claude_build.note_error(&v, &text, last_ts);
            }
            return;
        }
        if !injected && (looks_like_identity(&text) || looks_like_identity(&got.text)) {
            return;
        }
        if !injected && first_human.is_empty() && !text.is_empty() && role == Some("user") && (!from_tail.get() || terminal_list) && !looks_like_nudge(&text) {
            first_human = if terminal_list { clip_body(&text, 240) } else { text.clone() };
        }
        if !injected && !text.is_empty() && role != Some("tool") {
            last_text = if terminal_list { clip_body(&text, 240) } else { text.clone() };
        }
        let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        last_role = typ.to_string();
        waiting = role == Some("assistant") && (text.trim_end().ends_with('?') || text.contains("確認して"));
        if terminal_detail {
            if matches!(role, Some("user" | "assistant")) && !text.is_empty() {
                push_terminal_message(&mut turns, role.unwrap(), text, last_ts);
            }
            return;
        }
        if !full {
            return;
        }
        if role == Some("reasoning")
            || (role == Some("assistant") && text.is_empty() && !got.reasoning.is_empty() && got.images.is_empty())
        {
            if runtime == "claude" {
                claude_build.touch(last_ts);
            }
            let chunk = if got.reasoning.is_empty() { &text } else { &got.reasoning };
            if !chunk.is_empty() {
                if let Some(prev) = turns.last_mut() {
                    if prev.role == "assistant" {
                        if !prev.reasoning.is_empty() {
                            prev.reasoning.push('\n');
                        }
                        prev.reasoning.push_str(&clip_reason(chunk, 8000));
                        logs.push(LogLine {
                            id: format!("{}:r:{}:{}", last_ts, hash(chunk), logs.len()),
                            at: last_ts,
                            stream: "system".into(),
                            text: clip_reason(chunk, 8000),
                            role: "reasoning".into(),
                        });
                        return;
                    }
                }
                if !pending_reason.is_empty() {
                    pending_reason.push('\n');
                }
                pending_reason.push_str(chunk);
                logs.push(LogLine {
                    id: format!("{}:r:{}:{}", last_ts, hash(chunk), logs.len()),
                    at: last_ts,
                    stream: "system".into(),
                    text: clip_reason(chunk, 8000),
                    role: "reasoning".into(),
                });
            }
            return;
        }
        let mut reason = got.reasoning;
        if !pending_reason.is_empty() {
            if reason.is_empty() {
                reason = std::mem::take(&mut pending_reason);
            } else {
                reason = format!("{}\n{reason}", std::mem::take(&mut pending_reason));
            }
        }
        if role == Some("user") {
            pending_reason.clear();
        }
        let role_s = role.unwrap_or("");
        if text.is_empty() && !got.images.is_empty() {
            text = "画像".to_string();
        }
        logs.push(LogLine {
            id: format!("{}:{}:{}", last_ts, hash(&text), logs.len()),
            at: last_ts,
            stream: if typ.contains("tool") || role_s == "tool" { "tool".into() } else { "stdout".into() },
            text: clip(&text, 800),
            role: role_s.into(),
        });
        if role_s != "user" && role_s != "assistant" {
            if runtime == "claude" {
                claude_build.touch(last_ts);
            }
            return;
        }
        // ツールのみ・空パーツのメッセージは空バブルになるので出さない。
        // reasoning だけの turn は「考え中」ブロックとして描画されるので残す
        if text.is_empty() && reason.is_empty() {
            if runtime == "claude" {
                claude_build.note_error(&v, &text, last_ts);
            }
            return;
        }
        if let Some(prev) = turns.last_mut() {
            if prev.role == role_s {
                let old = prev.text.clone();
                let new = clip_body(&text, 4000);
                if old == new {
                    if !reason.is_empty() && prev.reasoning.is_empty() {
                        prev.reasoning = clip_reason(&reason, 8000);
                    }
                    if runtime == "claude" {
                        claude_build.observe(role_s, &text, &v, last_ts, false);
                    }
                    return;
                }
                if role_s == "assistant" && (old.is_empty() || new.starts_with(&old) || old.starts_with(&new)) {
                    if new.len() >= old.len() {
                        prev.text = new;
                        prev.at = last_ts;
                    }
                    if !reason.is_empty() {
                        prev.reasoning = clip_reason(&reason, 8000);
                    }
                    if runtime == "claude" {
                        claude_build.observe(role_s, &text, &v, last_ts, false);
                    }
                    return;
                }
            }
        }
        if runtime == "claude" {
            claude_build.observe(role_s, &text, &v, last_ts, true);
        }
        turns.push(Turn {
            id: format!("t-{}:{}:{}", last_ts, hash(&text), turns.len()),
            at: last_ts,
            role: role_s.into(),
            text: clip_body(&text, 4000),
            reasoning: clip_reason(&reason, 8000),
            images: got.images,
        });
    };

    let mut has_gap = false;
    if full || terminal_detail {
        let file = fs::File::open(path).ok()?;
        let reader = BufReader::with_capacity(128 * 1024, file);
        for line in reader.lines() {
            if let Ok(line) = line {
                feed(&line);
                if terminal_excluded.get() {
                    return None;
                }
            }
        }
    } else {
        let (head, tail, gap) = if terminal_list {
            read_terminal_edges(path)?
        } else {
            read_prefix_and_tail(path, 48, 96 * 1024, LIST_TAIL)?
        };
        has_gap = gap;
        from_tail.set(false);
        for line in head.lines() {
            feed(line);
            if terminal_excluded.get() {
                return None;
            }
        }
        if !tail.is_empty() {
            from_tail.set(gap);
            for line in tail.lines() {
                feed(line);
                if terminal_excluded.get() {
                    return None;
                }
            }
        }
    }
    if terminal_list && first_human.is_empty() && (!has_gap || session_id.is_empty()) {
        return None;
    }
    if !terminal_list && runtime == "codex" && has_gap && title.is_none() && first_human.is_empty() {
        // 大きい開発者メッセージが続くと、先頭の読み取り範囲に依頼が入らない。
        let reader = BufReader::new(fs::File::open(path).ok()?);
        first_human = reader.lines().take(128).map_while(Result::ok).find_map(|line| {
            if !line.contains("\"user\"") && !line.contains("user_message") {
                return None;
            }
            let event = serde_json::from_str::<Value>(&line).ok()?;
            if message_role(&event) != Some("user") {
                return None;
            }
            let raw = extract_msg(&event, false).text;
            let text = strip_wrapper(&raw);
            (usable_name(&text) && !looks_like_identity(&raw) && !looks_like_nudge(&text)).then_some(text)
        }).unwrap_or_default();
    }
    codex_build.flush();
    if !saw {
        return None;
    }
    if !terminal_list && !terminal_detail && token_stats.weight() == 0 && runtime == "codex" {
        token_stats = harvest_codex_tokens(path);
    }
    token_stats.fill();
    if model.is_empty() && runtime == "codex" {
        model = codex_config_model(path);
    }
    if full {
        if logs.len() > 200 {
            logs.drain(0..logs.len() - 200);
        }
        if turns.len() > 500 {
            turns.drain(0..turns.len() - 500);
        }
    }
    if cwd.is_empty() {
        cwd = infer_cwd(path);
    }
    let mut finished = false;
    if runtime == "claude" {
        title = claude_title.title().map(str::to_owned).or(title);
    } else if runtime == "codex" {
        title = crate::provider_titles::codex_index_dir(path)
            .and_then(|dir| crate::provider_titles::codex_title(dir, &session_id))
            .or(title);
    }
    let name = if let Some(parent) = claude_parent {
        parent_id = parent.to_owned();
        // Claude writes the parent's sessionId into every sidechain row.
        session_id = path.file_stem()?.to_str()?.to_owned();
        agent_kind = "サブ".into();
        let meta = claude_subagent_meta(path);
        claude_build.trace.agent_type = meta.as_ref()
            .and_then(|value| value.get("agentType"))
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .map(str::to_owned);
        finished = meta.as_ref().and_then(|v| v.get("finished")).and_then(Value::as_bool) == Some(true);
        if let Some(m) = meta.as_ref().and_then(|v| v.get("model")).and_then(Value::as_str) {
            model = m.to_owned();
        }
        meta.as_ref()
            .and_then(|v| v.get("description"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| usable_name(s))
            .map(str::to_owned)
            .or_else(|| usable_name(&first_human).then(|| clip(&first_human, 45)))
            .unwrap_or_else(|| "サブ".into())
    } else {
        if spawned_sub(&agent_kind, &model, runtime) && agent_kind.is_empty() {
            agent_kind = "サブ".into();
        } else if !spawned_sub(&agent_kind, &model, runtime) {
            parent_id.clear();
            agent_kind.clear();
        }
        display_name(title.clone(), &goal, &first_human, &cwd, path)
    };
    let slug = basename(&cwd)
        .filter(|b| usable_name(b) && !looks_like_year(b))
        .unwrap_or_else(|| name.clone());
    let beat = last_ts.max(modified as u64);
    let age = now.saturating_sub(beat as u128);
    if finished {
        permit = None;
    }
    let pending = permit.as_ref().map(|p| !p.kind.is_empty()).unwrap_or(false);
    let codex_ended = codex_end_in_tail.is_some_and(|in_tail| in_tail || !has_gap);
    let status = if child_failed {
        "error"
    } else if finished {
        "idle"
    } else if pending {
        "waiting"
    } else if runtime == "codex" {
        if !codex_ended && age < RUNNING_MS { "running" } else { "idle" }
    } else if age < RUNNING_MS {
        if waiting { "waiting" } else { "running" }
    } else if (waiting || last_role == "user") && age < WAITING_MS {
        "waiting"
    } else {
        "idle"
    };
    let mut hb = heartbeat_from(&beats, now);
    pulse_heartbeat(&mut hb, beat, now);
    let task = if pending {
        format!("要対応 · {}", clip(&permit.as_ref().map(|p| p.title.as_str()).unwrap_or(""), 60))
    } else if last_text.trim().is_empty() {
        if status == "running" {
            "動作中".into()
        } else {
            "—".into()
        }
    } else {
        clip(&last_text, 80)
    };
    let last_event = if terminal_list {
        last_text
    } else if pending {
        permit
            .as_ref()
            .map(|p| {
                if p.detail.is_empty() {
                    p.title.clone()
                } else {
                    clip(&p.detail, 100)
                }
            })
            .unwrap_or_else(|| task.clone())
    } else if last_text.trim().is_empty() {
        task.clone()
    } else {
        clip(&last_text, 100)
    };
    let mut agent = Agent {
        id: format!("{runtime}:{}", hash(&path.to_string_lossy())),
        slug,
        name,
        title_from_provider: title.is_some(),
        status: status.into(),
        runtime: runtime.into(),
        model,
        provider: String::new(),
        task: task.clone(),
        last_event,
        started_at: if first_ts == u64::MAX { modified as u64 } else { first_ts },
        last_beat_at: beat,
        tokens_in: token_stats.input,
        tokens_out: token_stats.output + token_stats.reason,
        token_stats,
        files: vec![],
        logs,
        heartbeat: hb,
        waiting_notified: status == "waiting",
        session_id: if session_id.is_empty() {
            grok_session_id(path)
        } else {
            session_id
        },
        cwd,
        path: path.to_string_lossy().into(),
        turns,
        goal,
        thread_goal,
        permit: permit.unwrap_or_default(),
        parent_id,
        agent_kind,
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
        continues: String::new(),
        chain: vec![],
        head_uuid,
        tail_uuid,
        first_text: first_human,
        recorded_branch,
        codex: codex_build.trace,
        claude: claude_build.trace,
        grok: grok_build.trace,
        opencode: OpenCodeTrace::default(),
    };
    apply_grok_sidecars(path, &mut agent, full);
    if looks_like_identity(&agent.name) {
        agent.name = basename(&agent.cwd).filter(|b| usable_name(b)).unwrap_or_else(|| "無題".into());
    }
    Some(agent)
}

fn extract_msg(v: &Value, separate_tool_names: bool) -> Extracted {
    let mut out = Extracted {
        tool_names: separate_tool_names.then(Vec::new),
        ..Extracted::default()
    };
    if let Some(u) = v.pointer("/params/update").or(v.get("update")) {
        if let Some(s) = u
            .pointer("/content/text")
            .or(u.get("text"))
            .or(u.pointer("/content/content"))
            .and_then(|x| x.as_str())
        {
            push_text(&mut out.text, s);
        }
    }
    for c in [
        v.pointer("/message/content"),
        v.pointer("/payload/content"),
        v.get("content"),
        v.pointer("/payload/message"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(s) = c.as_str() {
            push_text(&mut out.text, s);
        }
        if let Some(arr) = c.as_array() {
            walk_blocks(arr, &mut out);
        }
        if let Some(obj) = c.as_object() {
            if let Some(s) = obj.get("text").and_then(|x| x.as_str()) {
                push_text(&mut out.text, s);
            }
            if let Some(arr) = obj.get("content").and_then(|x| x.as_array()) {
                walk_blocks(arr, &mut out);
            }
        }
    }
    for key in [
        "/payload/message",
        "/payload/text",
        "/payload/input_text",
        "/text",
        "/message/text",
    ] {
        if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
            push_text(&mut out.text, s);
        }
    }
    let ptyp = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
    let ityp = v
        .pointer("/item/type")
        .or(v.pointer("/payload/item/type"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    for key in [
        "/payload/reasoning",
        "/reasoning",
        "/thinking",
        "/message/reasoning",
        "/reasoning_content",
        "/payload/reasoning_content",
        "/payload/item/reasoning",
    ] {
        if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
            push_text(&mut out.reasoning, s);
        }
    }
    if ptyp.contains("reason") || ptyp == "thinking" || ityp.contains("reason") || ityp == "thinking" {
        for key in ["/payload/text", "/payload/message", "/payload/delta", "/delta", "/item/text", "/item/thinking"] {
            if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
                push_text(&mut out.reasoning, s);
            }
        }
    }
    for sum in [
        v.pointer("/payload/summary"),
        v.pointer("/item/summary"),
        v.pointer("/payload/item/summary"),
        v.get("summary"),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(arr) = sum.as_array() {
            walk_blocks(arr, &mut out);
        }
        // turn_context の summary は「要約の設定」（"none" など）で、考えた内容ではない。
        if let Some(s) = sum.as_str().filter(|_| v.get("type").and_then(|x| x.as_str()) != Some("turn_context")) {
            push_text(&mut out.reasoning, s);
        }
    }
    if let Some(item) = v.get("item").or(v.pointer("/payload/item")) {
        let ityp = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if ityp.contains("reason") || ityp == "thinking" {
            out.role = Some("reasoning");
            if let Some(s) = item
                .get("text")
                .or(item.get("thinking"))
                .or(item.get("content"))
                .and_then(|x| x.as_str())
            {
                push_text(&mut out.reasoning, s);
            }
            if let Some(arr) = item.get("summary").or(item.get("content")).and_then(|x| x.as_array()) {
                walk_blocks(arr, &mut out);
            }
        } else {
            if let Some(s) = item
                .get("text")
                .or(item.get("message"))
                .or(item.get("content"))
                .and_then(|x| x.as_str())
            {
                push_text(&mut out.text, s);
            }
            if let Some(arr) = item.get("content").and_then(|x| x.as_array()) {
                walk_blocks(arr, &mut out);
            }
        }
    }
    if let Some(arr) = v.pointer("/payload/images").or(v.get("images")).and_then(|x| x.as_array()) {
        for b in arr {
            collect_image(b, &mut out.images);
        }
    }
    if let Some(arr) = v.pointer("/payload/input").and_then(|x| x.as_array()) {
        walk_blocks(arr, &mut out);
    }
    if let Some(arr) = v.pointer("/payload/local_images").and_then(|x| x.as_array()) {
        for b in arr {
            if let Some(s) = b.as_str() {
                out.images.push(s.to_string());
            } else {
                collect_image(b, &mut out.images);
            }
        }
    }
    out
}

#[derive(Default)]
struct Extracted {
    text: String,
    reasoning: String,
    images: Vec<String>,
    role: Option<&'static str>,
    tool_names: Option<Vec<String>>,
}

fn walk_blocks(arr: &[Value], out: &mut Extracted) {
    for b in arr {
        let typ = b.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if typ == "tool_result" {
            out.role = Some("tool");
        }
        if typ == "tool_use" || typ == "function_call" {
            out.role = Some("tool");
            if let Some(n) = b.get("name").and_then(|x| x.as_str()) {
                if let Some(names) = out.tool_names.as_mut() {
                    names.push(n.to_owned());
                } else {
                    push_text(&mut out.text, n);
                }
            }
        }
        if typ == "thinking"
            || typ == "reasoning"
            || typ == "reasoning_text"
            || typ == "summary_text"
            || typ == "redacted_thinking"
        {
            if typ == "redacted_thinking" {
                push_text(&mut out.reasoning, "伏せられている");
            }
            if let Some(t) = b
                .get("thinking")
                .or(b.get("text"))
                .or(b.get("content"))
                .and_then(|x| x.as_str())
            {
                push_text(&mut out.reasoning, t);
            } else if let Some(arr) = b
                .get("thinking")
                .or(b.get("content"))
                .or(b.get("summary"))
                .and_then(|x| x.as_array())
            {
                walk_blocks(arr, out);
            }
            continue;
        }
        if let Some(t) = b
            .get("text")
            .or(b.get("input_text"))
            .or(b.get("output_text"))
            .and_then(|x| x.as_str())
        {
            push_text(&mut out.text, t);
        }
        collect_image(b, &mut out.images);
    }
}

fn collect_image(b: &Value, images: &mut Vec<String>) {
    if images.len() >= 8 {
        return;
    }
    if let Some(s) = b.get("image_url").and_then(|x| x.as_str()) {
        images.push(s.to_string());
        return;
    }
    if let Some(s) = b.pointer("/image_url/url").and_then(|x| x.as_str()) {
        images.push(s.to_string());
        return;
    }
    if let Some(src) = b.get("source") {
        if let Some(url) = src.get("url").or(src.get("path")).and_then(|x| x.as_str()) {
            images.push(url.to_string());
            return;
        }
        if let Some(data) = src.get("data").and_then(|x| x.as_str()) {
            if data.len() < 1_500_000 {
                let media = src.get("media_type").and_then(|x| x.as_str()).unwrap_or("image/png");
                images.push(format!("data:{media};base64,{data}"));
            }
            return;
        }
    }
    if let Some(s) = b.get("url").or(b.get("path")).or(b.get("file")).and_then(|x| x.as_str()) {
        let l = s.to_ascii_lowercase();
        if l.starts_with("data:image")
            || l.starts_with("file:")
            || l.starts_with('/')
            || l.ends_with(".png")
            || l.ends_with(".jpg")
            || l.ends_with(".jpeg")
            || l.ends_with(".webp")
            || l.ends_with(".gif")
        {
            images.push(s.to_string());
        }
    }
}

fn push_text(dst: &mut String, s: &str) {
    let s = s.trim();
    if s.is_empty() {
        return;
    }
    if dst == s || dst.ends_with(s) {
        return;
    }
    if s.starts_with(dst.as_str()) && !dst.is_empty() {
        dst.clear();
        dst.push_str(s);
        return;
    }
    if !dst.is_empty() {
        dst.push('\n');
    }
    dst.push_str(s);
}

/// Claude が発話に混ぜる、ログで識別できる通知。
pub fn injected_user_turn(text: &str) -> Option<&'static str> {
    let text = text.trim_start();
    if text.starts_with("<task-notification>") {
        let status = text.split_once("<status>").and_then(|(_, rest)| rest.split_once("</status>"))
            .map(|(status, _)| status.trim());
        return Some(match status {
            Some("completed") => "バックグラウンドの作業が完了",
            Some("failed") => "バックグラウンドの作業が失敗",
            Some("stopped") => "バックグラウンドの作業を停止",
            _ => "バックグラウンドの通知",
        });
    }
    if text.starts_with("<local-command-") || text.starts_with("<command-name>") {
        return Some("ローカルコマンド");
    }
    if (text.starts_with("<system-reminder>") || text.starts_with("<system_reminder>"))
        && strip_wrapper(text).is_empty()
    {
        return Some("システムからの通知");
    }
    None
}

pub fn decode_message_entities(text: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let mut rest = text;
    let mut decoded = String::new();
    while let Some(amp) = rest.find('&') {
        let after = &rest[amp + 1..];
        let entity = after.as_bytes().iter().take(13).position(|byte| *byte == b';').and_then(|end| {
            let name = &after[..end];
            let character = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ => name.strip_prefix('#').and_then(|number| {
                    if let Some(hex) = number.strip_prefix(['x', 'X']) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        number.parse().ok()
                    }
                }).filter(|number| *number != 0).and_then(char::from_u32),
            }?;
            Some((end + 1, character))
        });
        if let Some((len, character)) = entity {
            decoded.push_str(&rest[..amp]);
            decoded.push(character);
            rest = &after[len..];
        } else {
            decoded.push_str(&rest[..=amp]);
            rest = after;
        }
    }
    if rest.len() == text.len() {
        Cow::Borrowed(text)
    } else {
        decoded.push_str(rest);
        Cow::Owned(decoded)
    }
}

fn strip_wrapper(raw: &str) -> String {
    let mut t = raw.trim().to_string();
    for (open, close) in [
        ("<environment_context>", "</environment_context>"),
        ("<hisyocode_project>", "</hisyocode_project>"),
        ("<hisyocode_plan_mode>", "</hisyocode_plan_mode>"),
        ("<hisyocode_handoff>", "</hisyocode_handoff>"),
        ("<skills_instructions>", "</skills_instructions>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<permissions_instructions>", "</permissions_instructions>"),
        ("<system-reminder>", "</system-reminder>"),
        ("<system_reminder>", "</system_reminder>"),
        ("<recommended_plugins>", "</recommended_plugins>"),
        ("<developer_instructions>", "</developer_instructions>"),
        ("<user_instructions>", "</user_instructions>"),
        ("<agent_skills>", "</agent_skills>"),
        ("<available_skills>", "</available_skills>"),
        ("<role-instructions>", "</role-instructions>"),
        ("<role_instructions>", "</role_instructions>"),
    ] {
        loop {
            let Some(a) = t.find(open) else { break };
            if let Some(b) = t[a..].find(close) {
                t.replace_range(a..a + b + close.len(), " ");
            } else {
                t.replace_range(a.., "");
                break;
            }
        }
    }
    t = t.trim().to_string();
    // <task>…</task> は中身がユーザー文なのでタグだけ消す（閉じ忘れ・前後の引用符でも効く）
    t = t.replace("<task>", " ").replace("</task>", " ");
    t = t.trim().to_string();
    if let (Some(a), Some(b)) = (t.find("<user_query>"), t.find("</user_query>")) {
        let inner_start = a + "<user_query>".len();
        if inner_start <= b {
            t = t[inner_start..b].trim().to_string();
        }
    }
    t.lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

enum GoalCmd {
    Set(String),
    Clear,
    Status(crate::session::GoalStatus),
}

fn parse_goal_cmd(text: &str, codex: bool) -> Option<GoalCmd> {
    let t = text.trim();
    let rest = t.strip_prefix("/goal").filter(|rest| rest.starts_with(char::is_whitespace))
        .or_else(|| t.strip_prefix("goal ")).map(str::trim)?;
    if rest.is_empty() {
        return None;
    }
    let low = rest.to_ascii_lowercase();
    match low.as_str() {
        "pause" if codex => return Some(GoalCmd::Status(crate::session::GoalStatus::Paused)),
        "pause" => return Some(GoalCmd::Clear),
        "resume" if codex => return Some(GoalCmd::Status(crate::session::GoalStatus::Active)),
        _ => {}
    }
    if matches!(low.as_str(), "clear" | "stop" | "off" | "reset" | "none" | "cancel") {
        return Some(GoalCmd::Clear);
    }
    if let Some(s) = rest.strip_prefix("edit ") {
        let s = s.trim();
        if !s.is_empty() {
            return Some(GoalCmd::Set(s.to_string()));
        }
    }
    Some(GoalCmd::Set(rest.to_string()))
}

fn extract_permit(v: &Value) -> Option<Permit> {
    let inner = v
        .pointer("/payload/type")
        .or(v.get("type"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let subtype = v
        .get("subtype")
        .or(v.pointer("/payload/subtype"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let kind = if inner == "exec_approval_request" || inner.contains("exec_approval") {
        "exec"
    } else if inner == "apply_patch_approval_request" || inner.contains("patch_approval") {
        "patch"
    } else if inner == "request_permissions"
        || inner == "request_permission"
        || inner == "permission"
        || inner == "permission_prompt"
        || subtype.contains("permission")
    {
        "perm"
    } else if inner == "request_user_input" {
        "input"
    } else if inner.contains("approval") && !inner.contains("review") {
        "exec"
    } else {
        return None;
    };
    let payload = v.get("payload").unwrap_or(v);
    let cmd = join_cmd(payload.get("command").or(payload.get("cmd")));
    let reason = payload
        .get("reason")
        .or(payload.get("prompt"))
        .or(payload.get("message"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let title = if !cmd.is_empty() {
        clip(&cmd, 80)
    } else if !reason.is_empty() {
        clip(&reason, 80)
    } else {
        "承認".into()
    };
    let detail = if !reason.is_empty() && reason != title {
        clip(&reason, 400)
    } else {
        clip(&cmd, 400)
    };
    let call_id = payload
        .get("call_id")
        .or(payload.get("callId"))
        .or(payload.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    Some(Permit {
        kind: kind.into(),
        title,
        detail,
        call_id,
    })
}

fn clears_permit(v: &Value) -> bool {
    let inner = v
        .pointer("/payload/type")
        .or(v.get("type"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    matches!(
        inner,
        "exec_command_begin"
            | "patch_apply_begin"
            | "task_complete"
            | "turn_complete"
            | "agent_message"
            | "user_message"
            | "exec_approval"
            | "apply_patch_approval"
    ) || inner == "user"
        || inner == "assistant"
}

fn join_cmd(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

fn extract_thread_goal(v: &Value) -> Option<Option<crate::session::ThreadGoal>> {
    let has_type = |kind| v.get("type").and_then(Value::as_str) == Some(kind)
        || v.pointer("/payload/type").and_then(Value::as_str) == Some(kind);
    if has_type("thread_goal_cleared") {
        return Some(None);
    }
    if has_type("thread_goal_updated") {
        let mut goal = v.pointer("/payload/goal").or(v.get("goal"))?.clone();
        if let Some(fields) = goal.as_object_mut() {
            fields.entry("status").or_insert_with(|| Value::String("active".into()));
        }
        return serde_json::from_value(goal).ok().map(Some);
    }
    None
}

fn goal_display_name(goal: &crate::session::ThreadGoal) -> String {
    use crate::session::GoalStatus::*;
    let objective = goal.objective.trim();
    match goal.status {
        Active => objective.to_string(),
        Complete => format!("完了 · {objective}"),
        Paused | Blocked | UsageLimited | BudgetLimited => format!("停止 · {objective}"),
    }
}

fn extract_goal(v: &Value) -> Option<String> {
    for key in ["/goal", "/payload/goal", "/message/goal", "/goalCondition", "/payload/goalCondition"] {
        if let Some(s) = v.pointer(key).and_then(|x| x.as_str()) {
            let s = s.trim();
            if !s.is_empty() && s.len() < 2000 {
                return Some(s.to_string());
            }
        }
        if let Some(s) = v.pointer(&format!("{key}/objective")).and_then(|x| x.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn human_text(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.contains("Codex agent history added") || t.contains("untrusted evidence") {
        return String::new();
    }
    if t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            let inner = v
                .get("rationale")
                .or(v.get("message"))
                .or(v.get("text"))
                .or(v.get("summary"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            return human_text(inner);
        }
        return t.to_string();
    }
    t.to_string()
}

fn looks_like_year(s: &str) -> bool {
    s.len() == 4 && s.chars().all(|c| c.is_ascii_digit())
}

fn message_role(v: &Value) -> Option<&'static str> {
    let su = v
        .pointer("/params/update/sessionUpdate")
        .or(v.pointer("/update/sessionUpdate"))
        .or(v.get("sessionUpdate"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if !su.is_empty() {
        if su.contains("user_message") {
            return Some("user");
        }
        if su.contains("agent_message") || su.contains("assistant_message") {
            return Some("assistant");
        }
        if su.contains("thought") || su.contains("reason") {
            return Some("reasoning");
        }
        if su.contains("tool") {
            return Some("tool");
        }
    }
    let typ = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match typ {
        "user" | "human" | "user_message" | "user_input" => Some("user"),
        "assistant" | "agent_message" => Some("assistant"),
        "tool" | "tool_use" | "tool_result" | "function_call" => Some("tool"),
        "event_msg" => {
            let k = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
            if k == "agent_message"
                || k == "assistant_message"
                || k == "agent_message_delta"
                || k == "agent_output"
            {
                Some("assistant")
            } else if k == "user_message" || k == "user_input" || k == "task_user_message" {
                Some("user")
            } else if k.contains("reason") || k == "thinking" || k.contains("reasoning") {
                Some("reasoning")
            } else {
                None
            }
        }
        "item.completed" | "item.started" | "item.updated" | "thread.item.completed" => {
            let k = v
                .pointer("/item/type")
                .or(v.pointer("/payload/item/type"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if k.contains("reason") || k == "thinking" {
                Some("reasoning")
            } else if k.contains("agent_message") || k.contains("assistant") || k == "message" {
                match v
                    .pointer("/item/role")
                    .or(v.pointer("/payload/item/role"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("assistant")
                {
                    "user" | "human" => Some("user"),
                    "tool" => Some("tool"),
                    _ => Some("assistant"),
                }
            } else if k.contains("tool") || k.contains("command") || k == "file_change" {
                Some("tool")
            } else {
                None
            }
        }
        "response_item" => {
            let k = v.pointer("/payload/type").and_then(|x| x.as_str()).unwrap_or("");
            if k == "reasoning" || k.contains("reason") {
                return Some("reasoning");
            }
            if k == "function_call" || k == "custom_tool_call" || k == "tool_use" {
                return Some("tool");
            }
            if k != "message" && k != "input_message" {
                return match v.pointer("/payload/role").and_then(|x| x.as_str()).unwrap_or("") {
                    "user" | "human" => Some("user"),
                    "assistant" => Some("assistant"),
                    _ => None,
                };
            }
            match v.pointer("/payload/role").and_then(|x| x.as_str()).unwrap_or("") {
                "user" | "human" => Some("user"),
                "assistant" => Some("assistant"),
                "tool" => Some("tool"),
                _ => None,
            }
        }
        _ => match v
            .pointer("/message/role")
            .or(v.get("role"))
            .or(v.pointer("/payload/role"))
            .and_then(|x| x.as_str())
        {
            Some("user") | Some("human") => Some("user"),
            Some("assistant") => Some("assistant"),
            Some("tool") => Some("tool"),
            _ => None,
        },
    }
}

fn parse_hisyocode(raw: &str, path: &Path, now: u128) -> Option<Agent> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let name = v
        .get("name")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| basename(&path.to_string_lossy()))?;
    if v.get("status").and_then(|x| x.as_str()).is_none() && v.get("task").is_none() {
        return None;
    }
    let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("idle");
    let runtime = v.get("runtime").and_then(|x| x.as_str()).unwrap_or("agents");
    let updated = parse_time(v.get("updatedAt").or(v.get("updated_at"))).unwrap_or(now as u64);
    Some(Agent {
        id: v
            .get("id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("hisyocode:{}", hash(&path.to_string_lossy()))),
        slug: v
            .get("slug")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .or_else(|| v.get("cwd").and_then(|x| x.as_str()).and_then(basename))
            .unwrap_or_else(|| name.clone()),
        title_from_provider: false,
        name,
        status: status.into(),
        runtime: runtime.into(),
        model: v.get("model").and_then(|x| x.as_str()).unwrap_or("").into(),
        provider: String::new(),
        task: v.get("task").and_then(|x| x.as_str()).unwrap_or("—").into(),
        last_event: v
            .get("lastEvent")
            .or(v.get("last_event"))
            .and_then(|x| x.as_str())
            .unwrap_or("—")
            .into(),
        started_at: parse_time(v.get("startedAt")).unwrap_or(updated),
        last_beat_at: updated,
        tokens_in: v.get("tokensIn").and_then(|x| x.as_u64()).unwrap_or(0),
        tokens_out: v.get("tokensOut").and_then(|x| x.as_u64()).unwrap_or(0),
        token_stats: serde_json::from_value(v.get("tokenStats").cloned().unwrap_or(Value::Null))
            .unwrap_or_default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[updated], now),
        waiting_notified: status == "waiting",
        session_id: v.get("sessionId").and_then(|x| x.as_str()).unwrap_or("").into(),
        cwd: v.get("cwd").and_then(|x| x.as_str()).unwrap_or("").into(),
        path: path.to_string_lossy().into(),
        turns: vec![],
        goal: v.get("goal").and_then(|x| x.as_str()).unwrap_or("").into(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}

fn parse_loose_json(raw: &str, path: &Path, runtime: &str, modified: u128, now: u128) -> Option<Agent> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if v.is_array() {
        return None;
    }
    let updated = parse_time(
        v.get("updatedAt")
            .or(v.get("updated_at"))
            .or(v.pointer("/time/updated")),
    )
    .unwrap_or(modified as u64);
    if now.saturating_sub(updated as u128) > walk_ms() && now.saturating_sub(modified) > walk_ms() {
        return None;
    }
    let cwd = v
        .get("directory")
        .or(v.get("cwd"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let stored_title = v.get("title").or(v.get("name")).or(v.get("summary")).and_then(Value::as_str);
    let title_from_provider = if runtime == "opencode" {
        stored_title.and_then(crate::provider_titles::opencode_title).is_some()
    } else {
        stored_title.and_then(crate::provider_titles::usable).is_some()
    };
    let title = stored_title
        .and_then(crate::provider_titles::usable)
        .map(str::to_owned)
        .or_else(|| basename(cwd))
        .or_else(|| basename(&path.to_string_lossy()))?;
    let last = v
        .get("preview")
        .or(v.get("summary"))
        .and_then(|x| x.as_str())
        .unwrap_or("—");
    Some(Agent {
        id: format!(
            "{runtime}:{}",
            v.get("id")
                .and_then(|x| x.as_str())
                .unwrap_or(&hash(&path.to_string_lossy()))
        ),
        slug: basename(cwd).unwrap_or_else(|| title.clone()),
        name: title,
        title_from_provider,
        status: if now.saturating_sub(modified) < RUNNING_MS {
            "running".into()
        } else {
            "idle".into()
        },
        runtime: runtime.into(),
        model: v.get("model").and_then(|x| x.as_str()).unwrap_or("").into(),
        provider: String::new(),
        task: clip(last, 80),
        last_event: clip(last, 100),
        started_at: parse_time(v.get("createdAt").or(v.pointer("/time/created"))).unwrap_or(updated),
        last_beat_at: updated.max(modified as u64),
        tokens_in: 0,
        tokens_out: 0,
        token_stats: TokenUse::default(),
        files: vec![],
        logs: vec![],
        heartbeat: heartbeat_from(&[updated, modified as u64], now),
        waiting_notified: false,
        session_id: v.get("id").and_then(|x| x.as_str()).unwrap_or("").into(),
        cwd: cwd.to_string(),
        path: path.to_string_lossy().into(),
        turns: vec![],
        goal: String::new(),
        thread_goal: None,
        permit: Permit::default(),
        parent_id: String::new(),
        agent_kind: String::new(),
        touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
    })
}

pub(crate) fn parse_time(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(if n < 1_000_000_000_000 { n * 1000 } else { n });
    }
    if let Some(n) = v.as_i64() {
        let u = n.max(0) as u64;
        return Some(if u < 1_000_000_000_000 { u * 1000 } else { u });
    }
    v.as_str().and_then(datetime_ms)
}

pub(crate) fn datetime_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.len() < 19 || !s.is_ascii() {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let tail = s.get(19..).unwrap_or("");
    let (millis, tz) = if let Some(after_dot) = tail.strip_prefix('.') {
        let digits = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let fraction = &after_dot[..digits];
        let ms = fraction
            .bytes()
            .take(3)
            .zip([100, 10, 1])
            .map(|(digit, weight)| u64::from(digit - b'0') * weight)
            .sum::<u64>();
        (ms, &after_dot[digits..])
    } else {
        (0, tail)
    };
    let offset_secs = parse_tz_offset_secs(tz)?;
    let utc_secs = days * 86400 + hour * 3600 + min * 60 + sec - offset_secs;
    let seconds = u64::try_from(utc_secs).ok()?;
    seconds.checked_mul(1000)?.checked_add(millis)
}

fn parse_tz_offset_secs(tz: &str) -> Option<i64> {
    let tz = tz.trim();
    if tz.is_empty() || tz.eq_ignore_ascii_case("z") {
        return Some(0);
    }
    let sign = if tz.starts_with('+') {
        1i64
    } else if tz.starts_with('-') {
        -1i64
    } else {
        return None;
    };
    let rest = &tz[1..];
    let (hh, mm) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
    } else if rest.len() == 4 {
        (rest[0..2].parse::<i64>().ok()?, rest[2..4].parse::<i64>().ok()?)
    } else if rest.len() == 2 {
        (rest.parse::<i64>().ok()?, 0)
    } else {
        return None;
    };
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3600 + mm * 60))
}

pub(crate) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn infer_cwd(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(rest) = s.split("/sessions/").nth(1) {
        let slug = rest.split('/').next().unwrap_or("");
        if slug.contains('%') {
            return urlencoding_decode(slug);
        }
    }
    if let Some(rest) = s.split("/projects/").nth(1) {
        let slug = rest.split('/').next().unwrap_or("");
        return slug.trim_start_matches('-').replace('-', "/");
    }
    path.file_stem()
        .map(|s| s.to_string_lossy().into())
        .unwrap_or_default()
}

fn urlencoding_decode(s: &str) -> String {
    fn hexval(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hexval(b[i + 1]), hexval(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn heartbeat_from(times: &[u64], now: u128) -> Vec<f64> {
    let mut buckets = vec![0.08_f64; 12];
    let window = 12 * 60 * 1000u128;
    for &at in times {
        let delta = now.saturating_sub(at as u128);
        if delta > window {
            continue;
        }
        let i = 11usize.saturating_sub((delta / 60_000) as usize);
        buckets[i] = (buckets[i] + 0.22).min(1.0);
    }
    buckets
}

fn pulse_heartbeat(hb: &mut Vec<f64>, last_beat: u64, now: u128) {
    if hb.len() != 12 {
        *hb = vec![0.08; 12];
    }
    let age = now.saturating_sub(last_beat as u128);
    let peak = if age < 10_000 {
        0.98
    } else if age < RUNNING_MS {
        0.62
    } else if age < 3 * 60 * 1000 {
        0.28
    } else {
        0.08
    };
    for v in hb.iter_mut() {
        *v = (*v * 0.9).max(0.08);
    }
    if let Some(last) = hb.last_mut() {
        *last = (*last).max(peak);
    }
}

fn usable_name(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t == "—" || t == "-" {
        return false;
    }
    if looks_like_year(t) {
        return false;
    }
    if looks_like_identity(t) {
        return false;
    }
    if t.ends_with('-') && t.chars().count() < 14 {
        return false;
    }
    true
}

fn session_label(stem: &str) -> String {
    let s = stem.trim();
    if let Some(i) = s.find("-20") {
        let pre = s[..i].trim_end_matches('-');
        if pre.chars().count() >= 2 && usable_name(pre) {
            return pre.to_string();
        }
    }
    s.chars().take(28).collect()
}

fn display_name(title: Option<String>, goal: &str, first: &str, cwd: &str, path: &Path) -> String {
    if let Some(t) = title
        .as_deref()
        .map(str::trim)
        .filter(|t| usable_name(t) && !looks_like_nudge(t) && !looks_like_identity(t))
    {
        return clip(t, 48);
    }
    let g = goal_label(goal);
    if usable_name(&g) && !looks_like_nudge(&g) {
        return clip(&g, 48);
    }
    let task = first.strip_prefix("【runner から委譲された実装者としての実行条件】")
        .and_then(|text| text.split_once("--- runner からの依頼 ---"))
        .map(|(_, task)| task.trim_start().trim_start_matches('#').trim_start())
        .unwrap_or(first);
    let t = clip(task, 48);
    if usable_name(&t) && !looks_like_nudge(&t) && !looks_like_identity(&t) {
        return t;
    }
    if let Some(b) = basename(cwd).filter(|b| usable_name(b) && !looks_like_year(b) && !generic_session_stem(b)) {
        return b;
    }
    if let Some(stem) = path.file_stem() {
        let s = session_label(&stem.to_string_lossy());
        if usable_name(&s) && !generic_session_stem(&s) {
            return s;
        }
    }
    "無題".into()
}

fn goal_label(goal: &str) -> String {
    let t = goal.trim();
    for p in ["完了 · ", "停止 · "] {
        if let Some(r) = t.strip_prefix(p) {
            return r.to_string();
        }
    }
    t.into()
}

fn generic_session_stem(s: &str) -> bool {
    let t = s.trim();
    matches!(t, "rollout" | "session" | "thread" | "agent" | "chat" | "updates")
        || (t.len() >= 8 && t.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
}

fn looks_like_identity(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let low = t.to_ascii_lowercase();
    t.starts_with("You are Grok")
        || t.starts_with("You are Claude")
        || t.starts_with("You are Codex")
        || t.contains("You are an interactive")
        || t.contains("Your main goal is to complete the user's request")
        || (t.contains("<user_query>") && t.contains("Grok"))
        || low.contains("<skills_instructions>")
        || low.contains("</skills_instructions>")
        || low.contains("<permissions")
        || low.contains("permissions instructions")
        || low.contains("<recommended_plugins>")
        || low.contains("<system-reminder>")
        || low.contains("<system_reminder>")
        || low.contains("## skills a skill is")
        || (t.starts_with('<') && (low.contains("instruction") || low.contains("skill")))
        // codex/claude 系が最初の user メッセージとして注入する指示ファイル。
        // 先頭がファイル名見出し かつ 注入マーカー同伴のときだけに絞る
        // (「# AGENTS.md を更新して」等の実ユーザー文は残す)
        || ((t.starts_with("# AGENTS.md") || t.starts_with("# CLAUDE.md"))
            && (low.contains("<instructions>") || low.contains("auto-generated")))
        || low.starts_with("<instructions>")
}

fn grok_session_id(path: &Path) -> String {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if stem == "updates" || stem == "chat_history" {
        path.parent()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into())
            .unwrap_or(stem)
    } else {
        stem
    }
}

fn grok_chat_text(v: &Value) -> String {
    if let Some(s) = v.get("content").and_then(|x| x.as_str()) {
        return s.trim().into();
    }
    if let Some(s) = v.pointer("/message/content").and_then(|x| x.as_str()) {
        return s.trim().into();
    }
    if let Some(s) = v.get("text").and_then(|x| x.as_str()) {
        return s.trim().into();
    }
    let mut out = String::new();
    if let Some(arr) = v
        .get("content")
        .or(v.pointer("/message/content"))
        .and_then(|x| x.as_array())
    {
        for b in arr {
            if let Some(s) = b.get("text").or(b.get("thinking")).and_then(|x| x.as_str()) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(s.trim());
            }
        }
    }
    out
}

fn apply_grok_sidecars(path: &Path, agent: &mut Agent, full: bool) {
    let Some(dir) = path.parent() else {
        return;
    };
    if let Ok(raw) = fs::read_to_string(dir.join("summary.json")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(title) = crate::provider_titles::grok_summary_title(&v) {
                agent.name = clip(title, 48);
                agent.title_from_provider = true;
            }
            if let Some(id) = v.pointer("/info/id").or(v.get("id")).and_then(|x| x.as_str()) {
                if !id.is_empty() && id != "updates" {
                    agent.session_id = id.into();
                }
            }
        }
    }
    let hist = dir.join("chat_history.jsonl");
    if !hist.exists() {
        return;
    }
    let Ok(file) = fs::File::open(&hist) else {
        return;
    };
    let mut turns: Vec<Turn> = Vec::new();
    let mut first_user = String::new();
    let mut last = String::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let typ = v.get("type").or(v.get("role")).and_then(|x| x.as_str()).unwrap_or("");
        let role = match typ {
            "user" | "human" => "user",
            "assistant" | "ai" | "model" | "agent" => "assistant",
            _ => continue,
        };
        let text = grok_chat_text(&v);
        if text.is_empty() || looks_like_identity(&text) {
            continue;
        }
        let shown = if role == "user" { strip_wrapper(&text) } else { human_text(&text) };
        if shown.is_empty() {
            continue;
        }
        if role == "user" && first_user.is_empty() && !looks_like_nudge(&shown) {
            first_user = shown.clone();
        }
        last = shown.clone();
        if full {
            turns.push(Turn {
                id: format!("g-{}:{}", turns.len(), hash(&shown)),
                at: parse_time(v.get("timestamp")).unwrap_or(agent.last_beat_at),
                role: role.into(),
                text: clip(&shown, 4000),
                reasoning: String::new(),
                images: vec![],
            });
        }
    }
    if !last.is_empty() {
        agent.task = clip(&last, 80);
        agent.last_event = clip(&last, 100);
    }
    if !turns.is_empty() {
        agent.turns = turns;
    }
    if looks_like_identity(&agent.name) || agent.name == "updates" || agent.name == "無題" {
        if usable_name(&first_user) {
            agent.name = clip(&first_user, 48);
        }
    }
}

fn looks_like_nudge(s: &str) -> bool {
    let t = s.trim();
    let n = t.chars().count();
    if n == 0 {
        return true;
    }
    if n > 32 {
        return false;
    }
    [
        "早く",
        "まだか",
        "まだ？",
        "まだ?",
        "続けて",
        "続けろ",
        "急げ",
        "どうなった",
        "進捗",
        "時間の無駄",
        "やれや",
        "待ってる",
        "死んでる",
        "生きてる",
        "進めて",
    ]
    .iter()
    .any(|m| t.contains(m))
}

fn basename(path: &str) -> Option<String> {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

fn clip(s: &str, n: usize) -> String {
    let t: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.chars().count() > n {
        format!("{}…", t.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        t
    }
}

/// 会話本文。改行を残し、見出しやコードブロックが壊れるのを防ぐ。
fn clip_body(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() > n {
        format!("{}…", t.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        t.to_string()
    }
}

fn hash(s: &str) -> String {
    let mut h: u32 = 2166136261;
    for b in s.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    format!("{h:x}")
}

fn clip_reason(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() > n {
        format!("{}…", t.chars().take(n.saturating_sub(1)).collect::<String>())
    } else {
        t.into()
    }
}

/// テストだけがパーサを呼ぶ。本番の走査順・判定は変えない。
#[cfg(test)]
pub(crate) mod parsers {
    use std::path::Path;

    pub fn parse_jsonl(path: &Path, runtime: &str, modified: u128, now: u128) -> Option<super::Agent> {
        super::parse_jsonl(path, runtime, modified, now, true)
    }

    pub fn scan_opencode_db(path: &Path, now: u128) -> Result<Vec<super::Agent>, rusqlite::Error> {
        super::scan_opencode_db(path, now, false)
    }

    pub fn opencode_detail(agent: &mut super::Agent) {
        super::opencode_detail(agent)
    }

    pub fn scan_devin_db(path: &Path, now: u128) -> Result<Vec<super::Agent>, rusqlite::Error> {
        super::scan_devin_db(path, now)
    }

    pub fn devin_detail(agent: &mut super::Agent) {
        super::devin_detail(agent)
    }

    pub fn parse_sai_run(path: &Path, modified: u128, now: u128) -> Option<super::Agent> {
        super::parse_sai_run(path, modified, now)
    }

    pub fn scan_cursor_store(
        path: &Path,
        runtime: &str,
        modified: u128,
        now: u128,
    ) -> Option<super::Agent> {
        super::scan_cursor_store(path, runtime, modified, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn stale_scan_cleanup_keeps_current_process_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let dead = i32::MAX as u32;
        let stale = temp.path().join(format!("hisyocode-scan-{dead}-0"));
        let current = temp.path().join(format!("hisyocode-scan-{}-0", std::process::id()));
        fs::create_dir(&stale).unwrap();
        fs::write(stale.join("scan.db"), "snapshot").unwrap();
        fs::create_dir(&current).unwrap();

        clean_stale_scan_snapshots(temp.path(), |pid| {
            assert_eq!(pid, dead);
            PidState::Dead
        });

        assert!(!stale.exists());
        assert!(current.is_dir());
    }

    #[test]
    fn stale_scan_cleanup_removes_only_canonical_snapshot_names() {
        let temp = tempfile::tempdir().unwrap();
        let dead = u32::MAX;
        let stale = temp.path().join(format!("hisyocode-scan-{dead}-0"));
        let other = [
            temp.path().join(format!("hisyocode-scan-{dead}-backup")),
            temp.path().join(format!("hisyocode-scan-{dead}-00")),
            temp.path().join("hisyocode-scan-01-0"),
        ];
        for path in std::iter::once(&stale).chain(&other) {
            fs::create_dir(path).unwrap();
        }

        let mut queries = Vec::new();
        clean_stale_scan_snapshots(temp.path(), |pid| {
            queries.push(pid);
            PidState::Dead
        });

        assert_eq!(queries, [dead]);
        assert!(!stale.exists());
        assert!(other.iter().all(|path| path.is_dir()));
    }

    #[test]
    fn stale_scan_cleanup_keeps_unknown_snapshots_and_queries_each_pid_once() {
        let temp = tempfile::tempdir().unwrap();
        let unknown = u32::MAX;
        let snapshots: Vec<_> = (0..16).map(|serial| {
            let path = temp.path().join(format!("hisyocode-scan-{unknown}-{serial}"));
            fs::create_dir(&path).unwrap();
            path
        }).collect();
        let mut queries = Vec::new();
        clean_stale_scan_snapshots(temp.path(), |pid| {
            queries.push(pid);
            PidState::Unknown
        });

        assert_eq!(queries, [unknown]);
        assert!(snapshots.iter().all(|path| path.is_dir()));
    }

    #[test]
    fn claude_hit_your_limit_messages_are_usage_limits() {
        for message in [
            "You've hit your session limit · resets 12:30am (Asia/Tokyo)",
            "You've hit your 5-hour limit · resets 12:30am (Asia/Tokyo)",
            "You've hit your weekly limit · resets Oct 22, 2:50am (Asia/Tokyo)",
        ] {
            assert_eq!(classify_error(message), ErrorClass::UsageLimit, "{message}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn session_walk_follows_target_directories_once_and_ignores_cycles() {
        use std::os::unix::fs::symlink;

        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().join("sessions");
        let target = workspace.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("session.jsonl"), "{}\n").unwrap();
        symlink(&target, root.join("linked")).unwrap();
        symlink(&target, root.join("second-alias")).unwrap();
        symlink(&root, target.join("cycle")).unwrap();
        let files = walk_files(&root, FileKind::Jsonl, now_ms(), false);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, root.join("linked/session.jsonl"));
    }

    fn agent_from(name: &str, lines: &str) -> Agent {
        let p = std::env::temp_dir().join(format!("hisyocode-reason-{name}-{}.jsonl", std::process::id()));
        let mut f = fs::File::create(&p).unwrap();
        f.write_all(lines.as_bytes()).unwrap();
        f.flush().unwrap();
        let s = parse_jsonl(&p, "codex", 1, 1, true).expect("agent");
        let _ = fs::remove_file(&p);
        s
    }

    // 同じタイムスタンプ+同じ本文のメッセージが挟まって出ると
    // turn id (t-<ts>:<hash>) が衝突して React の key が重複していた。
    // 連番サフィックスで一意になること
    #[test]
    fn same_ts_same_text_turns_get_unique_ids() {
        let mk = |role: &str, typ: &str| {
            format!(
                "{{\"timestamp\":\"2026-08-24T00:00:10Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"{role}\",\"content\":[{{\"type\":\"{typ}\",\"text\":\"same text\"}}]}}}}\n"
            )
        };
        let mut body = String::new();
        body.push_str("{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"dup-1\",\"cwd\":\"/proj\",\"model\":\"gpt-5\"}}\n");
        body.push_str(&mk("user", "input_text"));
        body.push_str(&mk("assistant", "output_text"));
        body.push_str(&mk("user", "input_text"));
        let s = agent_from("dup", &body);
        let ids: std::collections::HashSet<&str> = s.turns.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), s.turns.len(), "turn ids must be unique: {:?}", s.turns.iter().map(|t| &t.id).collect::<Vec<_>>());
        assert!(s.turns.len() >= 2);
    }

    // 壊れた行・バイナリ・切断JSONが混じっても有効行だけ拾って落ちないこと
    #[test]
    fn corrupt_jsonl_lines_are_skipped() {
        let mut body = String::new();
        body.push_str("{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"corrupt-1\",\"cwd\":\"/proj\",\"model\":\"gpt-5\"}}\n");
        body.push_str("not json at all\n");
        body.push_str("{\"truncated\":\"li\n"); // 切断行
        body.push('\0'); // バイナリ
        body.push_str(&"x".repeat(200_000)); // 巨大ゴミ行
        body.push('\n');
        body.push_str("{\"timestamp\":\"2026-08-24T00:00:02Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"hello after garbage\"}]}}\n");
        let s = agent_from("corrupt", &body);
        assert_eq!(s.session_id, "corrupt-1");
        assert!(s.turns.iter().any(|t| t.text.contains("hello after garbage")));
    }

    #[test]
    fn codex_token_count_total() {
        let s = agent_from(
            "tok",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":120000,"cached_input_tokens":100000,"output_tokens":2500,"reasoning_output_tokens":800},"last_token_usage":{"input_tokens":15000,"output_tokens":150}}}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":130000,"cached_input_tokens":110000,"output_tokens":3000,"reasoning_output_tokens":900}}}}
"#,
        );
        assert_eq!(s.tokens_in, 130000);
        assert_eq!(s.tokens_out, 3900);
        assert_eq!(s.token_stats.cached, 110000);
        assert_eq!(s.token_stats.reason, 900);
        assert_eq!(s.token_stats.output, 3000);
    }

    #[test]
    fn claude_usage_still_adds() {
        let s = agent_from(
            "claude-tok",
            r#"{"type":"assistant","message":{"usage":{"input_tokens":10,"output_tokens":4},"content":[{"type":"text","text":"hi"}]}}
{"type":"assistant","message":{"usage":{"input_tokens":12,"output_tokens":5},"content":[{"type":"text","text":"yo"}]}}
"#,
        );
        assert_eq!(s.tokens_in, 22);
        assert_eq!(s.tokens_out, 9);
    }

    #[test]
    fn grok_chat_history_not_identity() {
        let dir = std::env::temp_dir().join(format!("hisyocode-grok-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let updates = dir.join("updates.jsonl");
        fs::write(
            &updates,
            r#"{"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"You are Grok 4.6 released by xAI. You are an interactive CLI that helps users with software engineering tasks. Your main goal is to complete the user's request"}}}}
{"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"text":"時計に秒を出して"}}}}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("chat_history.jsonl"),
            r#"{"type":"user","content":"時計に秒を出して"}
{"type":"assistant","content":"クリックで秒のオンオフにした。"}
"#,
        )
        .unwrap();
        fs::write(dir.join("summary.json"), r#"{"session_summary":"時計の秒表示","info":{"id":"abc-1"}}"#).unwrap();
        let s = parse_jsonl(&updates, "grok", 1, 1, true).expect("agent");
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(s.name, "時計の秒表示");
        assert!(s.turns.iter().any(|t| t.role == "user" && t.text.contains("時計")));
        assert!(s.turns.iter().any(|t| t.role == "assistant" && t.text.contains("クリック")));
        assert!(!s.turns.iter().any(|t| t.text.contains("You are Grok")));
        assert_eq!(s.session_id, "abc-1");
    }

    #[test]
    fn codex_detail_restores_large_exec_images_in_view_order_without_source_files() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let png = |width| {
            let mut bytes = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(width, 12).write_to(&mut bytes, image::ImageFormat::Png).unwrap();
            format!("data:image/png;base64,{}", STANDARD.encode(bytes.into_inner()))
        };
        let output = serde_json::json!({
            "type": "custom_tool_call_output", "call_id": "call", "output": [
                {"type": "input_text", "text": "x".repeat(120_000)},
                {"type": "input_image", "image_url": png(30)},
                {"type": "input_image", "image_url": png(40)}
            ]
        });
        let lines = format!(r#"{{"timestamp":"2026-11-26T00:00:00Z","type":"session_meta","payload":{{"id":"images","cwd":"/missing"}}}}
{{"timestamp":"2026-11-26T00:00:01Z","type":"event_msg","payload":{{"type":"task_started","turn_id":"turn"}}}}
{{"timestamp":"2026-11-26T00:00:02Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"charts"}}]}}}}
{{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","call_id":"call"}}}}
{{"timestamp":"2026-11-26T00:00:04Z","type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"ImageView","id":"exec-a","path":"file:///missing/a.png"}}}}}}
{{"timestamp":"2026-11-26T00:00:05Z","type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"ImageView","id":"exec-b","path":"file:///missing/b.png"}}}}}}
{{"timestamp":"2026-11-26T00:00:06Z","type":"response_item","payload":{output}}}
{{"timestamp":"2026-11-26T00:00:07Z","type":"event_msg","payload":{{"type":"task_complete","turn_id":"turn"}}}}
"#);
        let session = crate::session::from_agent(&agent_from("exec-images", &lines));
        let context = crate::conversation_image::ImageContext::from(&session);
        let images: Vec<_> = session.turns.iter().flat_map(|turn| &turn.items).flat_map(|item| match item {
            TurnItem::OutputImages { images, tool: true } => images.as_slice(),
            _ => &[],
        }).collect();
        assert_eq!(images.len(), 2);
        for (image, (name, width)) in images.iter().zip([("a.png", 30), ("b.png", 40)]) {
            assert_eq!(image.filename(), name);
            let decoded = image.load(&context).unwrap().decode(2560, 2560).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (width, 12));
        }
    }

    #[test]
    fn codex_shell_results_do_not_add_preview_cards_to_history() {
        let mut scan = CodexBuild::default();
        scan.note_item(&serde_json::json!({
            "type":"function_call","name":"exec_command","call_id":"shell",
            "arguments":{"cmd":"cat README.md"},
        }), 1);
        scan.note_item(&serde_json::json!({
            "type":"function_call_output","call_id":"shell","output":"ui://server/panel",
        }), 2);
        scan.note_item(&serde_json::json!({
            "type":"custom_tool_call_output","call_id":"other",
            "output":[{"type":"text","text":"```html\n<h1>README</h1>\n```"}],
        }), 3);
        assert!(matches!(&scan.trace.extras[..], [(1, TurnItem::Command { command, .. })]
            if command == "cat README.md"));
        scan.note_event(&serde_json::json!({
            "type":"mcp_tool_call_end","call_id":"mcp","result":{"content":[{
                "type":"resource","resource":{"mimeType":"text/html","text":"<p>Panel</p>"}
            }]},
        }), 4);
        assert!(matches!(&scan.trace.extras[..], [_, (4, TurnItem::OutputPreviews { previews })]
            if previews.len() == 1 && previews[0].source == "<p>Panel</p>"));
    }

    #[test]
    fn codex_new_log_format_keeps_user_and_assistant_text() {
        let s = agent_from(
            "codex-new-format",
            r##"{"timestamp":"2026-11-26T00:00:00Z","type":"session_meta","payload":{"id":"t9","cwd":"/tmp/demo/repo"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"u1"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"response_item","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":"このフォルダで ls を実行して"}]}}
{"timestamp":"2026-11-26T00:00:02Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"UserMessage","id":"m1","content":[{"type":"Text","text":"このフォルダで ls を実行して"}]}}}
{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{"type":"message","id":"m2","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"note.txt があります。","annotations":[],"logprobs":[]}]}}
{"timestamp":"2026-11-26T00:00:03Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"AgentMessage","id":"m2","content":[{"type":"Text","text":"note.txt があります。"}]}}}
{"timestamp":"2026-11-26T00:00:04Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"u1","last_agent_message":"note.txt があります。"}}
"##,
        );
        let roles: Vec<(String, String)> = s.turns.iter().map(|t| (t.role.clone(), t.text.clone())).collect();
        assert!(roles.iter().any(|(r, t)| r == "user" && t.contains("ls を実行")), "{roles:?}");
        assert!(roles.iter().any(|(r, t)| r == "assistant" && t.contains("note.txt")), "{roles:?}");
    }

    #[test]
    fn codex_new_log_format_with_commentary_tool_and_final_answer() {
        let s = agent_from(
            "codex-new-format-full",
            r##"{"timestamp":"2026-11-26T00:00:00Z","type":"session_meta","payload":{"id":"t9","cwd":"/tmp/demo/repo"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"event_msg","payload":{"type":"task_started","turn_id":"u1"}}
{"timestamp":"2026-11-26T00:00:01Z","type":"response_item","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":"このフォルダで ls を実行して"}]}}
{"timestamp":"2026-11-26T00:00:02Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"UserMessage","id":"m1","content":[{"type":"Text","text":"このフォルダで ls を実行して"}]}}}
{"timestamp":"2026-11-26T00:00:03Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"AgentMessage","id":"m2","phase":"commentary","content":[{"type":"Text","text":"ls を実行します。"}]}}}
{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{"type":"message","id":"m2","role":"assistant","status":"completed","phase":"commentary","content":[{"type":"output_text","text":"ls を実行します。"}]}}
{"timestamp":"2026-11-26T00:00:03Z","type":"response_item","payload":{"type":"custom_tool_call","id":"c1","status":"completed","call_id":"call_1","name":"exec","input":"text(await tools.exec_command({cmd:\"ls\",workdir:\"/tmp/demo/repo\"}))"}}
{"timestamp":"2026-11-26T00:00:04Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"CommandExecution","id":"exec-1","process_id":"1","command":["/bin/zsh","-lc","ls"],"cwd":"file:///tmp/demo/repo","parsed_cmd":[{"type":"list_files","cmd":"ls","path":null}],"source":"unified_exec_startup","status":"completed","aggregated_output":"note.txt\n","exit_code":0}}}
{"timestamp":"2026-11-26T00:00:04Z","type":"response_item","payload":{"type":"custom_tool_call_output","id":"o1","call_id":"call_1","output":[{"type":"input_text","text":"Script completed\nOutput:\n"}]}}
{"timestamp":"2026-11-26T00:00:05Z","type":"response_item","payload":{"type":"message","id":"m3","role":"assistant","status":"completed","phase":"final_answer","content":[{"type":"output_text","text":"`note.txt`\n\n$a^2 + b^2 = c^2$\n\n$$\\int_0^1 x\\,dx = \\frac{1}{2}$$"}]}}
{"timestamp":"2026-11-26T00:00:05Z","type":"event_msg","payload":{"type":"item_completed","thread_id":"t9","turn_id":"u1","item":{"type":"AgentMessage","id":"m3","phase":"final_answer","content":[{"type":"Text","text":"`note.txt`\n\n$a^2 + b^2 = c^2$\n\n$$\\int_0^1 x\\,dx = \\frac{1}{2}$$"}]}}}
{"timestamp":"2026-11-26T00:00:06Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"u1","last_agent_message":"note.txt があります。"}}
"##,
        );
        let dump: Vec<(String, String)> = s.turns.iter().map(|t| (t.role.clone(), t.text.clone())).collect();
        assert!(s.turns.iter().any(|t| t.role == "assistant" && t.text.contains("note.txt")), "{dump:?}");
        assert!(s.turns.iter().any(|t| t.role == "assistant" && t.text.contains("ls を実行します")), "{dump:?}");
        let full = crate::session::from_agent(&s);
        let items: Vec<String> = full.turns.iter().flat_map(|t| t.items.iter().map(|i| format!("{i:?}"))).collect();
        assert!(items.iter().any(|i| i.contains("AssistantMessage") && i.contains("note.txt")), "{items:?}");
        assert!(items.iter().any(|i| i.contains("Command") && i.contains("ls") && i.contains("note.txt")), "{items:?}");
        assert!(!s.turns.iter().any(|t| t.text.trim() == "none"), "{dump:?}");
    }

    #[test]
    fn codex_name_skips_skills_instructions() {
        let s = agent_from(
            "codex-name",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/Users/x/sample-app"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"<skills_instructions> ## Skills A skill is a se-contained capability. </skills_instructions>"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"市況に銘柄を足せるようにする"}}
"#,
        );
        assert_eq!(s.name, "市況に銘柄を足せるようにする");
        assert!(!s.name.contains("skills"));
        assert!(!s.turns.iter().any(|t| t.text.contains("skills_instructions")));
    }

    #[test]
    fn codex_name_skips_injected_agents_md() {
        let s = agent_from(
            "codex-agentsmd",
            r##"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t2","cwd":"/Users/x/repo"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"# AGENTS.md instructions <INSTRUCTIONS> <!-- AUTO-GENERATED --> do stuff"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Reply with {\"result\":\"ok\"}"}}
"##,
        );
        assert_eq!(s.name, "Reply with {\"result\":\"ok\"}");
        assert!(!s.name.contains("INSTRUCTIONS"));
        assert!(!s.turns.iter().any(|t| t.text.contains("AUTO-GENERATED")));
    }

    #[test]
    fn codex_name_keeps_real_agents_md_mention() {
        let s = agent_from(
            "codex-real-agentsmd",
            r##"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t3","cwd":"/Users/x/repo"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"# AGENTS.md を更新してテスト手順を追記"}}
"##,
        );
        assert_eq!(s.name, "# AGENTS.md を更新してテスト手順を追記");
    }

    #[test]
    fn codex_sub_skips_permissions_name() {
        let s = agent_from(
            "codex-sub",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"c1","cwd":"/Users/x/sample-app","parent_id":"t1"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"<permissions instructions> </permissions instructions>"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"既存PRのメタデータを読み取り専用で確認するだけ"}}
"#,
        );
        assert_eq!(s.name, "既存PRのメタデータを読み取り専用で確認するだけ");
        assert!(!s.name.contains("permissions"));
    }

    #[test]
    fn codex_child_names_its_first_prompt_after_a_large_header() {
        let path = std::env::temp_dir().join(format!("hisyocode-codex-child-title-{}.jsonl", std::process::id()));
        let events = [
            serde_json::json!({"type":"session_meta", "payload":{
                "id":"child", "cwd":"/work/repo",
                "source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent","agent_role":"explorer"}}}
            }}),
            serde_json::json!({"type":"response_item", "payload":{
                "type":"message","role":"developer","content":[{"type":"input_text","text":"x".repeat(220_000)}]
            }}),
            serde_json::json!({"type":"event_msg", "payload":{"type":"user_message","message":"接続の入口とログを調べる"}}),
            serde_json::json!({"type":"ignored","payload":{"text":"x".repeat(220_000)}}),
        ];
        let lines = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        fs::write(&path, lines).unwrap();
        let now = now_ms();
        let child = parse_jsonl(&path, "codex", now, now, false).unwrap();
        assert_eq!(child.name, "接続の入口とログを調べる");
        assert_eq!(child.parent_id, "parent");
        assert_eq!(child.codex.agent_role.as_deref(), Some("explorer"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn strip_keeps_user_query() {
        let t = strip_wrapper("<skills_instructions> ## Skills A skill is a se</skills_instructions>\n<user_query>時計に秒を出して</user_query>");
        assert_eq!(t, "時計に秒を出して");
    }

    #[test]
    fn reasoning_from_event_msg() {
        let s = agent_from(
            "event",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"event_msg","payload":{"type":"agent_reasoning","text":"ドメインリロード待ちと判断"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"agent_message","message":"Unityはまだdomain reload待ち"}}
"#,
        );
        let a = s.turns.iter().find(|t| t.role == "assistant").unwrap();
        assert!(a.text.contains("Unity"));
        assert!(a.reasoning.contains("ドメインリロード"));
    }

    #[test]
    fn reasoning_from_item_completed() {
        let s = agent_from(
            "item",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"item.completed","item":{"type":"reasoning","summary":[{"type":"summary_text","text":"既存Libraryを使う"}]}}
{"timestamp":"2026-08-24T00:00:01Z","type":"item.completed","item":{"type":"agent_message","text":"初回反映に時間がかかっています","role":"assistant"}}
"#,
        );
        let a = s.turns.iter().find(|t| t.role == "assistant").unwrap();
        assert!(a.text.contains("初回反映"));
        assert!(a.reasoning.contains("既存Library"));
    }

    #[test]
    fn reasoning_from_claude_blocks() {
        let s = agent_from(
            "claude",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"まず状況を見る"},{"type":"text","text":"エラー出力はありません"}]}}
"#,
        );
        let a = s.turns.iter().find(|t| t.role == "assistant").unwrap();
        assert!(a.text.contains("エラー出力"));
        assert!(a.reasoning.contains("状況を見る"));
    }

    #[test]
    fn fat_encrypted_reasoning_is_kept() {
        let blob = "A".repeat(130_000);
        let line = format!(
            r#"{{"timestamp":"2026-08-24T00:00:00Z","type":"response_item","payload":{{"type":"ReasoningItem","encrypted_content":"{blob}","summary":[{{"type":"summary_text","text":"ディスク消費を避ける"}}]}}}}
{{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{{"type":"agent_message","message":"方針は維持"}}}}
"#
        );
        let s = agent_from("fat", &line);
        let a = s.turns.iter().find(|t| t.role == "assistant").unwrap();
        assert!(a.reasoning.contains("ディスク消費"));
    }

    #[test]
    fn parent_thread_from_session_meta() {
        let s = agent_from(
            "meta",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"child-1","thread_id":"child-1","parent_thread_id":"main-9","cwd":"/proj","model":"codex-auto-review"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"agent_message","message":"レビューします"}}
"#,
        );
        assert_eq!(s.parent_id, "main-9");
        assert_eq!(s.session_id, "child-1");
        assert!(!s.agent_kind.is_empty());
    }

    fn stub(
        id: &str,
        sid: &str,
        cwd: &str,
        started: u64,
        model: &str,
        parent: &str,
    ) -> Agent {
        Agent {
            title_from_provider: false,
            id: id.into(),
            name: id.into(),
            slug: id.into(),
            status: "waiting".into(),
            runtime: "codex".into(),
            model: model.into(),
            provider: String::new(),
            task: String::new(),
            last_event: String::new(),
            started_at: started,
            last_beat_at: started + 1000,
            tokens_in: 0,
            tokens_out: 0,
            token_stats: TokenUse::default(),
            files: vec![],
            logs: vec![],
            heartbeat: vec![],
            waiting_notified: false,
            session_id: sid.into(),
            cwd: cwd.into(),
            path: format!("{cwd}/{id}.jsonl"),
            turns: vec![],
            goal: String::new(),
            thread_goal: None,
            permit: Permit::default(),
            parent_id: parent.into(),
            agent_kind: if model.contains("auto-review") { "サブ".into() } else { String::new() },
            touching: String::new(),
        host: String::new(),
        host_ip: String::new(),
        host_url: String::new(),
            continues: String::new(),
            chain: vec![],
            head_uuid: String::new(),
            tail_uuid: String::new(),
            first_text: String::new(),
            recorded_branch: None,
            codex: CodexTrace::default(),
            claude: ClaudeTrace::default(),
            grok: GrokTrace::default(),
            opencode: OpenCodeTrace::default(),
        }
    }

    #[test]
    fn auto_reviews_pair_one_each() {
        let agents = link_parents(vec![
            stub("m1", "s1", "/proj", 1000, "gpt", ""),
            stub("m2", "s2", "/proj", 2000, "gpt", ""),
            stub("m3", "s3", "/proj", 3000, "gpt", ""),
            stub("m4", "s4", "/proj", 4000, "gpt", ""),
            stub("r1", "c1", "/proj", 5000, "codex-auto-review", ""),
            stub("r2", "c2", "/proj", 6000, "codex-auto-review", ""),
            stub("r3", "c3", "/proj", 7000, "codex-auto-review", ""),
            stub("r4", "c4", "/proj", 8000, "codex-auto-review", ""),
        ]);
        let kids: Vec<_> = agents
            .iter()
            .filter(|s| s.model.contains("auto-review"))
            .map(|s| s.parent_id.clone())
            .collect();
        let uniq: std::collections::HashSet<_> = kids.iter().cloned().collect();
        assert_eq!(kids.len(), 4);
        assert_eq!(uniq.len(), 4);
    }

    #[test]
    fn fork_merges_into_root_agent() {
        let mut fork = stub("fork1", "s2", "/proj", 5000, "gpt", "");
        fork.continues = "s1".into();
        fork.status = "running".into();
        let agents = dedupe(vec![stub("m1", "s1", "/proj", 1000, "gpt", ""), fork]);
        assert_eq!(agents.len(), 1);
        let a = &agents[0];
        assert_eq!(a.id, "m1");
        assert_eq!(a.session_id, "s1");
        assert_eq!(a.status, "running");
        assert_eq!(a.chain.len(), 2);
        assert_eq!(a.chain[0], "/proj/m1.jsonl");
    }

    #[test]
    fn leaf_uuid_links_fork() {
        let mut parent = stub("m1", "s1", "/proj", 1000, "gpt", "");
        parent.tail_uuid = "u-old".into();
        let mut fork = stub("fork1", "s2", "/proj", 5000, "gpt", "");
        fork.head_uuid = "u-old".into();
        let mut v = vec![parent, fork];
        link_continuations(&mut v);
        assert_eq!(v[1].continues, "s1");
        assert_eq!(dedupe(v).len(), 1);
    }

    fn write_jsonl(dir: &Path, name: &str, lines: &str) -> PathBuf {
        let p = dir.join(name);
        let mut f = fs::File::create(&p).unwrap();
        f.write_all(lines.as_bytes()).unwrap();
        f.flush().unwrap();
        p
    }

    // claude 形式の実フォーマットで fork を作り、パース→連鎖→畳み込み→詳細結合まで通す
    #[test]
    fn claude_fork_merges_end_to_end() {
        let dir = std::env::temp_dir().join(format!("hisyocode-fork-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let root = write_jsonl(
            &dir,
            "root.jsonl",
            concat!(
                r#"{"type":"user","sessionId":"root-s","uuid":"u1","timestamp":"2026-09-20T10:00:00Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"original task text here"}]}}"#,
                "\n",
                r#"{"type":"assistant","sessionId":"root-s","uuid":"u2","parentUuid":"u1","timestamp":"2026-09-20T10:00:05Z","cwd":"/proj","message":{"role":"assistant","content":[{"type":"text","text":"working on it"}]}}"#,
                "\n"
            ),
        );
        // TUI 側の fork: 先頭に leafUuid=u2 の summary が来て、別 sessionId で続く
        let fork = write_jsonl(
            &dir,
            "fork.jsonl",
            concat!(
                r#"{"type":"summary","summary":"続きの作業","leafUuid":"u2"}"#,
                "\n",
                r#"{"type":"user","sessionId":"fork-s","uuid":"u3","parentUuid":"u2","timestamp":"2026-09-24T10:00:00Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"followup text from send"}]}}"#,
                "\n",
                r#"{"type":"assistant","sessionId":"fork-s","uuid":"u4","parentUuid":"u3","timestamp":"2026-09-24T10:00:05Z","cwd":"/proj","message":{"role":"assistant","content":[{"type":"text","text":"continued answer"}]}}"#,
                "\n"
            ),
        );
        let t_root = parse_time(Some(&serde_json::json!("2026-09-20T10:00:30Z"))).unwrap();
        let t_fork = parse_time(Some(&serde_json::json!("2026-09-24T10:00:30Z"))).unwrap();
        let mut agents = vec![
            parse_jsonl(&root, "claude", t_root.into(), 1, false).unwrap(),
            parse_jsonl(&fork, "claude", t_fork.into(), 1, false).unwrap(),
        ];
        assert_eq!(agents[0].tail_uuid, "u2");
        assert_eq!(agents[1].head_uuid, "u2");
        assert_eq!(agents[1].session_id, "fork-s");
        link_continuations_inner(&mut agents, &[]);
        assert_eq!(agents[1].continues, "root-s");

        let merged = dedupe(agents);
        assert_eq!(merged.len(), 1);
        let m = &merged[0];
        assert_eq!(m.session_id, "root-s");
        assert_eq!(m.name, "original task text here");
        assert_eq!(m.chain.len(), 2);
        assert!(m.chain[0].ends_with("root.jsonl"));
        assert!(m.chain[1].ends_with("fork.jsonl"));

        // 詳細は両ファイルをフルパースして時系列で結合する
        let d = merge_detail(m).unwrap();
        let texts: Vec<&str> = d.turns.iter().map(|t| t.text.as_str()).collect();
        assert!(texts.contains(&"original task text here"));
        assert!(texts.contains(&"followup text from send"));
        assert!(texts.contains(&"continued answer"));
        let user_pos = texts.iter().position(|t| *t == "followup text from send").unwrap();
        let ans_pos = texts.iter().position(|t| *t == "continued answer").unwrap();
        assert!(user_pos < ans_pos);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_subagents_with_parent_session_id_stay_separate() {
        let dir = std::env::temp_dir().join(format!("hisyocode-subagents-{}", std::process::id()));
        let project = dir.join("project");
        let subagents = project.join("parent-s").join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        let parent = write_jsonl(
            &project,
            "parent-s.jsonl",
            "{\"type\":\"user\",\"sessionId\":\"parent-s\",\"uuid\":\"p1\",\"timestamp\":\"2026-09-20T10:00:00Z\",\"cwd\":\"/proj\",\"message\":{\"role\":\"user\",\"content\":\"parent task\"}}\n",
        );
        let child_line = |id: &str, uuid: &str| format!(
            "{{\"parentUuid\":null,\"isSidechain\":true,\"agentId\":\"{id}\",\"type\":\"user\",\"sessionId\":\"parent-s\",\"uuid\":\"{uuid}\",\"timestamp\":\"2026-09-20T10:00:05Z\",\"cwd\":\"/proj\",\"message\":{{\"role\":\"user\",\"content\":\"child task {id}\"}}}}\n"
        );
        let child1 = write_jsonl(&subagents, "agent-one.jsonl", &child_line("one", "c1"));
        let child2 = write_jsonl(&subagents, "agent-two.jsonl", &child_line("two", "c2"));
        fs::write(child1.with_extension("meta.json"),
            r#"{"agentType":"explorer","description":"Inspect login status","finished":true,"model":"claude-haiku-5-5"}"#).unwrap();
        fs::write(child2.with_extension("meta.json"), r#"{"agentType":"explorer","finished":false}"#).unwrap();
        let now = parse_time(Some(&serde_json::json!("2026-09-20T10:01:00Z"))).unwrap();
        let agents = vec![parent, child1, child2]
            .into_iter()
            .map(|path| parse_jsonl(&path, "claude", now.into(), now.into(), false).unwrap())
            .collect();
        let agents = link_parents(dedupe(agents));
        assert_eq!(agents.len(), 3);
        let parent = agents.iter().find(|a| a.path.ends_with("parent-s.jsonl")).unwrap();
        assert_eq!(parent.chain.len(), 1);
        let children: Vec<_> = agents.iter().filter(|a| a.agent_kind == "サブ").collect();
        assert_eq!(children.len(), 2);
        assert!(children.iter().all(|a| a.parent_id == "parent-s"));
        assert!(children.iter().all(|a| a.chain.len() == 1));
        let sessions: Vec<_> = agents.iter().map(crate::session::from_agent).collect();
        let top: Vec<_> = sessions.iter()
            .filter(|s| crate::subagents::parent(&sessions, s).is_none()).collect();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].title.as_deref(), Some("parent task"));
        let children = crate::subagents::children(&sessions, top[0]);
        assert_eq!(children.len(), 2);
        let finished = children.iter().find(|s| s.id.0 == "agent-one").unwrap();
        assert_eq!(finished.title.as_deref(), Some("Inspect login status"));
        assert_ne!(finished.turns.last().unwrap().status, crate::session::TurnStatus::Running);
        let active = children.iter().find(|s| s.id.0 == "agent-two").unwrap();
        assert_eq!(active.title.as_deref(), Some("child task two"));
        assert_eq!(active.turns.last().unwrap().status, crate::session::TurnStatus::Running);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_tool_result_links_codex_rollout_within_parent_activity() {
        let dir = std::env::temp_dir().join(format!("hisyocode-cross-parent-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let parent = write_jsonl(&dir, "claude.jsonl", r#"{"type":"user","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.050Z","cwd":"/proj","message":{"role":"user","content":"Start a Codex run"}}
{"type":"assistant","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.100Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"codex exec"}}]}}
{"type":"user","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.850Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"thread id: 019d9ae1-9afe-7d92-8d3d-9d372536083a; preexisting thread: 019d9ae1-9afe-7d92-8d3d-9d372536083b; future thread: 019d9ae1-9afe-7d92-8d3d-9d372536083d"}]}]}}
{"type":"assistant","sessionId":"parent-s","timestamp":"2026-09-20T10:00:00.900Z","message":{"role":"assistant","content":"019d9ae1-9afe-7d92-8d3d-9d372536083c"}}
"#);
        let touched = parse_time(Some(&serde_json::json!("2026-09-20T10:00:00.999Z"))).unwrap();
        let mut agents = vec![parse_jsonl(&parent, "claude", touched.into(), touched.into(), false).unwrap()];
        for (suffix, timestamp) in [("a", "200"), ("b", "001"), ("c", "200"), ("d", "950"), ("aa", "200")] {
            let native = format!("019d9ae1-9afe-7d92-8d3d-9d372536083{suffix}");
            let line = serde_json::json!({
                "timestamp": format!("2026-09-20T10:00:00.{timestamp}Z"),
                "type": "session_meta",
                "payload": {"id": native, "cwd": "/proj", "model": "gpt"}
            });
            let path = write_jsonl(&dir, &format!("rollout-{native}.jsonl"), &line.to_string());
            // Real file mtimes are at or after the first event.
            let at = parse_time(line.get("timestamp")).unwrap();
            agents.push(parse_jsonl(&path, "codex", at.into(), at.into(), false).unwrap());
        }
        let agents = link_parents(agents);
        assert_eq!(agents[1].parent_id, "parent-s");
        assert!(agents[2..].iter().all(|a| a.parent_id.is_empty()));
        let _ = fs::remove_dir_all(&dir);
    }

    // hisyocode が送った記録だけを手がかりに、uuid が無くても cwd+本文+時刻で繋ぐ
    #[test]
    fn send_journal_links_continuation() {
        let dir = std::env::temp_dir().join(format!("hisyocode-fork-j-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let root = write_jsonl(
            &dir,
            "root.jsonl",
            concat!(
                r#"{"type":"user","sessionId":"root-s","uuid":"u1","timestamp":"2026-09-24T09:00:00Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"some earlier task"}]}}"#,
                "\n"
            ),
        );
        let fork = write_jsonl(
            &dir,
            "fork.jsonl",
            concat!(
                r#"{"type":"user","sessionId":"fork-s","uuid":"u9","timestamp":"2026-09-24T10:00:10Z","cwd":"/proj","message":{"role":"user","content":[{"type":"text","text":"please continue the work"}]}}"#,
                "\n"
            ),
        );
        let marks = vec![crate::send::SentMark {
            runtime: "claude".into(),
            session_id: "root-s".into(),
            cwd: "/proj".into(),
            text: "please continue the work".into(),
            at: parse_time(Some(&serde_json::json!("2026-09-24T10:00:00Z"))).unwrap(),
        }];
        let t_root = parse_time(Some(&serde_json::json!("2026-09-24T09:00:30Z"))).unwrap();
        let t_fork = parse_time(Some(&serde_json::json!("2026-09-24T10:00:30Z"))).unwrap();
        let mut agents = vec![
            parse_jsonl(&root, "claude", t_root.into(), 1, false).unwrap(),
            parse_jsonl(&fork, "claude", t_fork.into(), 1, false).unwrap(),
        ];
        link_continuations_inner(&mut agents, &marks);
        assert_eq!(agents[1].continues, "root-s");
        assert_eq!(dedupe(agents).len(), 1);

        // 本文が違う・cwd が違う・元セッション自身、は繋がない
        let other = write_jsonl(
            &dir,
            "other.jsonl",
            concat!(
                r#"{"type":"user","sessionId":"other-s","uuid":"u8","timestamp":"2026-09-24T10:00:10Z","cwd":"/elsewhere","message":{"role":"user","content":[{"type":"text","text":"please continue the work"}]}}"#,
                "\n"
            ),
        );
        let mut v = vec![
            parse_jsonl(&root, "claude", t_root.into(), 1, false).unwrap(),
            parse_jsonl(&other, "claude", t_fork.into(), 1, false).unwrap(),
        ];
        link_continuations_inner(&mut v, &marks);
        assert!(v[1].continues.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_subset_waits_for_the_shared_scan_cache() {
        let dir = std::env::temp_dir().join(format!("hisyocode-scan-contention-{}", std::process::id()));
        let roots = ["first", "second"].map(|name| ScanRoot {
            path: dir.join(name),
            runtime: "claude".into(),
            kind: "jsonl".into(),
        });
        let write = |root: &ScanRoot, id: &str| {
            fs::create_dir_all(&root.path).unwrap();
            let log = serde_json::json!({
                "type": "user", "sessionId": id,
                "message": {"role": "user", "content": format!("prompt {id}")},
            });
            write_jsonl(&root.path, &format!("{id}.jsonl"), &log.to_string())
        };
        let first = write(&roots[0], "first");
        write(&roots[1], "second");
        let all_paths = roots.iter().map(|root| root.path.clone()).collect();
        let claude = ClaudeStatuses::new(Instant::now());
        let mut snapshot = ScanSnapshot::default();
        assert_eq!(snapshot.collect(&roots, &all_paths, usize::MAX, &claude).len(), 2);
        fs::remove_file(first).unwrap();
        write(&roots[0], "replacement");

        std::thread::scope(|scope| {
            let cache_in_use = SCANNING.lock().unwrap();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (scan_tx, scan_rx) = std::sync::mpsc::channel();
            let selected = HashSet::from([roots[0].path.clone()]);
            let roots = &roots;
            scope.spawn(move || {
                ready_tx.send(()).unwrap();
                let agents = snapshot.collect(roots, &selected, usize::MAX, &claude);
                scan_tx.send(agents).unwrap();
            });
            ready_rx.recv().unwrap();
            let early = scan_rx.recv_timeout(Duration::from_millis(100));
            drop(cache_in_use);
            assert!(matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
            let ids: HashSet<_> = scan_rx.recv_timeout(Duration::from_secs(5)).unwrap()
                .into_iter().map(|agent| agent.session_id).collect();
            assert_eq!(ids, HashSet::from(["replacement".to_owned(), "second".to_owned()]));
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn claude_session_records_override_status_only_for_live_processes() {
        let home = std::env::temp_dir().join("claude-record-status");
        let projects = home.join(".claude/projects");
        let sessions = home.join(".claude/sessions");
        let proc_root = home.join("proc");
        fs::create_dir_all(&projects).unwrap();
        fs::create_dir_all(&sessions).unwrap();

        let now = now_ms();
        let old = now - WAITING_MS - 1;
        for (pid, id, record_status, proc_start, modified, expected) in [
            (101, "busy", "busy", "4321", old, "running"),
            (102, "idle", "idle", "4321", now, "idle"),
            (103, "reused-pid", "busy", "1234", old, "idle"),
            (104, "dead-pid", "busy", "4321", old, "idle"),
            (105, "shell", "shell", "4321", now, "running"),
        ] {
            let record = serde_json::json!({
                "pid": pid, "sessionId": id, "procStart": proc_start, "status": record_status,
            });
            fs::write(sessions.join(format!("{pid}.json")), record.to_string()).unwrap();
            if id != "dead-pid" {
                let proc = proc_root.join(pid.to_string());
                fs::create_dir_all(&proc).unwrap();
                let stat = format!("{pid} (claude) code) S {} 4321 0\n", "0 ".repeat(18));
                fs::write(proc.join("stat"), stat).unwrap();
            }
            let log = serde_json::json!({
                "type": "user", "sessionId": id, "cwd": "/proj",
                "message": {"role": "user", "content": "a prompt"},
            });
            let path = write_jsonl(&projects, &format!("{id}.jsonl"), &log.to_string());
            let mut agent = parse_jsonl(&path, "claude", modified, now, false).unwrap();
            let mut records = ClaudeSessions { proc_root: Some(proc_root.clone()), ..ClaudeSessions::default() };
            records.reload(&sessions, true);
            let statuses = records.effective_statuses();
            if let Some(status) = statuses.get(&agent.session_id) {
                apply_claude_status(&mut agent, *status);
            }
            assert_eq!(agent.status, expected, "{id}");
            if id == "idle" {
                agent.permit.kind = "input".into();
                apply_claude_status(&mut agent, ClaudeStatus::Idle);
                assert_eq!(agent.status, "waiting");
            }
        }
    }

    #[test]
    fn collect_fixture_home_warns_and_retains_old_agents() {
        // Collection uses only files created inside the process temporary HOME.
        // keep=0 is the isolated test configuration default: old idle sessions remain visible.
        assert_eq!(keep_ms(), 0);
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path();
        let projects = home.join(".claude/projects/fixture-project");
        fs::create_dir_all(&projects).unwrap();
        let old_at = now_ms().saturating_sub(48 * 60 * 60 * 1000) as u64;
        let log = serde_json::json!({
            "type": "user",
            "sessionId": "fixture-old-session",
            "uuid": "fixture-old-event",
            "timestamp": old_at,
            "cwd": "/fixture/project",
            "message": {"role": "user", "content": "fixture prompt"}
        });
        let old_path = projects.join("fixture-old-session.jsonl");
        fs::write(&old_path, format!("{log}\n")).unwrap();
        fs::File::options()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(old_at))
            .unwrap();
        let newer_log = serde_json::json!({
            "type": "user",
            "sessionId": "fixture-newer-session",
            "uuid": "fixture-newer-event",
            "timestamp": old_at + 5_000,
            "cwd": "/fixture/project",
            "message": {"role": "user", "content": "newer fixture prompt"}
        });
        let newer_path = projects.join("fixture-newer-session.jsonl");
        fs::write(&newer_path, format!("{newer_log}\n")).unwrap();
        fs::File::options()
            .write(true)
            .open(&newer_path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(old_at + 5_000))
            .unwrap();

        // An invalid fixture DB exercises scan_devin's pre-open WAL check. The sparse WAL
        // crosses the warning threshold without allocating that amount of disk space.
        let devin_dir = home.join(".local/share/devin/cli");
        fs::create_dir_all(&devin_dir).unwrap();
        let db = devin_dir.join("sessions.db");
        fs::write(&db, b"fixture database").unwrap();
        fs::File::create(wal_path(&db))
            .unwrap()
            .set_len(512 * 1024 * 1024 + 1)
            .unwrap();

        let roots = [
            ScanRoot {
                path: home.join(".claude/projects"),
                runtime: "claude".into(),
                kind: "jsonl".into(),
            },
            ScanRoot {
                path: devin_dir,
                runtime: "devin".into(),
                kind: "devin-db".into(),
            },
        ];
        let changed = roots.iter().map(|root| root.path.clone()).collect();
        // Hold the same lock as the public collection path through the warning assertion,
        // so another test cannot clear the shared warning state in between.
        let _scan = SCANNING.lock().unwrap_or_else(|error| error.into_inner());
        let agents = ScanSnapshot::default().collect_locked(
            &roots,
            &changed,
            FIRST_PARSE,
            &ClaudeStatuses::new(Instant::now()),
            false,
        );
        assert_eq!(agents.len(), 2, "both isolated session fixtures should be collected");
        let old = agents
            .iter()
            .find(|agent| agent.session_id == "fixture-old-session")
            .unwrap();
        let newer = agents
            .iter()
            .find(|agent| agent.session_id == "fixture-newer-session")
            .unwrap();
        assert!(now_ms().saturating_sub(old.last_beat_at as u128) > 86_400_000);
        assert!(newer.last_beat_at > old.last_beat_at);
        assert!(agents.windows(2).any(|w| w[0].last_beat_at > w[1].last_beat_at));
        assert!(
            warnings().iter().any(|warning| warning.contains("WAL")),
            "oversized fixture WAL did not produce a scan warning"
        );
        for w in agents.windows(2) {
            let (a, b) = (&w[0], &w[1]);
            assert!(
                status_rank(&a.status) < status_rank(&b.status)
                    || (status_rank(&a.status) == status_rank(&b.status)
                        && a.last_beat_at >= b.last_beat_at),
                "sort broken: {} {} -> {} {}",
                a.status,
                a.last_beat_at,
                b.status,
                b.last_beat_at
            );
        }
        for agent in &agents {
            assert!(!agent.id.is_empty());
            assert!(agent.chain.len() <= 8, "runaway chain on {}", agent.id);
        }
    }

    #[test]
    fn owned_opencode_usage_reads_only_the_recorded_session_and_turn() {
        use crate::agent::{AgentEvent, ThreadEvent, ThreadId, TurnOutcome};
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE message (session_id TEXT, time_created INT, data TEXT);",
        ).unwrap();
        for (id, at, input) in [
            ("ses_owned", 15u64, 7), ("ses_owned", 25, 100), ("ses_other", 15, 1000),
        ] {
            conn.execute("INSERT INTO message VALUES (?1, ?2, ?3)", rusqlite::params![
                id, at, serde_json::json!({"role":"assistant","tokens":{"input":input,"output":3}}).to_string(),
            ]).unwrap();
        }
        let event = |at, event| ThreadEvent {
            thread_id: ThreadId("h-opencode".into()), seq: at, at_ms: at, event,
        };
        let mut session = crate::event_replay::session_from_events("h-opencode", None, &[
            event(1, AgentEvent::Started { native_session_id: "ses_owned".into(), model: "m".into() }),
            event(10, AgentEvent::TurnStarted { turn_id: "t1".into() }),
            event(20, AgentEvent::TurnCompleted { turn_id: "t1".into(), outcome: TurnOutcome::Completed }),
            event(30, AgentEvent::Exited { code: Some(0) }),
        ]);
        opencode_usage_from(&conn, &mut session).unwrap();
        assert_eq!(session.usage.input, 7);
        assert_eq!(session.usage.output, 3);
        assert_eq!(session.turns[0].usage.as_ref(), Some(&session.usage));
        assert_eq!(session.context.unwrap().used, 7);
    }

    #[test]
    fn opencode_db_scans_and_details() {
        let dir = std::env::temp_dir().join(format!("hisyocode-ocdb-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (
              id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, slug TEXT,
              directory TEXT, title TEXT, version TEXT,
              time_created INTEGER, time_updated INTEGER, time_archived INTEGER,
              model TEXT, tokens_input INTEGER, tokens_output INTEGER,
              tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
             CREATE TABLE message (
              id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
              time_updated INTEGER, data TEXT);
             CREATE TABLE part (
              id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
              time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
        let now = now_ms() as i64;
        conn.execute(
            "INSERT INTO session (id,project_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read) \
             VALUES ('ses_main','p','neon-island','/proj/x','SEO改善点のIssue一括作成','1',?1,?1,'kimi',1000,200,300)",
            [now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session (id,project_id,parent_id,slug,directory,title,version,time_created,time_updated,model,tokens_input,tokens_output,tokens_cache_read) \
             VALUES ('ses_sub','p','ses_main','quiet-otter','/proj/x','調査 (@general subagent)','1',?1,?1,'kimi',10,5,0)",
            [now],
        )
        .unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO message VALUES ('m1','ses_main',{now},{now},'{{\"role\":\"user\"}}');
             INSERT INTO message VALUES ('m2','ses_main',{},{},'{{\"role\":\"assistant\"}}');
             INSERT INTO part VALUES
              ('p1','m1','ses_main',{},{},'{{\"type\":\"text\",\"text\":\"調べて\"}}'),
              ('p2','m2','ses_main',{},{},'{{\"type\":\"reasoning\",\"text\":\"まず考える\"}}'),
              ('p3','m2','ses_main',{},{},'{{\"type\":\"tool\",\"tool\":\"bash\",\"state\":{{\"input\":{{\"command\":\"ls -la\"}}}}}}'),
              ('p4','m2','ses_main',{},{},'{{\"type\":\"text\",\"text\":\"結果です\"}}');",
            now + 1, now + 1, now + 1, now + 1, now + 2, now + 2, now + 3, now + 3, now + 4, now + 4
        ))
        .unwrap();
        drop(conn);
        let agents = scan_opencode_db(&db, now_ms(), false).unwrap();
        assert_eq!(agents.len(), 2);
        let main = agents.iter().find(|a| a.session_id == "ses_main").unwrap();
        assert_eq!(main.name, "SEO改善点のIssue一括作成");
        assert_eq!(main.cwd, "/proj/x");
        assert_eq!(main.tokens_in, 1000);
        assert_eq!(main.tokens_out, 200);
        let sub = agents.iter().find(|a| a.session_id == "ses_sub").unwrap();
        assert_eq!(sub.parent_id, "ses_main");
        assert_eq!(sub.agent_kind, "サブ");
        let mut det = main.clone();
        let sessions: Vec<_> = link_parents(agents.clone()).iter().map(crate::session::from_agent).collect();
        let roots: Vec<_> = sessions.iter().filter(|session| {
            crate::subagents::parent(&sessions, session).is_none()
        }).collect();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].id.0, "ses_main");
        let children = crate::subagents::children(&sessions, roots[0]);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].id.0, "ses_sub");
        opencode_detail(&mut det);
        assert_eq!(det.turns.len(), 2);
        assert_eq!(det.turns[0].role, "user");
        assert_eq!(det.turns[1].text, "結果です");
        assert_eq!(det.turns[1].reasoning, "まず考える");
        assert!(det.logs.iter().any(|l| l.text.contains("bash ls -la")));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opencode_status_uses_recent_unfinished_message_activity() {
        let dir = std::env::temp_dir().join(format!("hisyocode-opencode-status-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER,
                 time_updated INTEGER, data TEXT);
             CREATE TABLE part (message_id TEXT, session_id TEXT, time_created INTEGER,
                 time_updated INTEGER, data TEXT);",
        ).unwrap();
        let now = 1_795_795_256_250_u64;
        let old = now - RUNNING_MS as u64;
        for (id, message_at, part_at, data, expected) in [
            ("stale", old, old, r#"{"role":"assistant","time":{"created":1795795206250}}"#, "idle"),
            ("fresh", old, now - 1, r#"{"role":"assistant","time":{"created":1795795206250}}"#, "running"),
            ("finished", old, now - 1, r#"{"role":"assistant","time":{"completed":1795795256249},"finish":"stop"}"#, "idle"),
        ] {
            // time_updated のメタデータ更新は、古いメッセージを再開しない。
            conn.execute("INSERT INTO session VALUES (?1,?2,?3)", (id, old, now)).unwrap();
            conn.execute("INSERT INTO message VALUES (?1,?1,?2,?2,?3)", (id, message_at, data)).unwrap();
            conn.execute(
                r#"INSERT INTO part VALUES (?1,?1,?2,?3,'{"type":"reasoning"}')"#,
                (id, message_at, part_at),
            ).unwrap();
            let mut agent = scan_opencode_db(&db, now.into(), false).unwrap()
                .into_iter().find(|agent| agent.session_id == id).unwrap();
            assert_eq!(agent.status, expected, "{id}");
            touch_status(&mut agent, now.into());
            assert_eq!(agent.status, expected, "{id} cache hit");
            touch_status(&mut agent, u128::from(part_at) + RUNNING_MS);
            assert_eq!(agent.status, "idle", "{id} expiry");
        }
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn claude_injected_turns_remain_in_history_and_decode_for_display() {
        let notification = "<task-notification><status>completed</status><summary>ls &amp;&amp; echo &gt; &#x41;</summary></task-notification>";
        assert_eq!(injected_user_turn(notification), Some("バックグラウンドの作業が完了"));
        assert!(decode_message_entities(notification).contains("ls && echo > A"));
        assert_eq!(decode_message_entities("&amp;lt; &#39; &unknown;"), "&lt; ' &unknown;");
        assert_eq!(injected_user_turn("<system-reminder>note</system-reminder>"), Some("システムからの通知"));
        assert_eq!(injected_user_turn("<local-command-caveat>note</local-command-caveat>"), Some("ローカルコマンド"));
        assert_eq!(injected_user_turn("<command-name>/context</command-name>"), Some("ローカルコマンド"));
        assert_eq!(injected_user_turn("<system-reminder>note</system-reminder>実際の質問"), None);
        assert_eq!(injected_user_turn("タグ <task-notification> を説明して"), None);
        let dir = std::env::temp_dir().join(format!("hisyocode-claude-notes-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let messages = [notification, "<system-reminder>note</system-reminder>", "実際に送った質問"]
            .into_iter().map(|text| serde_json::json!({
                "type": "user", "sessionId": "claude-notes", "entrypoint": "sdk-cli",
                "timestamp": "2026-11-27T15:44:20Z",
                "message": { "role": "user", "content": [{ "type": "text", "text": text }] }
            }).to_string()).collect::<Vec<_>>().join("\n");
        let path = write_jsonl(&dir, "claude-notes.jsonl", &messages);
        let agent = parse_jsonl(&path, "claude", 1795794260000, 1795794260000, true).unwrap();
        assert!(agent.claude.non_interactive);
        assert_eq!(agent.first_text, "実際に送った質問");
        assert!(agent.turns.iter().any(|turn| turn.text == notification));
        assert!(agent.turns.iter().any(|turn| turn.text == "<system-reminder>note</system-reminder>"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn claude_successful_open_command_adds_only_image_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let command = format!(
            "D={} && cd $D && python3 -c 'subprocess.run(...)' && open gen-C-3.png motion-C-3.gif && ls -l gen-C-3.png motion-C-3.gif",
            dir.path().display(),
        );
        let lines = [
            serde_json::json!({
                "type": "user", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:00Z",
                "cwd": dir.path(), "message": {"role": "user", "content": "画像を作って開く"}
            }),
            serde_json::json!({
                "type": "assistant", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:01Z",
                "cwd": dir.path(), "message": {"role": "assistant", "content": [{
                    "type": "tool_use", "id": "open-ok", "name": "Bash", "input": {"command": command}
                }]}
            }),
            serde_json::json!({
                "type": "user", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:02Z",
                "message": {"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "open-ok",
                    "content": ".rw-r--r-- 1 user staff 1100000 gen-C-3.png\n.rw-r--r-- 1 user staff 826000 motion-C-3.gif",
                    "is_error": false
                }]}
            }),
            serde_json::json!({
                "type": "assistant", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:03Z",
                "cwd": dir.path(), "message": {"role": "assistant", "content": [{
                    "type": "tool_use", "id": "open-failed", "name": "Bash", "input": {"command": command}
                }]}
            }),
            serde_json::json!({
                "type": "user", "sessionId": "open-images", "timestamp": "2026-12-11T08:24:04Z",
                "message": {"role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "open-failed", "content": "failed", "is_error": true
                }]}
            }),
        ]
        .into_iter()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        let path = write_jsonl(dir.path(), "claude-open.jsonl", &lines);
        let agent = parse_jsonl(&path, "claude", 1, 1, true).unwrap();
        let outputs: Vec<_> = agent
            .claude
            .markers
            .iter()
            .flat_map(|marker| marker.items.iter())
            .filter_map(|(_, item)| match item {
                TurnItem::OutputImages { images, tool: true } => Some(images),
                _ => None,
            })
            .flatten()
            .map(|image| image.filename())
            .collect();
        assert_eq!(outputs, ["gen-C-3.png", "motion-C-3.gif"]);
    }

    #[test]
    fn cursor_desktop_discovers_wal_history_and_opens_the_selected_conversation() {
        let home = tempfile::tempdir().unwrap();
        let db = crate::sys::cursor_config_dirs(home.path())[0].join(crate::plugins::CURSOR_DESKTOP_DB);
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let mut writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
        ).unwrap();
        let created = now_ms() as u64;
        let composer = serde_json::json!({
            "name": "DB conversation",
            "createdAt": created - 2,
            "modelConfig": { "modelName": "test-model" },
            "fullConversationHeadersOnly": [
                { "bubbleId": "z-prompt", "type": 1, "createdAt": created },
                { "bubbleId": "missing", "type": 2 },
                { "bubbleId": "a-answer", "type": 2, "createdAt": created - 1 }
            ]
        }).to_string();
        let insert = "INSERT INTO cursorDiskKV VALUES (?1, ?2)";
        for id in ["desktop-only", "duplicate"] {
            writer.execute(insert, (format!("composerData:{id}"), &composer)).unwrap();
        }
        for (key, value) in [
            ("composerData:draft", r#"{"fullConversationHeadersOnly":[]}"#),
            ("composerData:invalid", "{"),
            ("composerData:tool-only", r#"{"fullConversationHeadersOnly":[{"bubbleId":"tool","type":2}]}"#),
            ("bubbleId:tool-only:tool", r#"{"type":2,"text":"","toolFormerData":{}}"#),
            ("bubbleId:desktop-only:a-answer", r#"{"type":2,"text":"answer from DB"}"#),
            ("bubbleId:desktop-only:z-prompt", r#"{"type":1,"text":"prompt from DB"}"#),
            ("bubbleId:duplicate:missing", r#"{"type":2,"text":"another conversation"}"#),
        ] {
            writer.execute(insert, (key, value.as_bytes())).unwrap();
        }
        assert!(wal_path(&db).is_file());
        let pending = writer.transaction().unwrap();
        pending.execute(insert, ("bubbleId:desktop-only:a-answer", r#"{"type":2,"text":"uncommitted answer"}"#)).unwrap();
        let projects = home.path().join(".cursor").join("projects");
        fs::create_dir_all(&projects).unwrap();
        let jsonl = projects.join("duplicate.jsonl");
        fs::write(&jsonl, r#"{"sessionId":"duplicate","type":"user","message":{"role":"user","content":"existing JSONL conversation"}}"#).unwrap();

        let roots: Vec<_> = roots(home.path()).into_iter().filter(|root| root.runtime == "cursor").collect();
        assert!(roots.iter().any(|root| root.kind == "cursor-db" && root.path == db));
        let changed = roots.iter().map(|root| root.path.clone()).collect();
        let _scan = SCANNING.lock().unwrap_or_else(|error| error.into_inner());
        let agents = ScanSnapshot::default().collect_locked(
            &roots, &changed, 8, &ClaudeStatuses::new(Instant::now()), false,
        );
        assert_eq!(agents.len(), 2);
        assert_eq!(agents.iter().find(|agent| agent.session_id == "duplicate").unwrap().path, jsonl.to_string_lossy());
        let listed = agents.iter().find(|agent| agent.session_id == "desktop-only").unwrap();
        assert_eq!(listed.name, "DB conversation");
        assert_eq!(listed.model, "test-model");
        assert_eq!(listed.last_beat_at, created);
        assert!(listed.turns.is_empty());

        let opened = detail(&listed.id).unwrap();
        let messages: Vec<_> = opened.turns.iter().map(|turn| (turn.role.as_str(), turn.text.as_str())).collect();
        assert_eq!(messages, [("user", "prompt from DB"), ("assistant", "answer from DB")]);
        let hits = crate::extra::search("answer from DB".into());
        assert_eq!(hits.iter().map(|hit| &hit.id).collect::<Vec<_>>(), [&listed.id]);
        let session = crate::session::from_agent(&opened);
        assert!(matches!(session.turns[0].items.as_slice(), [TurnItem::UserMessage { .. }, TurnItem::AssistantMessage { .. }]));
        pending.rollback().unwrap();
        let error = open_scan_db(&db).unwrap().execute(insert, ("unexpected", "mutation")).unwrap_err();
        assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::ReadOnly));

        writer.execute("DELETE FROM cursorDiskKV WHERE key = 'composerData:desktop-only'", []).unwrap();
        assert!(detail(&listed.id).is_none());
    }

    #[test]
    fn scanner_copies_only_unc_stores_and_keeps_the_wal_name() {
        let unc = Path::new(r"\\wsl.localhost\Ubuntu\home\a b\db#1.sqlite");
        assert!(is_unc_scan_db(unc));
        assert!(is_unc_scan_db(Path::new(r"\\?\UNC\wsl$\Ubuntu\home\test.db")));
        assert_eq!(wal_path(unc), Path::new(r"\\wsl.localhost\Ubuntu\home\a b\db#1.sqlite-wal"));
        assert!(!is_unc_scan_db(Path::new(r"C:\Users\me\agent.db")));
        assert!(!is_unc_scan_db(Path::new("/home/me/agent.db")));
    }

    #[test]
    fn sqlite_snapshot_reads_uncheckpointed_wal_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("hisyocode-wal-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("with spaces #.db");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE messages (text); INSERT INTO messages VALUES ('latest');").unwrap();
        assert!(wal_path(&path).is_file());
        let (_, snapshot) = copy_scan_db(&path, ScanDbStamp::read(&path).unwrap()).unwrap();
        let copied_dir = snapshot.0.clone();
        let reader = rusqlite::Connection::open_with_flags(
            copied_dir.join("scan.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ).unwrap();
        let text: String = reader.query_row("SELECT text FROM messages", [], |row| row.get(0)).unwrap();
        assert_eq!(text, "latest");
        drop(reader);
        drop(snapshot);
        assert!(!copied_dir.exists());
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sqlite_snapshot_cache_reuses_current_copy_and_replaces_changed_or_removed_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.db");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE items (id INTEGER); INSERT INTO items VALUES (1);",
        ).unwrap();

        let mut cache = ScanDbCache::default();
        let first = cache.snapshot(&path).unwrap();
        assert!(Arc::ptr_eq(&first, &cache.snapshot(&path).unwrap()));
        let query = |snapshot: &ScanDbSnapshot| {
            let reader = rusqlite::Connection::open_with_flags(
                snapshot.0.join("scan.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            ).unwrap();
            reader.query_row("SELECT MAX(id) FROM items", [], |row| row.get::<_, i64>(0)).unwrap()
        };
        assert_eq!(query(&first), 1);

        writer.execute("INSERT INTO items VALUES (2)", []).unwrap();
        let second = cache.snapshot(&path).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(query(&first), 1);
        assert_eq!(query(&second), 2);
        let first_dir = first.0.clone();
        drop(first);
        assert!(!first_dir.exists());

        drop(writer);
        assert!(!wal_path(&path).exists());
        let third = cache.snapshot(&path).unwrap();
        assert!(!Arc::ptr_eq(&second, &third));
        assert!(!wal_path(&third.0.join("scan.db")).exists());
        assert_eq!(query(&third), 2);
        let third_dir = third.0.clone();
        drop(third);
        drop(cache);
        assert!(!third_dir.exists());
    }

    #[test]
    fn codex_exec_rollout_status_expires_and_respects_completion() {
        let dir = std::env::temp_dir().join(format!("hisyocode-codex-status-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let open = r#"{"timestamp":"2026-11-27T15:44:20.253Z","type":"session_meta","payload":{"id":"exec","cwd":"/repo/work","source":"exec","originator":"codex_exec"}}
{"timestamp":"2026-11-27T15:44:21.358Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}
{"timestamp":"2026-11-27T16:00:56.250Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"確認しています"}]}}
"#;
        let path = write_jsonl(&dir, "rollout-exec.jsonl", open);
        let beat = 1_795_795_256_250_u128;
        let mut agent = parse_jsonl(&path, "codex", beat, beat + 1, false).unwrap();
        assert!(agent.codex.non_interactive);
        assert_eq!(agent.status, "running");
        touch_status(&mut agent, beat + RUNNING_MS);
        assert_eq!(agent.status, "idle");
        assert_eq!(parse_jsonl(&path, "codex", beat, beat + RUNNING_MS, false).unwrap().status, "idle");

        // 48 行の一覧先頭の直後に短い完了イベントが来る。
        let padding = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\"}}\n".repeat(45);
        let closed = format!("{open}{padding}{}\n",
            r#"{"timestamp":"2026-11-27T16:00:56.251Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}}"#);
        fs::write(&path, closed).unwrap();
        let mut agent = parse_jsonl(&path, "codex", beat + 1, beat + 1, false).unwrap();
        touch_status(&mut agent, beat + 2);
        assert_eq!(agent.status, "idle");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn opencode_detail_reads_fixture_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part (
               id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES ('message-1','fixture-session',?1,'{\"role\":\"user\"}')",
            [now_ms() as i64],
        ).unwrap();
        conn.execute(
            "INSERT INTO part VALUES (
               'part-1','message-1','fixture-session',?1,
               '{\"type\":\"text\",\"text\":\"fixture transcript\"}'
             )",
            [now_ms() as i64],
        ).unwrap();
        drop(conn);

        let mut agent = stub(
            "opencode:fixture",
            "fixture-session",
            "/proj",
            1000,
            "opencode",
            "",
        );
        agent.path = db.to_string_lossy().into_owned();
        opencode_detail(&mut agent);
        assert!(!agent.turns.is_empty());
        assert!(agent
            .turns
            .iter()
            .all(|turn| !turn.text.is_empty() || !turn.reasoning.trim().is_empty()));
        assert!(!agent.logs.is_empty());
    }

    #[test]
    fn devin_detail_reads_fixture_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE message_nodes (row_id INTEGER PRIMARY KEY, session_id TEXT, chat_message TEXT);
             INSERT INTO message_nodes VALUES
               (1,'fixture-session','{\"role\":\"user\",\"content\":\"fixture question\"}'),
               (2,'fixture-session','{\"role\":\"assistant\",\"content\":\"fixture answer\",\"metadata\":{\"created_at\":\"2026-11-29T10:00:00Z\"}}');",
        )
        .unwrap();
        drop(conn);

        let mut agent = stub(
            "devin:fixture",
            "fixture-session",
            "/proj",
            1000,
            "devin",
            "",
        );
        agent.path = db.to_string_lossy().into_owned();
        devin_detail(&mut agent);
        assert!(!agent.turns.is_empty());
        assert!(agent.turns.iter().any(|turn| turn.role == "assistant"));
        assert!(agent
            .turns
            .iter()
            .all(|turn| !turn.id.is_empty() && !turn.text.is_empty()));
        assert!(agent.turns.iter().any(|turn| turn.at > 0));
    }

    #[test]
    fn unrelated_agents_stay_separate() {
        let a = stub("m1", "s1", "/proj", 1000, "gpt", "");
        let b = stub("m2", "s2", "/proj", 2000, "gpt", "");
        assert_eq!(dedupe(vec![a, b]).len(), 2);
    }

    #[test]
    fn explicit_parent_thread_wins() {
        let agents = link_parents(vec![
            stub("m1", "s1", "/proj", 1000, "gpt", ""),
            stub("m2", "s2", "/proj", 2000, "gpt", ""),
            stub("r1", "c1", "/proj", 5000, "codex-auto-review", "s1"),
        ]);
        let r = agents.iter().find(|s| s.id == "r1").unwrap();
        assert_eq!(r.parent_id, "s1");
    }

    #[test]
    fn main_codex_in_same_cwd_is_not_sub() {
        let agents = link_parents(vec![
            stub("sample-app", "s1", "/Users/x/sample-app", 1000, "gpt-5.4", ""),
            stub("sample-run", "s2", "/Users/x/sample-app", 2000, "gpt-5.6-sol", "s1"),
        ]);
        let run = agents.iter().find(|s| s.id == "sample-run").unwrap();
        assert!(run.parent_id.is_empty(), "{}", run.parent_id);
        assert!(run.agent_kind.is_empty(), "{}", run.agent_kind);
        let main = agents.iter().find(|s| s.id == "sample-app").unwrap();
        assert!(main.parent_id.is_empty());
    }

    #[test]
    fn codex_native_spawn_keeps_the_logged_parent() {
        let child = list_agent_from(
            "thread-spawn",
            r#"{"timestamp":"2026-09-20T10:00:01Z","type":"session_meta","payload":{"id":"child-c","cwd":"/other","model":"gpt-5.6-sol","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent-c","depth":1,"agent_role":"explorer"}}}}}
"#,
        );
        let parent = stub("main", "parent-c", "/proj", 1, "gpt", "");
        let agents = link_parents(vec![parent, child]);
        assert_eq!(agents[1].agent_kind, "サブ");
        assert_eq!(agents[1].parent_id, "parent-c");
    }

    #[test]
    fn item_parent_id_is_not_session_parent() {
        let s = agent_from(
            "item-parent",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"main-1","cwd":"/Users/x/sample-app","model":"gpt-5.6-sol"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"response_item","payload":{"type":"Message","parent_id":"item-99","text":"hello"}}
{"timestamp":"2026-08-24T00:00:02Z","type":"event_msg","payload":{"type":"agent_message","message":"作業する"}}
"#,
        );
        assert!(s.parent_id.is_empty(), "{}", s.parent_id);
        assert!(s.agent_kind.is_empty(), "{}", s.agent_kind);
        assert_eq!(s.session_id, "main-1");
    }

    #[test]
    fn team_name_is_not_sub() {
        let s = agent_from(
            "team",
            r#"{"timestamp":"2026-08-24T00:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj","model":"gpt-5.6-sol"}}
{"timestamp":"2026-08-24T00:00:01Z","type":"event_msg","payload":{"type":"agent_message","message":"hi","teamName":"sample"}}
"#,
        );
        assert!(s.agent_kind.is_empty(), "{}", s.agent_kind);
        assert!(s.parent_id.is_empty());
    }

    fn list_agent_from(name: &str, lines: &str) -> Agent {
        let p = std::env::temp_dir().join(format!(
            "hisyocode-list-{name}-{}-{}.jsonl",
            std::process::id(),
            now_ms()
        ));
        let mut f = fs::File::create(&p).unwrap();
        f.write_all(lines.as_bytes()).unwrap();
        f.flush().unwrap();
        let s = parse_jsonl(&p, "codex", 1, 1, false).expect("agent");
        let _ = fs::remove_file(&p);
        s
    }

    #[test]
    fn list_scan_reads_model_after_fat_meta() {
        let pad = "x".repeat(20_000);
        let lines = format!(
            "{{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"t1\",\"cwd\":\"/proj\",\"instructions\":\"{pad}\"}}}}\n{{\"timestamp\":\"2026-08-24T00:00:01Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"session_configured\",\"model\":\"gpt-5.6-sol\"}}}}\n{{\"timestamp\":\"2026-08-24T00:00:02Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"hi\"}}}}\n"
        );
        let s = list_agent_from("fat-meta", &lines);
        assert_eq!(s.model, "gpt-5.6-sol");
    }

    #[test]
    fn list_scan_sniffs_model_in_truncated_meta() {
        let pad = "x".repeat(600_000);
        let lines = format!(
            "{{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"t1\",\"model\":\"o3\",\"instructions\":\"{pad}\"}}}}\n{{\"timestamp\":\"2026-08-24T00:00:02Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"hi\"}}}}\n"
        );
        let s = list_agent_from("sniff", &lines);
        assert_eq!(s.model, "o3");
    }

    #[test]
    fn list_scan_reads_turn_context_model() {
        let s = list_agent_from(
            "turn",
            "{\"timestamp\":\"2026-08-24T00:00:00Z\",\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/proj\",\"model\":\"gpt-5.2\"}}\n{\"timestamp\":\"2026-08-24T00:00:01Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"message\":\"ok\"}}\n",
        );
        assert_eq!(s.model, "gpt-5.2");
    }

    #[test]
    fn toml_model_skips_provider() {
        assert_eq!(
            parse_toml_model("model_provider = \"openai\"\nmodel = \"gpt-5.2\"\n"),
            "gpt-5.2"
        );
        assert_eq!(parse_toml_model("model_reasoning_effort = \"high\"\n"), "");
    }

    #[test]
    fn name_is_first_user_not_last_nudge() {
        let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/Users/x/hisyocode"}}
{"timestamp":"2026-08-24T13:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Slack を OAuth でつなぐ"}}
{"timestamp":"2026-08-24T13:02:00Z","type":"event_msg","payload":{"type":"agent_message","message":"やります"}}
{"timestamp":"2026-08-24T13:10:00Z","type":"event_msg","payload":{"type":"user_message","message":"早くやれや時間の無駄"}}
"#;
        let s = agent_from("name-first", lines);
        assert_eq!(s.name, "Slack を OAuth でつなぐ");
        assert!(s.task.contains("早くやれ") || s.last_event.contains("早くやれ"));
    }

    #[test]
    fn list_name_ignores_tail_nudge() {
        let mut lines = String::from(
            "{\"timestamp\":\"2026-08-24T13:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"t1\",\"cwd\":\"/Users/x/hisyocode\"}}\n{\"timestamp\":\"2026-08-24T13:00:01Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"市況に銘柄を足せるようにする\"}}\n",
        );
        for i in 0..80 {
            lines.push_str(&format!(
                "{{\"timestamp\":\"2026-08-24T13:01:{i:02}Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"作業{i}\"}}}}\n"
            ));
        }
        lines.push_str("{\"timestamp\":\"2026-08-24T13:10:00Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"早くやれや時間の無駄\"}}\n");
        let s = list_agent_from("name-tail", &lines);
        assert_eq!(s.name, "市況に銘柄を足せるようにする");
        assert!(!s.name.contains("早く"));
    }

    #[test]
    fn codex_goal_scan_ignores_ordinary_user_text() {
        let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj"}}
{"timestamp":"2026-08-24T13:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"goal is to finish"}}
"#;
        let agent = agent_from("goal-ordinary-text", lines);
        assert!(crate::session::from_agent(&agent).goal.is_none());
    }

    #[test]
    fn claude_goal_scan_treats_pause_as_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_jsonl(dir.path(), "claude.jsonl", r#"{"type":"user","sessionId":"t1","timestamp":"2026-08-24T13:00:00Z","cwd":"/proj","message":{"role":"user","content":"/goal ship the recap"}}
"#);
        let scan_goal = || parse_jsonl(&path, "claude", 1, 1, true).unwrap().goal;
        assert_eq!(scan_goal(), "ship the recap");
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{}", r#"{"type":"user","sessionId":"t1","timestamp":"2026-08-24T13:00:01Z","cwd":"/proj","message":{"role":"user","content":"/goal pause"}}"#).unwrap();
        assert!(scan_goal().is_empty());
    }

    #[test]
    fn codex_goal_scan_keeps_progress_and_applies_commands_and_clear() {
        use crate::session::{from_agent, GoalStatus, ThreadGoal};
        let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj"}}
{"timestamp":"2026-08-24T13:00:02Z","type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":"ship the recap","status":"active","tokensUsed":250,"tokenBudget":1000,"timeUsedSeconds":20}}}
"#;
        let ordinary = r#"{"timestamp":"2026-08-24T13:00:03Z","type":"event_msg","payload":{"type":"user_message","message":"goal is to finish"}}
"#;
        let repeated = r#"{"timestamp":"2026-08-24T13:00:04Z","type":"event_msg","payload":{"type":"user_message","message":"/goal ship the recap"}}
"#;
        let active = ThreadGoal {
            objective: "ship the recap".into(), status: GoalStatus::Active,
            tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
        };
        let s = agent_from("goal-progress-with-chat", &format!("{lines}{ordinary}"));
        assert_eq!(from_agent(&s).goal.as_ref(), Some(&active));
        let s = agent_from("goal-progress-with-repeat", &format!("{lines}{ordinary}{repeated}"));
        assert_eq!(from_agent(&s).goal.as_ref(), Some(&active));
        let commands = r#"{"timestamp":"2026-08-24T13:00:05Z","type":"event_msg","payload":{"type":"user_message","message":"/goal pause"}}
"#;
        let s = agent_from("goal-progress", &format!("{lines}{ordinary}{repeated}{commands}"));
        assert_eq!(s.goal, "停止 · ship the recap");
        assert_eq!(from_agent(&s).goal, Some(ThreadGoal {
            objective: "ship the recap".into(), status: GoalStatus::Paused,
            tokens_used: 250, token_budget: Some(1000), time_used_seconds: 20,
        }));
        let cleared = r#"{"timestamp":"2026-08-24T13:00:06Z","type":"event_msg","payload":{"type":"thread_goal_cleared"}}
"#;
        let s = agent_from("goal-cleared", &format!("{lines}{commands}{cleared}"));
        assert!(s.goal.is_empty());
        assert!(from_agent(&s).goal.is_none());
    }

    #[test]
    fn name_uses_goal_over_nudge() {
        let lines = r#"{"timestamp":"2026-08-24T13:00:00Z","type":"session_meta","payload":{"id":"t1","cwd":"/proj"}}
{"timestamp":"2026-08-24T13:00:02Z","type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":"ウィジェットを直す","status":"active"}}}
{"timestamp":"2026-08-24T13:10:00Z","type":"event_msg","payload":{"type":"user_message","message":"早くやれや時間の無駄"}}
"#;
        let s = agent_from("name-goal", lines);
        assert_eq!(s.name, "ウィジェットを直す");
    }

    #[test]
    fn devin_titles_strip_hisyocode_wrappers_in_listing() {
        let now = now_ms();
        let cut = "<hisyocode_project> hisyocode のプロジェクトの指示です。このスレッドのこれから先のすべての依頼に適用してください。 後の依頼に <...";
        let closed = "<hisyocode_project>指示</hisyocode_project>題名";
        let agents = devin_build_agents(
            [cut, closed]
                .into_iter()
                .enumerate()
                .map(|(i, title)| DevinRow {
                    id: format!("fixture-{i}"),
                    cwd: format!("/proj/fixture-{i}"),
                    model: String::new(),
                    created: now as u64,
                    beat: now as u64,
                    title: title.into(),
                    hidden: false,
                    tokens: Some((0, 0, 0)),
                    last_msg: None,
                })
                .collect(),
            now as u128,
            &HashSet::new(),
            &HashMap::new(),
            Path::new("fixture.db"),
            |_| ((0, 0, 0), String::new()),
        )
        .unwrap();
        assert_eq!(agents[0].name, "fixture-0");
        assert_eq!(agents[1].name, "題名");
        assert!(agents.iter().all(|agent| !agent.name.contains("hisyocode_")));
    }

    #[test]
    fn devin_db_scans_sessions() {
        let dir = std::env::temp_dir().join(format!("hisyocode-devin-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("sessions.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
              id TEXT PRIMARY KEY, working_directory TEXT NOT NULL, backend_type TEXT NOT NULL,
              model TEXT NOT NULL, agent_mode TEXT NOT NULL, created_at INTEGER NOT NULL,
              last_activity_at INTEGER NOT NULL, title TEXT, hidden INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE message_nodes (
              row_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
              node_id INTEGER NOT NULL, parent_node_id INTEGER, chat_message TEXT NOT NULL,
              created_at INTEGER NOT NULL);",
        )
        .unwrap();
        let now = now_ms() as i64 / 1000;
        conn.execute(
            "INSERT INTO sessions VALUES ('s-main','/proj/hisyocode','windsurf','swe-2-high','bypass',?1,?2,'エージェントを増やす',0)",
            rusqlite::params![now - 60, now - 5],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES ('s-sub','/tmp/sub-x','windsurf','swe-2-high','normal',?1,?2,'<role-instructions> Deterministic worker </role-inst',0)",
            rusqlite::params![now - 30, now - 5],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES ('s-hid','/proj/x','windsurf','','bypass',?1,?2,'隠し',1)",
            rusqlite::params![now - 30, now - 5],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_nodes (session_id,node_id,chat_message,created_at) VALUES \
             ('s-main',1,'{\"role\":\"user\",\"content\":\"エージェントを増やして\"}',?1),\
             ('s-main',2,'{\"role\":\"assistant\",\"content\":\"\",\"metadata\":{\"metrics\":{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_tokens\":50},\"extensions\":{\"chisel/tool_call_content\":{\"a\":{\"title\":\"Ran cargo test\"}}}}}',?1)",
            [now],
        )
        .unwrap();
        drop(conn);
        let agents = scan_devin_db(&db, now_ms()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(agents.len(), 2);
        let main = agents.iter().find(|s| s.id == "devin:s-main").unwrap();
        assert_eq!(main.runtime, "devin");
        assert_eq!(main.name, "エージェントを増やす");
        assert_eq!(main.slug, "hisyocode");
        assert_eq!(main.status, "running");
        assert_eq!(main.tokens_in, 100);
        assert_eq!(main.tokens_out, 20);
        assert_eq!(main.token_stats.cached, 50);
        assert_eq!(main.last_event, "Ran cargo test");
        let sub = agents.iter().find(|s| s.id == "devin:s-sub").unwrap();
        assert_eq!(sub.agent_kind, "サブ");
        assert_eq!(sub.name, "worker");
    }

    #[test]
    fn sai_run_json_scans_agent() {
        let dir = std::env::temp_dir().join(format!("hisyocode-sai-{}", std::process::id()));
        let run_dir = dir.join("repo/.sai/runs/20260917-abc123");
        fs::create_dir_all(&run_dir).unwrap();
        // .sai/runs 直下でない run.json は拾わない
        fs::create_dir_all(dir.join("other")).unwrap();
        fs::write(dir.join("other/run.json"), "{}").unwrap();
        let now = now_ms();
        fs::write(
            run_dir.join("run.json"),
            r#"{"id":"20260917-abc123","status":"completed","task":"認証まわりを直して","cwd":"/work/repo","pid":1,"model":"gpt-5","createdAt":"2026-09-17T10:00:00Z","updatedAt":"2026-09-17T10:05:00Z","result":"直しました"}"#,
        )
        .unwrap();
        let cands = walk_files(&dir, FileKind::SaiRun, now, false);
        assert_eq!(cands.len(), 1);
        let agent = parse_sai_run(&cands[0].path, cands[0].mtime, now).unwrap();
        assert_eq!(agent.id, "sai:20260917-abc123");
        assert_eq!(agent.runtime, "sai");
        assert_eq!(agent.name, "認証まわりを直して");
        assert_eq!(agent.slug, "repo");
        assert_eq!(agent.status, "done");
        assert_eq!(agent.last_event, "直しました");
        assert_eq!(agent.model, "gpt-5");
        assert_eq!(agent.cwd, "/work/repo");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nudge_is_detected() {
        assert!(looks_like_nudge("早くやれや時間の無駄"));
        assert!(looks_like_nudge("まだ？"));
        assert!(!looks_like_nudge("Slack を OAuth でつなぐ"));
    }

    #[test]
    fn walk_keeps_newest_not_first_traversed() -> std::io::Result<()> {
        // 400上限は「新しい順」。アルファベット順で早い古いファイルに
        // 新しいファイルが押し出されないことを確認
        let dir = std::env::temp_dir().join(format!("hisyocode-walk-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let now = now_ms() as u64;
        for i in 0..420 {
            // 古いものを名前順で先頭に、新しいものを末尾に置く
            let (name, age) = if i < 20 {
                (format!("zz-{i:04}"), 0u64) // 新しい(名前は末尾)
            } else {
                (format!("aa-{i:04}"), 3_600_000u64) // 古い(名前は先頭)
            };
            let p = dir.join(format!("{name}.jsonl"));
            fs::write(&p, "{\"type\":\"user\"}\n").unwrap();
            // touch -d は GNU 専用。BSD touch は拒否するので mtime が全部同じになる。
            let mtime = UNIX_EPOCH + std::time::Duration::from_secs((now - age) / 1000);
            std::fs::File::options()
                .write(true)
                .open(&p)?
                .set_modified(mtime)?;
        }
        let cands = walk_files(&dir, FileKind::Jsonl, now_ms(), false);
        let zz = cands.iter().filter(|c| c.path.to_string_lossy().contains("zz-")).count();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(zz, 20, "新しいファイルが400上限の外に落ちた");
        assert_eq!(cands.len(), 400);
        Ok(())
    }

    #[test]
    fn walk_drops_stale_and_keeps_newest_inside_the_window() -> std::io::Result<()> {
        // 実ホームは使わない。walk の窓の外は候補に入らず、窓の中では新しい 400 件が残る。
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-walk-window-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(dir.join("sessions/2026/01")).unwrap();
        let now = now_ms();
        let window = walk_ms();
        let set_mtime = |path: &Path, age_ms: u128| -> std::io::Result<()> {
            let secs = now.saturating_sub(age_ms) / 1000;
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))?;
            Ok(())
        };
        let newest = dir.join("sessions/2026/01/newest.jsonl");
        fs::write(&newest, "{\"type\":\"user\"}\n").unwrap();
        set_mtime(&newest, 1_000)?;
        for i in 0..420 {
            let path = dir.join(format!("sessions/2026/01/old-{i:04}.jsonl"));
            fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
            set_mtime(&path, 60_000 + u128::from(i as u32) * 1_000)?;
        }
        let stale = dir.join("sessions/2026/01/stale.jsonl");
        fs::write(&stale, "{\"type\":\"user\"}\n").unwrap();
        set_mtime(&stale, window.saturating_add(60_000))?;
        // auth.json は jsonl ではないので走査対象外（中身は読まない）
        fs::write(dir.join("auth.json"), b"do-not-read").unwrap();

        let cands = walk_files(&dir, FileKind::Jsonl, now, false);
        assert!(
            cands.iter().any(|c| c.path == newest),
            "窓の中の最新ファイルが400上限の外に落ちた"
        );
        assert!(
            cands.iter().all(|c| c.path != stale),
            "walk の窓より古いファイルが候補に残った"
        );
        assert_eq!(cands.len(), 400);
        assert!(cands.iter().all(|c| c.path.extension().and_then(|e| e.to_str()) == Some("jsonl")));
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn idle_cap_does_not_hide_other_runtimes() {
        // 1ランタイムの idle が上限を超えても、他ランタイムの idle は残る
        let now = now_ms() as u64;
        let mk = |rt: &str, i: usize| Agent {
            id: format!("{rt}:{i}"),
            runtime: rt.into(),
            status: "idle".into(),
            last_beat_at: now.saturating_sub(i as u64 * 60_000),
            ..Default::default()
        };
        let mut agents = Vec::new();
        for i in 0..50 {
            agents.push(mk("devin", i));
        }
        for i in 0..2 {
            agents.push(mk("claude", i));
        }
        let out = prune_idle(agents, now_ms());
        let devin = out.iter().filter(|a| a.runtime == "devin").count();
        let claude = out.iter().filter(|a| a.runtime == "claude").count();
        assert_eq!(claude, 2, "claude の idle が消えた");
        assert!(devin >= 8 && devin <= 40);
    }

    #[test]
    fn urlencoding_decode_never_panics_on_multibyte() {
        // % の直後がマルチバイトだと byte slice が境界を切って panic していた
        let _ = urlencoding_decode("%あ");
        let _ = urlencoding_decode("%");
        let _ = urlencoding_decode("%2");
        let _ = urlencoding_decode("a%zz");
        // UTF-8 の % エンコードは文字化けせず戻る
        assert_eq!(urlencoding_decode("%E3%81%82"), "あ");
        assert_eq!(urlencoding_decode("a%20b"), "a b");
        // user_query の閉じタグが先に来る壊れた入力でも落ちない
        let _ = strip_wrapper("</user_query>先に来る<user_query>中身");
    }

    #[test]
    fn provider_switch_scan_strips_handoff_after_other_wrappers() {
        let wrapped = crate::provider_switch::wrap_handoff_prompt("渡した履歴", "ユーザーの続き");
        let planned = crate::plan_doc::wrap_planning_prompt(&wrapped);
        assert_eq!(strip_wrapper(&planned), "ユーザーの続き");
    }

    #[test]
    fn strip_wrapper_removes_plan_instructions_from_user_text() {
        let user = "時計に秒を出して\nこの形式でお願いします";
        assert_eq!(strip_wrapper(&crate::plan_doc::wrap_planning_prompt(user)), user);
        assert!(strip_wrapper(&crate::plan_doc::wrap_planning_prompt("")).is_empty());
    }

    #[test]
    fn datetime_ms_applies_timezone_offset_and_human_text_keeps_non_json_braces() {
        assert_eq!(
            datetime_ms("2026-01-02T09:00:00+09:00"),
            datetime_ms("2026-01-02T00:00:00Z")
        );
        assert_eq!(
            datetime_ms("2026-01-02T00:00:00-05:00"),
            datetime_ms("2026-01-02T05:00:00Z")
        );
        assert_eq!(human_text("{not json} hello"), "{not json} hello");
    }
    #[test]
    fn opencode_turn_records_keep_priced_assistant_messages_in_the_turn() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
        ).unwrap();
        let rows = [
            ("m0", "ses", 900, r#"{"role":"assistant","modelID":"old","cost":9,"tokens":{"input":9,"output":9,"reasoning":0,"cache":{"read":0,"write":0}}}"#),
            ("m1", "ses", 1_000, r#"{"role":"user"}"#),
            ("m2", "ses", 1_001, r#"{"role":"assistant","modelID":"kimi-k2","providerID":"opencode-go","cost":0.25,"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":40,"write":3}}}"#),
            ("m3", "ses", 1_002, r#"{"role":"assistant","modelID":"free","cost":0,"tokens":{"input":7,"output":1,"reasoning":0,"cache":{"read":0,"write":0}}}"#),
            ("m4", "ses", 1_003, r#"{"role":"assistant","modelID":"failed","cost":0,"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"error":{"name":"APIError"}}"#),
            ("m5", "other", 1_004, r#"{"role":"assistant","modelID":"other","cost":1,"tokens":{"input":1,"output":1}}"#),
        ];
        for (id, session, at, data) in rows {
            conn.execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)",
                rusqlite::params![id, session, at, data],
            ).unwrap();
        }
        let records = opencode_message_records(&conn, "ses", 1_000).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].model, "kimi-k2");
        assert_eq!(
            records[0].usage,
            TokenUsage { input: 100, cached_input: 40, cache_write: 3, output: 20, reasoning: 5 }
        );
        assert_eq!(records[0].cost_usd.as_ref().and_then(serde_json::Number::as_f64), Some(0.25));
        assert_eq!(records[0].request, Some(("m2".into(), String::new())));
        assert_eq!(records[1].model, "free");
        assert_eq!(records[1].cost_usd, None);
    }
}
