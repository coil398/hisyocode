//! タイトル。自動抜粋は既定オフ。再生成は起動中のプロバイダーへ依頼する。
//! 外部モデルは直接呼ばない。上書き済みの題は自動では触らない。

use std::fs;
use std::path::Path;

use crate::session::{Session, TurnItem};
use crate::threads::{MetaStore, ThreadKey, Undo};

const TITLE_MAX_CHARS: usize = 80;
const INSTRUCTIONS_FILE: &str = "title-instructions.txt";

/// 最初のユーザー発話からタイトルを抜く。空なら None。
pub fn suggest(session: &Session) -> Option<String> {
    let text = session.turns.iter().find_map(|turn| {
        turn.items.iter().find_map(|item| match item {
            TurnItem::UserMessage { text }
                if !text.trim().is_empty() && crate::scan::injected_user_turn(text).is_none() => Some(text.as_str()),
            _ => None,
        })
    })?;
    from_prompt(text)
}

pub fn from_prompt(text: &str) -> Option<String> {
    let collapsed: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut title: String = collapsed.chars().take(TITLE_MAX_CHARS).collect();
    title = title.trim().to_string();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// `enabled` が false、既にタイトルがある、抜粋が空なら何もしない。
pub fn apply_auto(
    session: &Session,
    store: &mut MetaStore,
    enabled: bool,
    now: u64,
) -> Option<Undo> {
    if !enabled {
        return None;
    }
    let key = ThreadKey::of(session);
    if store
        .threads
        .get(&key)
        .and_then(|meta| meta.title.as_ref())
        .is_some()
    {
        return None;
    }
    if session.title.as_ref().map(|title| !title.trim().is_empty()).unwrap_or(false) {
        return None;
    }
    let title = suggest(session)?;
    Some(store.set_title(key, &title, now))
}


pub fn instructions_path(home: &Path) -> std::path::PathBuf {
    home.join(".hisyocode").join(INSTRUCTIONS_FILE)
}

pub fn load_instructions(home: &Path) -> String {
    fs::read_to_string(instructions_path(home)).unwrap_or_default()
}

pub fn save_instructions(home: &Path, text: &str) -> Result<(), String> {
    let path = instructions_path(home);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = text.trim();
    if text.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    fs::write(path, text).map_err(|e| e.to_string())
}

/// 起動中プロバイダーへ送る依頼文。モデルは呼ばない。
pub fn request_prompt(session: &Session, instructions: &str) -> String {
    let mut lines = vec![
        "今のこの会話の短いタイトルを1行だけ考えてください。記号や説明は付けないでください。".to_string(),
    ];
    let instructions = instructions.trim();
    if !instructions.is_empty() {
        lines.push(format!("指示: {instructions}"));
    }
    if let Some(excerpt) = suggest(session) {
        lines.push(format!("手がかり: {excerpt}"));
    } else if let Some(title) = session.title.as_deref().filter(|item| !item.trim().is_empty()) {
        lines.push(format!("いまの題: {title}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use crate::session::{
        AgentKind, ModelSelection, SessionId, TokenUsage, Turn, TurnStatus,
    };

    fn sample(title: Option<&str>, user: &str) -> Session {
        let session = Session {
            id: SessionId("s".into()),
            agent: AgentKind::Codex,
            title: title.map(|t| t.to_string()),
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
            },
            turns: vec![Turn {
                index: 0,
                status: TurnStatus::Completed,
                started_at: None,
                completed_at: None,
                items: vec![TurnItem::UserMessage {
                    text: user.to_string(),
                }],
                usage: None,
                user_message_sends: Default::default(),
                tool_updates: Default::default(),
                event_ids: Default::default(),
                reported_usage: Vec::new(),
                checkpoint: None,
            }],
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            context_updated_at: None,
            started_at: None,
            updated_at: Some(1),
        };
        session
    }

    #[test]
    fn suggest_collapses_whitespace_and_caps_length() {
        let sess = sample(None, "  hello\n  world  ");
        assert_eq!(suggest(&sess).as_deref(), Some("hello world"));
        let long = "あ".repeat(200);
        let sess = sample(None, &long);
        let title = suggest(&sess).unwrap();
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS);
    }

    #[test]
    fn apply_auto_respects_the_flag_and_existing_titles() {
        let sess = sample(None, "fix typo");
        let mut store = MetaStore::default();
        assert!(apply_auto(&sess, &mut store, false, 1).is_none());
        assert!(store.threads.is_empty());
        apply_auto(&sess, &mut store, true, 2).unwrap();
        assert_eq!(
            store.threads[&ThreadKey::of(&sess)].title.as_deref(),
            Some("fix typo")
        );
        assert!(apply_auto(&sess, &mut store, true, 3).is_none());
        let titled = sample(Some("kept"), "other");
        let mut store = MetaStore::default();
        assert!(apply_auto(&titled, &mut store, true, 4).is_none());
    }

    #[test]
    fn request_prompt_includes_instructions_and_does_not_invent_a_title() {
        let sess = sample(None, "fix typo in parser");
        let prompt = request_prompt(&sess, "日本語で短く");
        assert!(prompt.contains("1行だけ"));
        assert!(prompt.contains("指示: 日本語で短く"));
        assert!(prompt.contains("fix typo in parser"));
        let dir = std::env::temp_dir().join(format!(
            "hisyocode-title-ins-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        save_instructions(&dir, "  短く  ").unwrap();
        assert_eq!(load_instructions(&dir).trim(), "短く");
        save_instructions(&dir, "").unwrap();
        assert!(load_instructions(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
