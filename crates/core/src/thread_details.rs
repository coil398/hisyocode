//! Links and artifacts derived from normalized thread history.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::file_view::is_image;
use crate::session::{CommandEnd, Session, TurnItem};

pub fn browser_url(input: &str) -> Option<String> {
    let input = input.trim();
    if input.is_empty() || input.chars().any(char::is_whitespace) {
        return None;
    }
    let address = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    let url = reqwest::Url::parse(&address).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| address)
}

/// 公式 CLI でその会話を再開するコマンド。作業フォルダーに移ってから呼ぶ形にする。
pub fn resume_command(runtime: &str, session_id: &str, cwd: Option<&Path>, windows_host: bool) -> Option<String> {
    let quote = |text: &str| {
        if !text.is_empty() && text.chars().all(|ch| ch.is_ascii_alphanumeric() || "._-/:".contains(ch)) {
            text.to_owned()
        } else {
            crate::provider_login::shell_quote(text)
        }
    };
    let id = quote(session_id);
    let command = match runtime {
        "claude" => format!("claude --resume {id}"),
        "codex" => format!("codex resume {id}"),
        "opencode" => format!("opencode --session {id}"),
        "cursor" => format!("cursor-agent --resume {id}"),
        _ => return None,
    };
    Some(match cwd {
        Some(cwd) => {
            let cwd = cwd.to_string_lossy();
            if windows_host && !cwd.starts_with('/') {
                format!("cd \"{cwd}\"; {command}")
            } else {
                format!("cd {} && {command}", quote(&cwd))
            }
        }
        None => command,
    })
}

pub fn thread_urls(session: &Session) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut urls = Vec::new();
    for item in session
        .turns
        .iter()
        .rev()
        .flat_map(|turn| turn.items.iter().rev())
    {
        let text = match item {
            TurnItem::AssistantMessage { text }
            | TurnItem::Command {
                output: Some(text), ..
            }
            | TurnItem::OtherTool { name: text } => text,
            _ => continue,
        };
        for (start, _) in text.match_indices("http") {
            let rest = &text[start..];
            if !(rest.starts_with("http://") || rest.starts_with("https://")) {
                continue;
            }
            if text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            {
                continue;
            }
            let end = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '<' | '>' | '`' | '"' | '\'' | '、' | '。' | '）' | '」')
                })
                .unwrap_or(rest.len());
            let mut candidate = rest[..end].trim_end_matches(['.', ',', ';', '!', '?', ':']);
            while let Some(inner) = candidate.strip_suffix(')') {
                if candidate.matches(')').count() <= candidate.matches('(').count() {
                    break;
                }
                candidate = inner;
            }
            if let Some(url) = browser_url(candidate) {
                if seen.insert(url.clone()) {
                    urls.push(url);
                }
            }
        }
    }
    urls
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtifactSource {
    Change,
    Image,
    Attachment,
}

pub fn artifacts(session: &Session) -> BTreeMap<PathBuf, ArtifactSource> {
    let mut paths = BTreeMap::new();
    for item in session.turns.iter().flat_map(|turn| &turn.items) {
        match item {
            TurnItem::FileChange { path, .. } if !path.as_os_str().is_empty() => {
                paths.insert(path.clone(), ArtifactSource::Change);
            }
            TurnItem::Attachment { path } => {
                paths.insert(path.clone(), ArtifactSource::Attachment);
            }
            TurnItem::UserMessage { text } => {
                let mut attachment_section = false;
                for line in text.lines() {
                    if matches!(line, "添付:" | "添付画像:") {
                        attachment_section = true;
                    } else if attachment_section {
                        let path = Path::new(line);
                        attachment_section =
                            path.has_root() || line.as_bytes().get(1) == Some(&b':');
                        if attachment_section {
                            paths.insert(path.to_path_buf(), ArtifactSource::Attachment);
                        }
                    }
                }
            }
            TurnItem::Command {
                command,
                end,
                exit_code,
                ..
            } if command.contains("apply_patch")
                && !matches!(end, CommandEnd::Rejected | CommandEnd::Failed)
                && exit_code.is_none_or(|code| code == 0) =>
            {
                for line in command.lines() {
                    for prefix in ["*** Add File: ", "*** Update File: ", "*** Move to: "] {
                        if let Some(path) =
                            line.strip_prefix(prefix).filter(|path| !path.is_empty())
                        {
                            paths.insert(path.into(), ArtifactSource::Change);
                        }
                    }
                }
            }
            TurnItem::AssistantMessage { text } => {
                let mut start = 0;
                for (link, _) in text.match_indices("](") {
                    if let Some(end) = text[link + 2..].find(')') {
                        let target = &text[link + 2..link + 2 + end];
                        let image = text[start..link].rfind('[').is_some_and(|index| {
                            index > 0 && text.as_bytes()[start + index - 1] == b'!'
                        });
                        let path = target.strip_prefix("sandbox:").unwrap_or(target);
                        if !path.is_empty() && !path.contains("://") {
                            if image && is_image(Path::new(path)) {
                                paths.insert(path.into(), ArtifactSource::Image);
                            } else if target.starts_with("sandbox:/") {
                                paths.entry(path.into()).or_insert(ArtifactSource::Change);
                            }
                        }
                    }
                    start = link + 2;
                }
            }
            _ => {}
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Session, Turn, TurnStatus};

    #[test]
    fn resume_command_quotes_the_folder_for_the_host_shell() {
        let win = std::path::Path::new("C:\\Users\\me\\my proj");
        assert_eq!(
            resume_command("claude", "abc", Some(win), true).as_deref(),
            Some("cd \"C:\\Users\\me\\my proj\"; claude --resume abc")
        );
        let unix = std::path::Path::new("/home/me/my proj");
        assert_eq!(
            resume_command("claude", "abc", Some(unix), true).as_deref(),
            Some("cd '/home/me/my proj' && claude --resume abc")
        );
        assert_eq!(
            resume_command("claude", "abc", Some(unix), false).as_deref(),
            Some("cd '/home/me/my proj' && claude --resume abc")
        );
    }

    fn session(items: Vec<TurnItem>) -> Session {
        serde_json::from_value(serde_json::json!({
            "id": "thread", "agent": "Codex", "model": {}, "turns": [Turn {
                index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
                items, user_message_sends: Default::default(), tool_updates: Default::default(),
                event_ids: Default::default(),
                usage: None, reported_usage: Vec::new(), checkpoint: None,
            }], "pending_approvals": [],
            "usage": {"input":0,"cached_input":0,"cache_write":0,"output":0,"reasoning":0}
        }))
        .unwrap()
    }

    #[test]
    fn extracts_unique_links_from_assistant_and_tool_output() {
        let session = session(vec![
            TurnItem::UserMessage {
                text: "https://user.example".into(),
            },
            TurnItem::AssistantMessage {
                text: "[docs](https://example.org/a_(b)) と http://localhost:5173。".into(),
            },
            TurnItem::Command {
                context: Default::default(),
                command: "server --port 5173".into(),
                output: Some("Ready at http://localhost:5173\n`http://[::1]:8000`".into()),
                exit_code: Some(0),
                end: CommandEnd::Succeeded,
            },
        ]);
        assert_eq!(
            thread_urls(&session),
            [
                "http://localhost:5173",
                "http://[::1]:8000",
                "https://example.org/a_(b)",
            ]
        );
        assert!(browser_url("file:///tmp/secret").is_none());
        assert!(browser_url("javascript:alert(1)").is_none());
        assert_eq!(
            browser_url("example.org/docs").as_deref(),
            Some("https://example.org/docs")
        );
    }

    #[test]
    fn collects_tool_changes_patches_images_and_attachments() {
        let session = session(vec![
            TurnItem::FileChange {
                path: "src/lib.rs".into(),
                additions: Some(3),
                deletions: None,
            },
            TurnItem::Command {
                context: Default::default(),
                command: "apply_patch <<'PATCH'\n*** Add File: with space.txt\nPATCH".into(),
                exit_code: Some(0),
                end: CommandEnd::Succeeded,
                output: None,
            },
            TurnItem::Command {
                context: Default::default(),
                command: "apply_patch\n*** Add File: rejected.txt".into(),
                exit_code: Some(1),
                end: CommandEnd::Failed,
                output: None,
            },
            TurnItem::AssistantMessage {
                text: "![Chart](sandbox:/mnt/data/chart.png)".into(),
            },
            TurnItem::Attachment {
                path: "/tmp/input.png".into(),
            },
            TurnItem::UserMessage {
                text: "確認\n\n添付:\n/tmp/input.txt".into(),
            },
        ]);
        assert_eq!(
            artifacts(&session),
            BTreeMap::from([
                ("src/lib.rs".into(), ArtifactSource::Change),
                ("with space.txt".into(), ArtifactSource::Change),
                ("/mnt/data/chart.png".into(), ArtifactSource::Image),
                ("/tmp/input.png".into(), ArtifactSource::Attachment),
                ("/tmp/input.txt".into(), ArtifactSource::Attachment),
            ])
        );
    }
}
