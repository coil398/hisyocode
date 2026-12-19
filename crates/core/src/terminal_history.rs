//! 端末の会話を、ユーザーが履歴を開いたときに探す。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use crate::agent::location::{self, Location};
use crate::agent::{
    AgentEvent, ItemKind, ItemPhase, ProviderId, ThreadEvent, ThreadId, TurnOutcome,
};
use crate::event_replay::{self, ThreadMeta};
use crate::scan::{self, Agent, ScanSnapshot};
use crate::threads::{self, ThreadKey};

pub const PROVIDERS: &[&str] = &["claude", "codex", "opencode"];

const PREVIEW_MESSAGES: usize = 8;
static IMPORT: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TerminalConversation {
    pub id: String,
    pub native_session_id: String,
    pub provider: ProviderId,
    pub title: String,
    pub cwd: PathBuf,
    pub location: Location,
    pub branch: Option<String>,
    pub model: Option<String>,
    pub updated_at: u64,
    pub source_path: PathBuf,
    pub search_haystack: String,
    pub imported_thread_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewMessage {
    pub role: MessageRole,
    pub text: String,
    pub at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageRole {
    User,
    Assistant,
}

pub fn discover_at(home: &Path) -> Vec<TerminalConversation> {
    let started = Instant::now();
    let roots: Vec<_> = scan::roots(home)
        .into_iter()
        .filter(|root| root.is_provider() && PROVIDERS.contains(&root.runtime.as_str()))
        .collect();
    let owned = imported_threads(home);
    let mut agents = ScanSnapshot::terminal_sessions(&roots);
    agents.sort_by(|a, b| {
        b.last_beat_at
            .cmp(&a.last_beat_at)
            .then_with(|| a.path.cmp(&b.path))
    });
    let candidates = agents.len();
    let mut seen = HashSet::new();
    let mut branches = HashMap::new();
    let mut items = Vec::new();
    for agent in agents {
        if !top_level(&agent) {
            continue;
        }
        let Some((cwd, location)) = work_location(&agent.path, &agent.cwd) else {
            continue;
        };
        if !seen.insert((
            agent.runtime.clone(),
            agent.session_id.clone(),
            location_key(&location),
        )) {
            continue;
        }
        let model = resume_model(&agent);
        let branch = agent.recorded_branch.or_else(|| {
            let path = match &location {
                Location::Native => cwd.clone(),
                Location::Wsl { distro } => {
                    PathBuf::from(location::windows_view(cwd.to_str()?, distro).ok()?)
                }
            };
            branches
                .entry(path.clone())
                .or_insert_with(|| git_branch(&path))
                .clone()
        });
        let imported_thread_id = owned
            .get(&(agent.runtime.clone(), agent.session_id.clone()))
            .cloned();
        let search_haystack = [
            agent.name.as_str(),
            &cwd.to_string_lossy(),
            branch.as_deref().unwrap_or_default(),
            &agent.runtime,
            crate::settings_catalog::provider_label(&agent.runtime),
            &agent.first_text,
            &agent.last_event,
        ]
        .join("\n")
        .to_lowercase();
        items.push(TerminalConversation {
            id: agent.id,
            native_session_id: agent.session_id,
            provider: ProviderId(agent.runtime),
            title: agent.name,
            cwd,
            location,
            branch,
            model,
            updated_at: agent.last_beat_at,
            source_path: PathBuf::from(agent.path),
            search_haystack,
            imported_thread_id,
        });
    }
    items.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    crate::dlog::kv(
        "terminal_history.discover",
        &[
            ("roots", &roots.len().to_string()),
            ("candidates", &candidates.to_string()),
            ("conversations", &items.len().to_string()),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    items
}

fn top_level(agent: &Agent) -> bool {
    !agent.session_id.is_empty()
        && agent.parent_id.is_empty()
        && agent.agent_kind.is_empty()
        && !agent.claude.non_interactive
        && !agent.codex.non_interactive
}

fn resume_model(agent: &Agent) -> Option<String> {
    let model = agent.model.trim();
    if model.is_empty() {
        return None;
    }
    if agent.runtime == "opencode" {
        let provider = agent.provider.trim();
        if provider.is_empty() {
            return None;
        }
        return Some(format!("{provider}/{model}"));
    }
    Some(model.to_owned())
}

fn location_key(location: &Location) -> Option<String> {
    match location {
        Location::Native => None,
        Location::Wsl { distro } => Some(distro.to_ascii_lowercase()),
    }
}

fn work_location(source: &str, cwd: &str) -> Option<(PathBuf, Location)> {
    let distro = location::unc_linux(source)
        .or_else(|| location::unc_linux(cwd))
        .map(|(distro, _)| distro);
    match distro {
        Some(distro) => {
            let location = Location::Wsl { distro };
            let cwd = location::location_cwd(cwd, &location, location::HostOs::Windows).ok()?;
            Some((PathBuf::from(cwd), location))
        }
        None => {
            let cwd = PathBuf::from(cwd);
            cwd.is_absolute().then_some((cwd, Location::Native))
        }
    }
}

fn git_branch(cwd: &Path) -> Option<String> {
    let dot_git = cwd
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let pointer = fs::read_to_string(&dot_git).ok()?;
        dot_git
            .parent()?
            .join(pointer.trim().strip_prefix("gitdir:")?.trim())
    };
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

fn messages(turns: Vec<scan::Turn>) -> Vec<PreviewMessage> {
    turns
        .into_iter()
        .filter_map(|turn| {
            let role = match turn.role.as_str() {
                "user" => MessageRole::User,
                "assistant" => MessageRole::Assistant,
                _ => return None,
            };
            (!turn.text.trim().is_empty()).then_some(PreviewMessage {
                role,
                text: turn.text,
                at: turn.at,
            })
        })
        .collect()
}

fn imported_threads(home: &Path) -> HashMap<(String, String), String> {
    let store = threads::MetaStore::load(home).unwrap_or_default();
    event_replay::list_thread_ids(home)
        .into_iter()
        .filter_map(|thread_id| {
            let meta = event_replay::load_meta(home, &thread_id)?;
            let key = ThreadKey(format!("{}/{}", meta.agent, thread_id));
            if threads::is_deleted(store.threads.get(&key))
                || !crate::events::log_path(home, &thread_id).ok()?.is_file()
            {
                return None;
            }
            let native_id = match meta.native_session_id.filter(|id| !id.is_empty()) {
                Some(id) => id,
                None => event_replay::native_session_id(home, &thread_id)?,
            };
            Some(((meta.agent, native_id), thread_id))
        })
        .collect()
}

pub fn filter(
    items: &[TerminalConversation],
    query: &str,
    provider: Option<ProviderId>,
) -> Vec<usize> {
    let terms: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            if provider
                .as_ref()
                .is_some_and(|provider| provider != &item.provider)
            {
                return None;
            }
            terms
                .iter()
                .all(|term| item.search_haystack.contains(term))
                .then_some(index)
        })
        .collect()
}

pub fn load_preview(item: &TerminalConversation) -> Result<Vec<PreviewMessage>, String> {
    let mut messages = read_messages(item)?;
    messages.drain(..messages.len().saturating_sub(PREVIEW_MESSAGES));
    Ok(messages)
}

fn read_messages(item: &TerminalConversation) -> Result<Vec<PreviewMessage>, String> {
    let source = Agent {
        path: item.source_path.to_string_lossy().into_owned(),
        runtime: item.provider.0.clone(),
        session_id: item.native_session_id.clone(),
        ..Agent::default()
    };
    scan::terminal_detail(source)
        .filter(|source| top_level(source) && source.session_id == item.native_session_id)
        .map(|source| messages(source.turns))
        .filter(|messages| {
            messages
                .iter()
                .any(|message| message.role == MessageRole::User)
        })
        .ok_or_else(|| "端末の会話を読み込めませんでした".to_owned())
}

pub(crate) fn import_conversation(home: &Path, item: &TerminalConversation) -> Result<String, String> {
    let _timer = crate::dlog::slow("terminal_history.import");
    let _guard = IMPORT.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(id) =
        imported_threads(home).remove(&(item.provider.0.clone(), item.native_session_id.clone()))
    {
        crate::dlog::kv("terminal_history.open", &[("thread", &id)]);
        return Ok(id);
    }

    let history = read_messages(item)?;
    let thread = ThreadId(format!("h-{:016x}", uuid::Uuid::new_v4().as_u128() as u64));
    let path = crate::events::log_path(home, &thread.0)?;
    let meta_path = event_replay::meta_path(home, &thread.0)?;
    let meta = ThreadMeta {
        thread_id: thread.0.clone(),
        agent: item.provider.0.clone(),
        cwd: Some(item.cwd.to_string_lossy().into_owned()),
        location: Some(item.location.clone()),
        title: Some(item.title.clone()),
        native_session_id: Some(item.native_session_id.clone()),
        model: item.model.clone(),
        side_session: false,
        account_profile: None,
        parent: None,
    };

    // 保存期間は取り込んだ日から数える。端末での更新時刻は検索結果に表示する。
    let at_ms = crate::storage::now_ms();
    let mut bytes = Vec::new();
    let complete = |turn_id| AgentEvent::TurnCompleted {
        turn_id,
        outcome: TurnOutcome::Completed,
    };
    let mut turn = None;
    let result = (|| {
        let mut seq = 0;
        let mut append = |event| {
            seq += 1;
            serde_json::to_writer(
                &mut bytes,
                &ThreadEvent {
                    thread_id: thread.clone(),
                    seq,
                    at_ms,
                    event,
                },
            )
            .map_err(|error| error.to_string())?;
            bytes.push(b'\n');
            Ok::<(), String>(())
        };
        for (index, message) in history.iter().enumerate() {
            if turn.is_none() || message.role == MessageRole::User {
                if let Some(id) = turn.take() {
                    append(complete(id))?;
                }
                let id = format!("terminal-{index}");
                append(AgentEvent::TurnStarted {
                    turn_id: id.clone(),
                })?;
                turn = Some(id);
            }
            let kind = match message.role {
                MessageRole::User => ItemKind::UserMessage,
                MessageRole::Assistant => ItemKind::AgentMessage,
            };
            append(AgentEvent::Item {
                turn_id: turn.clone().unwrap(),
                item_id: format!("terminal-message-{index}"),
                phase: ItemPhase::Completed,
                kind,
                text: message.text.clone(),
                exit_code: None,
                outcome: None,
            })?;
        }
        append(complete(turn.unwrap()))?;
        event_replay::save_meta(home, &meta)?;
        crate::events::save_atomic(path.parent().ok_or("event log dir missing")?, &path, &bytes)?;
        Ok::<(), String>(())
    })();

    if let Err(error) = result {
        if let Err(error) = fs::remove_file(meta_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::dlog::err("terminal_history.cleanup", &error.to_string());
            }
        }
        crate::dlog::err("terminal_history.import", &error);
        return Err(format!("会話を取り込めませんでした（{error}）"));
    }
    crate::dlog::kv(
        "terminal_history.imported",
        &[
            ("thread", &thread.0),
            ("provider", item.provider.as_str()),
            ("messages", &history.len().to_string()),
        ],
    );
    Ok(thread.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_history(home: &Path, path: &str, rows: &[serde_json::Value]) -> PathBuf {
        let path = home.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = rows
            .iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>();
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn discovers_old_claude_and_codex_conversations_and_filters_them() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("payment-tools");
        let nested = cwd.join("src");
        let git_dir = home.path().join("checkout-meta");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(cwd.join(".git"), "gitdir: ../checkout-meta\n").unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/release/v2\n").unwrap();

        let claude = write_history(
            home.path(),
            ".claude/projects/project/claude-id.jsonl",
            &[
                json!({"type":"user","sessionId":"claude-id","cwd":nested,"gitBranch":"fix/billing","timestamp":"2025-01-01T10:00:00Z","message":{"role":"user","content":"Review billing"}}),
                json!({"type":"assistant","sessionId":"claude-id","timestamp":"2025-01-01T10:00:01Z","message":{"role":"assistant","model":"claude-sonnet","content":[{"type":"text","text":"Found a rounding issue."}]}}),
            ],
        );
        fs::OpenOptions::new()
            .write(true)
            .open(claude)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_740_000_000))
            .unwrap();
        write_history(
            home.path(),
            ".codex/sessions/2025/01/02/rollout.jsonl",
            &[
                json!({"type":"session_meta","timestamp":"2025-01-02T10:00:00Z","payload":{"id":"codex-id","cwd":nested,"title":"Check invoices"}}),
                json!({"type":"event_msg","timestamp":"2025-01-02T10:00:01Z","payload":{"type":"user_message","message":"Find the invoice format"}}),
                json!({"type":"event_msg","timestamp":"2025-01-02T10:00:02Z","payload":{"type":"agent_message","message":"The invoice uses YAML."}}),
            ],
        );
        write_history(
            home.path(),
            ".claude/projects/project/claude-id/subagents/agent-child.jsonl",
            &[
                json!({"type":"user","sessionId":"claude-id","cwd":nested,"message":{"role":"user","content":"Subagent work"}}),
            ],
        );
        write_history(
            home.path(),
            ".codex/sessions/2025/01/02/empty.jsonl",
            &[json!({"type":"session_meta","payload":{"id":"empty","cwd":nested}})],
        );

        let items = discover_at(home.path());
        assert_eq!(
            items
                .iter()
                .map(|item| item.native_session_id.as_str())
                .collect::<Vec<_>>(),
            ["codex-id", "claude-id"]
        );
        let [codex, claude] = items.as_slice() else {
            unreachable!()
        };
        assert_eq!(codex.title, "Check invoices");
        assert_eq!(claude.title, "Review billing");
        assert_eq!(codex.cwd, nested);
        assert_eq!(claude.cwd, nested);
        assert_eq!(codex.branch.as_deref(), Some("release/v2"));
        assert_eq!(claude.branch.as_deref(), Some("fix/billing"));
        assert_eq!(
            load_preview(claude)
                .unwrap()
                .iter()
                .map(|message| message.role)
                .collect::<Vec<_>>(),
            [MessageRole::User, MessageRole::Assistant]
        );
        assert!(load_preview(codex)
            .unwrap()
            .iter()
            .any(|message| message.text.contains("YAML")));
        assert_eq!(
            filter(&items, "CHECK payment-tools RELEASE/v2 yaml", None),
            [0]
        );
        assert_eq!(
            filter(&items, "claude CODE rounding fix/billing", None),
            [1]
        );
        assert!(filter(&items, "check billing", None).is_empty());
        assert_eq!(
            filter(&items, "payment-tools", Some(ProviderId("claude".into()))),
            [1]
        );
    }

    #[test]
    fn discovers_opencode_sessions_with_inline_and_split_text() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".local/share/opencode/opencode.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE session_v2 (id TEXT, directory TEXT, title TEXT, time_updated INTEGER, model TEXT);
             CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
             CREATE TABLE session_part (message_id TEXT, type TEXT, ordinal INTEGER, data TEXT);",
        ).unwrap();
        db.execute(
            "INSERT INTO session_v2 VALUES ('ses_terminal', ?1, 'Review schema', 1740000000300, ?2)",
            [home.path().to_str().unwrap(), r#"{"providerID":"anthropic","modelID":"claude-sonnet"}"#],
        )
        .unwrap();
        for (id, role, seq, data) in [
            ("user", "user", 1, json!({"text":"Inspect the schema"})),
            (
                "assistant",
                "assistant",
                2,
                json!({"content":[{"type":"text","text":"Inline response"}]}),
            ),
            ("split", "assistant", 3, json!({"content":[]})),
        ] {
            db.execute(
                "INSERT INTO session_message VALUES (?1, 'ses_terminal', ?2, ?3, 1740000000000 + ?3, ?4)",
                rusqlite::params![id, role, seq, data.to_string()],
            ).unwrap();
        }
        db.execute(
            "INSERT INTO session_part VALUES ('split', 'text', 0, ?1)",
            [json!({"text":"Split response"}).to_string()],
        )
        .unwrap();
        drop(db);

        let items = discover_at(home.path());
        let [item] = items.as_slice() else {
            panic!("expected exactly one OpenCode conversation")
        };
        assert_eq!(item.provider.as_str(), "opencode");
        assert_eq!(item.native_session_id, "ses_terminal");
        assert_eq!(item.title, "Review schema");
        assert_eq!(item.updated_at, 1740000000300);
        assert_eq!(
            load_preview(item)
                .unwrap()
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["Inspect the schema", "Inline response", "Split response"]
        );
        assert_eq!(item.model.as_deref(), Some("anthropic/claude-sonnet"));
        assert_eq!(filter(&items, "inspect split", None), [0]);
        let id = ThreadId(import_conversation(home.path(), item).unwrap());
        let events = crate::events::load(home.path(), id.as_str()).unwrap();
        let meta = event_replay::load_meta(home.path(), id.as_str()).unwrap();
        let session = event_replay::session_from_events(id.as_str(), Some(&meta), &events);
        let (params, _) = event_replay::owned_start_params(
            home.path(),
            &id,
            &session,
            crate::session::PermissionMode::Supervised,
            &Default::default(),
            true,
        )
        .unwrap();
        assert_eq!(params.resume_native_id.as_deref(), Some("ses_terminal"));
        assert_eq!(params.model.as_deref(), Some("anthropic/claude-sonnet"));

        let db = rusqlite::Connection::open(path).unwrap();
        for (model, expected) in [
            (
                json!({"providerID":"openai","id":"gpt"}),
                Some("openai/gpt"),
            ),
            (
                json!({"providerID":"openai","id":"openai/gpt"}),
                Some("openai/openai/gpt"),
            ),
            (
                json!({"providerID":"openrouter","id":"openrouter/auto"}),
                Some("openrouter/openrouter/auto"),
            ),
            (
                json!({"providerID":"nvidia","id":"nvidia/nemotron-3-ultra-550b-a55b"}),
                Some("nvidia/nvidia/nemotron-3-ultra-550b-a55b"),
            ),
            (json!({"providerID":"","id":"gpt"}), None),
        ] {
            db.execute("UPDATE session_v2 SET model=?1", [model.to_string()])
                .unwrap();
            assert_eq!(discover_at(home.path())[0].model.as_deref(), expected);
        }
    }

    #[test]
    fn imports_openrouter_model_with_slash_in_model_id() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".local/share/opencode/opencode.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE session_v2 (id TEXT, directory TEXT, title TEXT, time_updated INTEGER, model TEXT);
             CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
             CREATE TABLE session_part (message_id TEXT, type TEXT, ordinal INTEGER, data TEXT);",
        ).unwrap();
        db.execute(
            "INSERT INTO session_v2 VALUES ('ses_openrouter', ?1, 'OpenRouter model', 1740000000300, ?2)",
            [home.path().to_str().unwrap(), r#"{"providerID":"openrouter","id":"anthropic/claude-sonnet"}"#],
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_message VALUES ('user', 'ses_openrouter', 'user', 1, 1740000000000, ?1)",
            [json!({"text":"Check the model"}).to_string()],
        )
        .unwrap();
        drop(db);

        let items = discover_at(home.path());
        let [item] = items.as_slice() else {
            panic!("expected exactly one OpenCode conversation")
        };
        assert_eq!(item.model.as_deref(), Some("openrouter/anthropic/claude-sonnet"));
        let id = ThreadId(import_conversation(home.path(), item).unwrap());
        let meta = event_replay::load_meta(home.path(), id.as_str()).unwrap();
        assert_eq!(meta.model.as_deref(), Some("openrouter/anthropic/claude-sonnet"));
        let events = crate::events::load(home.path(), id.as_str()).unwrap();
        let session = event_replay::session_from_events(id.as_str(), Some(&meta), &events);
        let (params, _) = event_replay::owned_start_params(
            home.path(),
            &id,
            &session,
            crate::session::PermissionMode::Supervised,
            &Default::default(),
            true,
        )
        .unwrap();
        assert_eq!(params.model.as_deref(), Some("openrouter/anthropic/claude-sonnet"));
    }

    #[test]
    fn discovers_previews_and_reimports_claude_when_later_entrypoint_is_sdk_cli() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let start = home.join("work/start");
        let sub = home.join("work/sub");
        write_history(
            home,
            ".claude/projects/project/claude-sdk-mix.jsonl",
            &[
                json!({"type":"user","sessionId":"claude-sdk-mix","entrypoint":"cli","cwd":start,"timestamp":"2025-01-01T10:00:00Z","message":{"role":"user","content":"Start here"}}),
                json!({"type":"assistant","sessionId":"claude-sdk-mix","entrypoint":"sdk-cli","cwd":sub,"timestamp":"2025-01-01T10:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"Continue here"}]}}),
            ],
        );

        let items = discover_at(home);
        let [item] = items.as_slice() else {
            panic!("expected exactly one Claude conversation")
        };
        assert_eq!(item.cwd, start);
        assert!(load_preview(item)
            .unwrap()
            .iter()
            .any(|message| message.text == "Continue here"));

        let deleted = import_conversation(home, item).unwrap();
        let mut store = threads::MetaStore::load(home).unwrap_or_default();
        store.delete(
            ThreadKey(format!("claude/{deleted}")),
            crate::storage::now_ms(),
        );
        store.save(home).unwrap();

        let items = discover_at(home);
        let [item] = items.as_slice() else {
            panic!("expected deleted Claude conversation to remain discoverable")
        };
        assert_eq!(item.cwd, start);
        assert_eq!(item.imported_thread_id, None);
        let replacement = import_conversation(home, item).unwrap();
        assert_ne!(replacement, deleted);
        assert_eq!(
            discover_at(home)[0].imported_thread_id.as_deref(),
            Some(replacement.as_str())
        );
    }

    #[test]
    fn discovers_and_reads_legacy_opencode_conversation() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".local/share/opencode/opencode.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(
            r#"CREATE TABLE session (id TEXT, directory TEXT, title TEXT, time_updated INTEGER, model TEXT);
               CREATE TABLE message (id TEXT, session_id TEXT, data TEXT);
               CREATE TABLE part (id TEXT, session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
               INSERT INTO message VALUES
                   ('user', 'legacy', '{"role":"user"}'),
                   ('assistant', 'legacy', '{"role":"assistant"}'),
                   ('other', 'unrelated', '{"role":"assistant"}');
               INSERT INTO part VALUES
                   ('a', 'legacy', 'user', 1, '{"type":"text","text":"Legacy prompt"}'),
                   ('b', 'legacy', 'assistant', 2, '{"type":"text","text":"Legacy answer"}'),
                   ('c', 'unrelated', 'other', 3, '{"type":"text","text":"Unrelated answer"}');"#,
        ).unwrap();
        db.execute(
            r#"INSERT INTO session VALUES ('legacy', ?1, 'Legacy conversation', 1740000000300,
                 '{"providerID":"openai","id":"gpt"}')"#,
            [home.path().to_str().unwrap()],
        )
        .unwrap();

        let items = discover_at(home.path());
        assert_eq!(filter(&items, "legacy prompt answer", None), [0]);
        assert!(filter(&items, "unrelated", None).is_empty());
        assert_eq!(items[0].model.as_deref(), Some("openai/gpt"));
        assert_eq!(
            load_preview(&items[0])
                .unwrap()
                .into_iter()
                .map(|message| message.text)
                .collect::<Vec<_>>(),
            ["Legacy prompt", "Legacy answer"]
        );
    }

    fn codex_history(home: &Path) -> TerminalConversation {
        write_history(
            home,
            ".codex/sessions/2025/01/02/rollout.jsonl",
            &[
                json!({"type":"session_meta","payload":{"id":"codex-id","cwd":home}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"Review billing"}}),
            ],
        );
        discover_at(home).pop().unwrap()
    }

    #[test]
    fn deleted_conversation_can_be_imported_again() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let item = codex_history(home);
        let deleted = import_conversation(home, &item).unwrap();
        let mut store = threads::MetaStore::default();
        store.delete(
            ThreadKey(format!("codex/{deleted}")),
            crate::storage::now_ms(),
        );
        store.save(home).unwrap();

        let item = discover_at(home).pop().unwrap();
        assert_eq!(item.imported_thread_id, None);
        let replacement = import_conversation(home, &item).unwrap();
        assert_ne!(replacement, deleted);
        assert_eq!(
            discover_at(home)[0].imported_thread_id.as_deref(),
            Some(replacement.as_str())
        );
        assert!(crate::events::log_path(home, &deleted).unwrap().is_file());
    }

    #[test]
    fn conversation_with_missing_log_can_be_imported_again() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let item = codex_history(home);
        let expired = import_conversation(home, &item).unwrap();
        fs::remove_file(crate::events::log_path(home, &expired).unwrap()).unwrap();
        assert!(event_replay::load_meta(home, &expired).is_some());

        assert_eq!(discover_at(home)[0].imported_thread_id, None);
        let replacement = import_conversation(home, &item).unwrap();
        assert_ne!(replacement, expired);
        assert_eq!(event_replay::list_thread_ids(home), [replacement]);
    }

    #[test]
    fn legacy_started_event_identifies_existing_conversation() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let item = codex_history(home);
        let id = import_conversation(home, &item).unwrap();
        let mut meta = event_replay::load_meta(home, &id).unwrap();
        meta.native_session_id = Some(String::new());
        event_replay::save_meta(home, &meta).unwrap();
        event_replay::append(
            home,
            &ThreadEvent {
                thread_id: ThreadId(id.clone()),
                seq: 4,
                at_ms: crate::storage::now_ms(),
                event: AgentEvent::Started {
                    native_session_id: "codex-id".into(),
                    model: String::new(),
                },
            },
        )
        .unwrap();

        assert_eq!(
            discover_at(home)[0].imported_thread_id.as_deref(),
            Some(id.as_str())
        );
        assert_eq!(import_conversation(home, &item).unwrap(), id);
    }

    #[test]
    fn discovery_skips_exec_and_reads_only_edges_while_import_keeps_all_turns() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        for source in ["exec", "cli"] {
            let mut rows = vec![
                json!({"type":"session_meta","payload":{"id":source,"cwd":home,"source":source}}),
            ];
            for index in 0..510 {
                rows.push(json!({"type":"event_msg","payload":{"type":"user_message","message":format!("Prompt {index}")}}));
                rows.push(json!({"type":"event_msg","payload":{"type":"agent_message","message":format!("Response {index} {}", "a".repeat(if index == 255 { 130_000 } else { 5000 }))}}));
            }
            write_history(
                home,
                &format!(".codex/sessions/2025/01/02/{source}.jsonl"),
                &rows,
            );
        }
        let items = discover_at(home);
        let [item] = items.as_slice() else {
            panic!("expected only the interactive session")
        };
        assert_eq!(item.native_session_id, "cli");
        assert!(!item.search_haystack.contains("response 255"));
        assert!(item.search_haystack.len() < 1000);
        let preview = load_preview(item).unwrap();
        assert!(preview.last().unwrap().text.len() > 5000);
        let id = import_conversation(home, item).unwrap();
        let events = crate::events::load(home, &id).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.event, AgentEvent::TurnStarted { .. }))
                .count(),
            510
        );
        assert!(events.iter().any(|event| matches!(&event.event,
            AgentEvent::Item { text, .. } if text.starts_with("Response 255 ") && text.len() > 130_000)));
    }

    #[test]
    fn imports_history_and_preserves_wsl_resume_parameters_without_duplicates() {
        let home = tempfile::tempdir().unwrap();
        let (cwd, location) = work_location(
            r"\\wsl.localhost\Ubuntu\.claude\projects\thread.jsonl",
            r"\\wsl$\Ubuntu\home\dev\project",
        )
        .unwrap();
        assert_eq!(cwd, Path::new("/home/dev/project"));
        assert_eq!(
            location,
            Location::Wsl {
                distro: "Ubuntu".into()
            }
        );
        write_history(
            home.path(),
            ".claude/projects/project/claude-id.jsonl",
            &[
                json!({"type":"user","sessionId":"claude-id","cwd":home.path(),"timestamp":"2025-01-01T10:00:00Z","message":{"role":"user","content":"Check the build"}}),
                json!({"type":"assistant","sessionId":"claude-id","timestamp":"2025-01-01T10:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"Build completed."}]}}),
            ],
        );
        let mut item = discover_at(home.path()).pop().unwrap();
        item.location = location.clone();
        item.cwd = cwd.clone();
        let thread = ThreadId(import_conversation(home.path(), &item).unwrap());
        assert_eq!(import_conversation(home.path(), &item).unwrap(), thread.0);
        assert_eq!(
            discover_at(home.path())[0].imported_thread_id.as_deref(),
            Some(thread.as_str())
        );
        assert_eq!(
            event_replay::list_thread_ids(home.path()),
            [thread.0.clone()]
        );
        let meta = event_replay::load_meta(home.path(), thread.as_str()).unwrap();
        assert_eq!(meta.agent, "claude");
        assert_eq!(meta.cwd.as_deref(), cwd.to_str());
        assert_eq!(meta.location.as_ref(), Some(&location));
        assert_eq!(meta.native_session_id.as_deref(), Some("claude-id"));
        assert_eq!(
            crate::events::prune(home.path(), crate::storage::now_ms(), Default::default())
                .unwrap(),
            0
        );
        assert!(!event_replay::hide_if_no_prompt(
            home.path(),
            thread.as_str()
        ));
        let session = event_replay::replay(home.path(), thread.as_str()).unwrap();
        assert_eq!(session.turns.len(), 1);
        let items = &session.turns[0].items;
        assert!(items.iter().any(|item| matches!(item, crate::session::TurnItem::UserMessage { text, .. } if text == "Check the build")));
        assert!(items.iter().any(|item| matches!(item, crate::session::TurnItem::AssistantMessage { text, .. } if text == "Build completed.")));
        let (params, _) = event_replay::owned_start_params(
            home.path(),
            &thread,
            &session,
            crate::session::PermissionMode::Supervised,
            &Default::default(),
            true,
        )
        .unwrap();
        assert_eq!(params.resume_native_id.as_deref(), Some("claude-id"));
        assert_eq!(params.location, location);
        assert_eq!(params.cwd, cwd);
        assert_eq!(params.initial_prompt, None);
    }
}
