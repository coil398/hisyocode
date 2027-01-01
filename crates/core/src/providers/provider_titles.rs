//! Title metadata from provider stores. Conversation text stays in transcript readers.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::OptionalExtension;
use serde_json::Value;

use crate::agent::location::{location_cwd, HostOs, Location};
use crate::providers::provider_paths::ProviderPaths;
use crate::session::{AgentKind, Session};

pub(crate) fn usable(title: &str) -> Option<&str> {
    let title = title.trim();
    (!title.is_empty()
        && !["<hisyocode_project>", "<hisyocode_plan_mode>", "<hisyocode_handoff>"]
            .iter()
            .any(|prefix| title.starts_with(prefix))
        && crate::scan::injected_user_turn(title).is_none())
    .then_some(title)
}

pub(crate) fn opencode_title(title: &str) -> Option<&str> {
    usable(title).filter(|title| {
        // OpenCode initializes the title with an ISO date before its title model replies.
        !["New session - ", "Child session - "].iter().any(|prefix| {
            title
                .strip_prefix(prefix)
                .is_some_and(|date| crate::scan::datetime_ms(date).is_some())
        })
    })
}

#[derive(Default)]
pub(crate) struct ClaudeTitle {
    custom: Option<String>,
    automatic: Option<String>,
    summary: Option<String>,
}

impl ClaudeTitle {
    pub(crate) fn observe(&mut self, value: &Value) {
        let (slot, primary, legacy) = match value["type"].as_str() {
            Some("custom-title") => (&mut self.custom, "customTitle", "title"),
            Some("ai-title") => (&mut self.automatic, "aiTitle", "title"),
            Some("summary") => (&mut self.summary, "summary", "title"),
            _ => return,
        };
        if let Some(title) = value[primary]
            .as_str()
            .or_else(|| value[legacy].as_str())
            .and_then(usable)
        {
            *slot = Some(title.to_owned());
        }
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.custom
            .as_deref()
            .or(self.automatic.as_deref())
            .or(self.summary.as_deref())
    }
}

pub(crate) fn codex_index_dir(path: &Path) -> Option<&Path> {
    path.ancestors().find_map(|dir| {
        matches!(dir.file_name()?.to_str()?, "sessions" | "archived_sessions")
            .then(|| dir.parent())
            .flatten()
    })
}

#[derive(Default)]
struct CodexIndex {
    stamp: Option<(SystemTime, u64)>,
    names: HashMap<String, String>,
}

static CODEX_INDEXES: LazyLock<Mutex<HashMap<PathBuf, CodexIndex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn codex_title(dir: &Path, id: &str) -> Option<String> {
    let path = dir.join("session_index.jsonl");
    let meta = fs::metadata(&path).ok()?;
    let stamp = Some((meta.modified().ok()?, meta.len()));
    let mut indexes = CODEX_INDEXES.lock().ok()?;
    let index = indexes.entry(path.clone()).or_default();
    if index.stamp != stamp {
        let mut names = HashMap::new();
        for line in BufReader::new(File::open(path).ok()?)
            .lines()
            .map_while(Result::ok)
        {
            let Ok(record) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(id) = record["id"].as_str() else {
                continue;
            };
            if let Some(title) = record["thread_name"].as_str().and_then(usable) {
                names.insert(id.to_owned(), title.to_owned());
            } else {
                names.remove(id);
            }
        }
        *index = CodexIndex { stamp, names };
    }
    index.names.get(id).cloned()
}

pub(crate) fn owned_title(home: &Path, session: &Session) -> Option<String> {
    let location = session.location.as_ref().unwrap_or(&Location::Native);
    let paths = ProviderPaths::resolve(home, location).ok()?;
    let id = &session.id.0;
    match &session.agent {
        AgentKind::Claude => {
            let cwd = session.cwd.as_deref().and_then(|cwd| {
                location_cwd(&cwd.to_string_lossy(), location, HostOs::current()).ok()
            });
            let path = crate::agent::claude::transcript_path(
                &paths.claude().join("projects"), cwd.as_deref(), id,
            );
            path.as_deref()
                .and_then(claude_log_title)
                .or_else(|| claude_desktop_title(&paths.home, id))
        }
        AgentKind::Codex => codex_title(paths.codex(), id),
        AgentKind::OpenCode => paths
            .opencode_databases()
            .iter()
            .find_map(|path| {
                let title = database_title(path, "SELECT title FROM session WHERE id=?1", id)?;
                opencode_title(&title).map(str::to_owned)
            })
            .or_else(|| opencode_storage_title(paths.opencode_data(), id)),
        AgentKind::Cursor => {
            let root = paths.home.join(".cursor/projects");
            let store = fs::read_dir(root)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .find_map(|project| {
                    uuid::Uuid::parse_str(id).ok()?;
                    let path = project.path().join(id).join("store.db");
                    database_title(&path, "SELECT value FROM meta WHERE key=?1", "name")
                });
            store.or_else(|| {
                let path = paths
                    .home
                    .join("AppData/Roaming/Cursor/User/globalStorage/state.vscdb");
                database_title(
                    &path,
                    "SELECT json_extract(value,'$.name') FROM cursorDiskKV WHERE key=?1",
                    &format!("composerData:{id}"),
                )
            })
        }
        AgentKind::DeepSeek => None,
        AgentKind::Devin => database_title(
            &paths.home.join(".local/share/devin/cli/sessions.db"),
            "SELECT title FROM sessions WHERE id=?1",
            id,
        ),
        AgentKind::Other(provider)
            if provider.eq_ignore_ascii_case("agy")
                || provider.eq_ignore_ascii_case("antigravity") =>
        {
            let root = paths.home.join(".gemini/antigravity-cli");
            #[cfg(windows)]
            if let Some(titles) = crate::scan::agy_wsl_titles(&root) {
                return usable(titles.get(id)?).map(str::to_owned);
            }
            database_title(
                &root.join("conversation_summaries.db"),
                "SELECT title FROM conversation_summaries WHERE conversation_id=?1",
                id,
            )
        }
        AgentKind::Grok => {
            let dir = paths.home.join(".grok/sessions");
            let direct = matches!(Path::new(id).components().next(), Some(std::path::Component::Normal(name)) if name == id.as_str())
                .then(|| dir.join(id));
            direct.as_deref().and_then(grok_title).or_else(|| {
                let path =
                    crate::scan::transcript_path("grok", id, |path| path.starts_with(&paths.home))?;
                grok_title(path.parent()?)
            })
        }
        _ => None,
    }
}

fn opencode_storage_title(data: &Path, id: &str) -> Option<String> {
    if !matches!(Path::new(id).components().next(), Some(std::path::Component::Normal(name)) if name == id)
    {
        return None;
    }
    let file = format!("{id}.json");
    fs::read_dir(data.join("storage/session"))
        .ok()?
        .filter_map(Result::ok)
        .find_map(|project| {
            let record: Value = serde_json::from_reader(BufReader::new(
                File::open(project.path().join(&file)).ok()?,
            ))
            .ok()?;
            (record["id"].as_str() == Some(id)).then_some(())?;
            record["title"]
                .as_str()
                .and_then(opencode_title)
                .map(str::to_owned)
        })
}

fn database_title(path: &Path, query: &str, id: &str) -> Option<String> {
    let conn = crate::scan::open_scan_db(path).ok()?;
    let title: Option<String> = conn
        .query_row(query, [id], |row| row.get(0))
        .optional()
        .ok()
        .flatten()?;
    title.as_deref().and_then(usable).map(str::to_owned)
}

#[derive(Default)]
struct ClaudeLog {
    identity: (u64, u64),
    modified: Option<SystemTime>,
    len: u64,
    offset: u64,
    title: ClaudeTitle,
}

static CLAUDE_LOGS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<ClaudeLog>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const TITLE_ROW_LIMIT: usize = 256 * 1024;

// 大きな WSL のログは初回だけ現地で絞る。末尾の書きかけの行は次回の追記に含める。
#[cfg(windows)]
fn wsl_claude_title(path: &Path, len: u64) -> Option<(ClaudeTitle, u64)> {
    let (distro, linux) = crate::scan::wsl_linux_path(path)?;
    // LC_ALL=C で length をバイト数にする。最後の行は読み終わった改行の直後の位置。
    let filter = r#"{
        end = offset + length + 1
        if (end > bytes) exit
        offset = end
        if (length < limit && /"type"[[:space:]]*:[[:space:]]*"(custom-title|ai-title|summary)"/) print
    }
    END { printf "%.0f\n", offset }"#;
    let out = crate::agent::location::capture_wsl(&[
        "-d".into(), distro, "--exec".into(), "env".into(), "LC_ALL=C".into(),
        "awk".into(), "-v".into(), format!("bytes={len}"), "-v".into(),
        format!("limit={TITLE_ROW_LIMIT}"), filter.into(), linux,
    ]).ok()?;
    let mut rows = out.strip_suffix(b"\n")?.split(|&b| b == b'\n');
    let offset = std::str::from_utf8(rows.next_back()?).ok()?.parse().ok()?;
    let mut title = ClaudeTitle::default();
    for row in rows {
        if let Ok(value) = serde_json::from_slice::<Value>(row) {
            title.observe(&value);
        }
    }
    Some((title, offset))
}

fn claude_log_title(path: &Path) -> Option<String> {
    let entry = CLAUDE_LOGS.lock().ok()?.entry(path.to_owned()).or_default().clone();
    let mut log = entry.lock().ok()?;
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    // WSL can report a new Windows creation time on every append.
    let identity = crate::event_replay::file_identity(&file, &meta).ok()?;
    let modified = meta.modified().ok();
    if log.identity != identity || meta.len() <= log.len {
        if log.identity == identity && log.modified == modified && log.len == meta.len() {
            return log.title.title().map(str::to_owned);
        }
        *log = ClaudeLog {
            identity,
            ..ClaudeLog::default()
        };
    }
    #[cfg(windows)]
    if log.offset == 0 && meta.len() >= 4 * 1024 * 1024 {
        if let Some((title, offset)) = wsl_claude_title(path, meta.len()) {
            log.title = title;
            log.offset = offset;
            log.len = meta.len();
            log.modified = modified;
            return log.title.title().map(str::to_owned);
        }
    }
    let capacity = meta.len().saturating_sub(log.offset).clamp(8192, 512 * 1024) as usize;
    let mut reader = BufReader::with_capacity(capacity, file);
    reader.seek(SeekFrom::Start(log.offset)).ok()?;
    let mut row = Vec::new();
    while let Ok(1..) = reader.read_until(b'\n', &mut row) {
        if !row.ends_with(b"\n") {
            break;
        }
        if row.len() <= TITLE_ROW_LIMIT
            && std::str::from_utf8(&row).is_ok_and(|line| {
                ["custom-title", "ai-title", "\"summary\""]
                    .iter()
                    .any(|kind| line.contains(kind))
            })
        {
            if let Ok(value) = serde_json::from_slice::<Value>(&row) {
                log.title.observe(&value);
            }
        }
        log.offset += row.len() as u64;
        row.clear();
    }
    log.len = meta.len();
    log.modified = modified;
    log.title.title().map(str::to_owned)
}

struct ClaudeDesktopTitles {
    loaded: Instant,
    stores: [Option<SystemTime>; 2],
    titles: HashMap<String, String>,
}

fn claude_desktop_title(home: &Path, id: &str) -> Option<String> {
    const TTL: Duration = Duration::from_secs(5);
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, ClaudeDesktopTitles>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let root = home.join("AppData/Roaming/Claude");
    let stores = ["claude-code-sessions", "local-agent-mode-sessions"].map(|store| root.join(store));
    let mut cache = CACHE.lock().unwrap();
    let stamp = stores.each_ref().map(|store| fs::metadata(store).ok()?.modified().ok());
    if let Some(index) = cache.get(&root) {
        if index.stores == stamp && index.loaded.elapsed() < TTL {
            return index.titles.get(id).cloned();
        }
    }
    let mut titles = HashMap::new();
    for store in stores {
        for entry in walkdir::WalkDir::new(store).max_depth(3).into_iter().filter_map(Result::ok) {
            if !entry.file_type().is_file() || !entry.file_name().to_str().is_some_and(|name| {
                name.starts_with("local_") && name.ends_with(".json")
            }) {
                continue;
            }
            let Ok(file) = File::open(entry.path()) else { continue };
            let Ok(record) = serde_json::from_reader::<_, Value>(BufReader::new(file)) else { continue };
            let Some(title) = record["title"].as_str().and_then(usable) else { continue };
            for id in ["cliSessionId", "sessionId"].into_iter().filter_map(|key| record[key].as_str()) {
                titles.entry(id.to_owned()).or_insert_with(|| title.to_owned());
            }
        }
    }
    let title = titles.get(id).cloned();
    // In-place writes and changes under nested directories are picked up on expiry.
    cache.insert(root, ClaudeDesktopTitles { loaded: Instant::now(), stores: stamp, titles });
    title
}

fn grok_title(dir: &Path) -> Option<String> {
    let summary: Value = serde_json::from_reader(BufReader::new(
        File::open(dir.join("summary.json")).ok()?,
    ))
    .ok()?;
    grok_summary_title(&summary).map(str::to_owned)
}

pub(crate) fn grok_summary_title(summary: &Value) -> Option<&str> {
    ["/session_summary", "/info/title", "/title", "/summary"]
        .iter()
        .find_map(|key| summary.pointer(key)?.as_str().and_then(usable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_hisyocode_wrappers_in_provider_titles() {
        let titles = [
            "<hisyocode_project> hisyocode のプロジェクトの指示です。このスレッドのこれから先のすべての依頼に適用してください。 後の依頼に <...",
            "<hisyocode_project>指示</hisyocode_project>題名",
            "<hisyocode_plan_mode>計画指示</hisyocode_plan_mode>題名",
            "<hisyocode_handoff>引き継ぎ</hisyocode_handoff>題名",
        ];
        for title in titles {
            assert_eq!(usable(title), None);
        }

        let home = tempfile::tempdir().unwrap();
        let db_path = home.path().join(".local/share/devin/cli/sessions.db");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE sessions (id TEXT, title TEXT);").unwrap();
        for (index, title) in titles.into_iter().enumerate() {
            let id = format!("fixture-{index}");
            conn.execute(
                "INSERT INTO sessions (id, title) VALUES (?1, ?2)",
                rusqlite::params![id, title],
            )
            .unwrap();
            let session = Session {
                goal: None,
                id: crate::session::SessionId(id),
                agent: AgentKind::Devin,
                title: None,
                title_from_provider: false,
                cwd: None,
                location: None,
                git: None,
                parent: None,
                model: crate::session::ModelSelection {
                    model: None,
                    effort: None,
                    service_tier: None,
                    provider: None,
                },
                turns: vec![],
                pending_approvals: vec![],
                usage: crate::session::TokenUsage::default(),
                context: None,
                context_updated_at: None,
                compacting_since: None,
                started_at: None,
                updated_at: None,
            };
            assert_eq!(owned_title(home.path(), &session), None);
        }
    }

    #[test]
    fn claude_desktop_index_preserves_title_priority_and_detects_store_changes() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("AppData/Roaming/Claude");
        let fallback = root.join("local-agent-mode-sessions");
        fs::create_dir_all(&fallback).unwrap();
        fs::write(
            fallback.join("local_first.json"),
            r#"{"cliSessionId":"cli-id","sessionId":"desktop-id","title":"Fallback"}"#,
        ).unwrap();
        assert_eq!(claude_desktop_title(home.path(), "desktop-id").as_deref(), Some("Fallback"));
        assert_eq!(claude_desktop_title(home.path(), "cli-id").as_deref(), Some("Fallback"));

        let primary = root.join("claude-code-sessions");
        fs::create_dir(&primary).unwrap();
        fs::write(
            primary.join("local_first.json"),
            r#"{"cliSessionId":"cli-id","title":"Preferred"}"#,
        ).unwrap();
        assert_eq!(claude_desktop_title(home.path(), "cli-id").as_deref(), Some("Preferred"));
        assert_eq!(claude_desktop_title(home.path(), "desktop-id").as_deref(), Some("Fallback"));
    }

    #[test]
    fn claude_title_resumes_at_an_unfinished_row_and_resets_on_truncation() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thread.jsonl");
        fs::write(&path, concat!(
            "{\"type\":\"ai-title\",\"aiTitle\":\"先の題\"}\n",
            "{\"type\":\"custom-title\",\"customTitle\":\"書き",
        )).unwrap();
        assert_eq!(claude_log_title(&path).as_deref(), Some("先の題"));
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all("かけの題\"}\n".as_bytes()).unwrap();
        drop(file);
        assert_eq!(claude_log_title(&path).as_deref(), Some("書きかけの題"));
        fs::write(&path, "{\"type\":\"summary\",\"summary\":\"別の題\"}\n").unwrap();
        assert_eq!(claude_log_title(&path).as_deref(), Some("別の題"));
    }

    #[test]
    fn claude_title_resets_when_a_longer_log_replaces_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thread.jsonl");
        let next = dir.path().join("next.jsonl");
        fs::write(&path, "{\"type\":\"custom-title\",\"customTitle\":\"旧題\"}\n").unwrap();
        assert_eq!(claude_log_title(&path).as_deref(), Some("旧題"));
        fs::write(&next, "{\"type\":\"ai-title\",\"aiTitle\":\"別の会話の新しい題\"}\n").unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTimesExt;
            let created = fs::metadata(&path).unwrap().created().unwrap();
            fs::OpenOptions::new().write(true).open(&next).unwrap()
                .set_times(fs::FileTimes::new().set_created(created)).unwrap();
        }
        fs::rename(&next, &path).unwrap();
        assert_eq!(claude_log_title(&path).as_deref(), Some("別の会話の新しい題"));
    }

    #[test]
    fn claude_custom_title_wins_over_later_automatic_and_summary_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thread.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"custom-title\",\"customTitle\":\"自分で付けた題\"}\n",
                "{\"type\":\"ai-title\",\"aiTitle\":\"自動タイトル\"}\n",
                "{\"type\":\"summary\",\"summary\":\"概要\"}\n",
            ),
        )
        .unwrap();
        assert_eq!(claude_log_title(&path).as_deref(), Some("自分で付けた題"));
    }

    #[test]
    fn codex_index_uses_the_last_name_and_sees_appends() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session_index.jsonl");
        fs::write(&path, "{\"id\":\"abc\",\"thread_name\":\"最初の名前\"}\n").unwrap();
        assert_eq!(
            codex_title(dir.path(), "abc").as_deref(),
            Some("最初の名前")
        );
        writeln!(
            fs::OpenOptions::new().append(true).open(path).unwrap(),
            "{}",
            serde_json::json!({"id":"abc","thread_name":"更新した名前"})
        )
        .unwrap();
        assert_eq!(
            codex_title(dir.path(), "abc").as_deref(),
            Some("更新した名前")
        );
    }

    #[test]
    fn opencode_default_date_is_not_a_provider_title() {
        assert_eq!(
            opencode_title("New session - 2026-11-30T10:30:00.000Z"),
            None
        );
        assert_eq!(
            opencode_title("Child session - 2026-11-30T10:30:00.000Z"),
            None
        );
        assert_eq!(opencode_title("Rust修正"), Some("Rust修正"));
    }
}
