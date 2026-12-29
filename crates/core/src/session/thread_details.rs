//! Links and artifacts derived from normalized thread history.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::text::file_view::is_image;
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

/// 再開コマンドを打ち込む端末のシェルの書式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellSyntax {
    /// bash / zsh / sh。WSL のシェルもここに含める。
    Posix,
    Fish,
    Pwsh,
    Cmd,
}

impl ShellSyntax {
    pub fn of(shell: &crate::terminal::ShellChoice) -> Self {
        let program = shell.program.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
        let program = program.strip_suffix(".exe").unwrap_or(&program);
        match program {
            "fish" => Self::Fish,
            "pwsh" => Self::Pwsh,
            "cmd" => Self::Cmd,
            _ => Self::Posix,
        }
    }

    /// 端末を選ばないときに使う、実行ホストの既定のシェルの書式。
    pub fn host_default() -> Self {
        if cfg!(windows) { Self::Pwsh } else { Self::Posix }
    }

    /// 新しい端末で使うシェルの書式。既定のシェルを決めていなければ、並びの先頭に合わせる。
    pub fn default_for(home: &Path) -> Self {
        let preferred = crate::terminal::default_shell(home);
        let shells = crate::terminal::home_shells();
        preferred
            .and_then(|id| shells.iter().find(|shell| shell.id == id))
            .or(shells.first())
            .map_or_else(Self::host_default, Self::of)
    }

    fn quote(self, text: &str) -> String {
        match self {
            Self::Posix | Self::Fish => crate::providers::provider_login::shell_quote(text),
            Self::Pwsh => format!("'{}'", text.replace('\'', "''")),
            Self::Cmd => format!("\"{text}\""),
        }
    }
}

/// 再開コマンドの前に整える環境変数。アカウントごとの設定フォルダーなど。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvEdit {
    pub set: Vec<(String, String)>,
    pub unset: Vec<String>,
    /// CLI の起動引数に足す設定。コマンド名の直後に置く。
    pub flags: Vec<String>,
}

/// 公式 CLI でその会話を再開するコマンド。`env` は端末のシェルの書式で `command` の前に付ける。
/// `cwd` があれば作業フォルダーへ移ってから呼ぶ形にする。
pub fn resume_command(
    runtime: &str,
    session_id: &str,
    cwd: Option<&Path>,
    syntax: ShellSyntax,
    env: &EnvEdit,
) -> Option<String> {
    let quote = |text: &str| {
        if !text.is_empty() && text.chars().all(|ch| ch.is_ascii_alphanumeric() || "._-/:".contains(ch)) {
            text.to_owned()
        } else {
            syntax.quote(text)
        }
    };
    let id = quote(session_id);
    let flags: String = env.flags.iter().map(|flag| format!(" {}", quote(flag))).collect();
    let command = match runtime {
        "claude" => format!("claude{flags} --resume {id}"),
        "codex" => format!("codex{flags} resume {id}"),
        "opencode" => format!("opencode{flags} --session {id}"),
        "cursor" => format!("cursor-agent{flags} --resume {id}"),
        _ => return None,
    };
    let (mut parts, join) = (Vec::new(), if syntax == ShellSyntax::Pwsh { "; " } else { " && " });
    if let Some(cwd) = cwd {
        let cwd = cwd.to_string_lossy();
        parts.push(match syntax {
            ShellSyntax::Cmd => format!("cd /d {}", syntax.quote(&cwd)),
            _ => format!("cd {}", quote(&cwd)),
        });
    }
    match syntax {
        ShellSyntax::Posix | ShellSyntax::Fish => {
            if env.set.is_empty() && env.unset.is_empty() {
                parts.push(command);
            } else {
                let mut words = vec!["env".to_owned()];
                words.extend(env.unset.iter().flat_map(|name| ["-u".to_owned(), name.clone()]));
                words.extend(env.set.iter().map(|(name, value)| format!("{name}={}", syntax.quote(value))));
                words.push(command);
                parts.push(words.join(" "));
            }
        }
        ShellSyntax::Pwsh => {
            if env.set.is_empty() && env.unset.is_empty() {
                parts.push(command);
            } else {
                let names: Vec<&str> =
                    env.unset.iter().chain(env.set.iter().map(|(name, _)| name)).map(String::as_str).collect();
                let saved: Vec<String> = names.iter().map(|name| format!("'{name}' = $env:{name}")).collect();
                let restore: Vec<String> = names.iter().map(|name| format!("$env:{name} = $o['{name}']")).collect();
                let mut body = vec![format!("$o = @{{ {} }}", saved.join("; "))];
                body.extend(env.unset.iter().map(|name| format!("$env:{name} = $null")));
                body.extend(env.set.iter().map(|(name, value)| format!("$env:{name} = {}", syntax.quote(value))));
                body.push(format!("try {{ {command} }} finally {{ {} }}", restore.join("; ")));
                parts.push(format!("& {{ {} }}", body.join("; ")));
            }
        }
        ShellSyntax::Cmd => {
            if env.set.is_empty() && env.unset.is_empty() {
                parts.push(command);
            } else {
                let mut words: Vec<String> = env.unset.iter().map(|name| format!("set \"{name}=\"")).collect();
                words.extend(env.set.iter().map(|(name, value)| format!("set \"{name}={value}\"")));
                words.push(command);
                parts.push(format!("cmd /c \"{}\"", words.join(" && ")));
            }
        }
    }
    Some(parts.join(join))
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

    fn edit() -> EnvEdit {
        EnvEdit {
            set: vec![("CLAUDE_CONFIG_DIR".into(), "/home/me/it's".into())],
            unset: vec!["ANTHROPIC_API_KEY".into()],
            flags: Vec::new(),
        }
    }

    #[test]
    fn resume_command_quotes_the_folder_for_the_shell() {
        let win = std::path::Path::new("C:\\Users\\me\\my proj");
        let none = EnvEdit::default();
        assert_eq!(
            resume_command("claude", "abc", Some(win), ShellSyntax::Pwsh, &none).as_deref(),
            Some("cd 'C:\\Users\\me\\my proj'; claude --resume abc")
        );
        assert_eq!(
            resume_command("claude", "abc", Some(win), ShellSyntax::Cmd, &none).as_deref(),
            Some("cd /d \"C:\\Users\\me\\my proj\" && claude --resume abc")
        );
        let unix = std::path::Path::new("/home/me/my proj");
        for syntax in [ShellSyntax::Posix, ShellSyntax::Fish] {
            assert_eq!(
                resume_command("claude", "abc", Some(unix), syntax, &none).as_deref(),
                Some("cd '/home/me/my proj' && claude --resume abc")
            );
        }
        assert_eq!(resume_command("claude", "abc", None, ShellSyntax::Posix, &none).as_deref(), Some("claude --resume abc"));
    }

    #[test]
    fn resume_command_sets_the_account_environment_in_each_shell() {
        let cwd = std::path::Path::new("/w");
        let at = |syntax, cwd| resume_command("claude", "abc", cwd, syntax, &edit()).unwrap();
        for syntax in [ShellSyntax::Posix, ShellSyntax::Fish] {
            assert_eq!(
                at(syntax, Some(cwd)),
                "cd /w && env -u ANTHROPIC_API_KEY CLAUDE_CONFIG_DIR='/home/me/it'\\''s' claude --resume abc"
            );
        }
        assert_eq!(
            at(ShellSyntax::Pwsh, None),
            "& { $o = @{ 'ANTHROPIC_API_KEY' = $env:ANTHROPIC_API_KEY; 'CLAUDE_CONFIG_DIR' = $env:CLAUDE_CONFIG_DIR }; $env:ANTHROPIC_API_KEY = $null; $env:CLAUDE_CONFIG_DIR = '/home/me/it''s'; try { claude --resume abc } finally { $env:ANTHROPIC_API_KEY = $o['ANTHROPIC_API_KEY']; $env:CLAUDE_CONFIG_DIR = $o['CLAUDE_CONFIG_DIR'] } }"
        );
        assert_eq!(
            at(ShellSyntax::Cmd, Some(cwd)),
            "cd /d \"/w\" && cmd /c \"set \"ANTHROPIC_API_KEY=\" && set \"CLAUDE_CONFIG_DIR=/home/me/it's\" && claude --resume abc\""
        );
    }

    #[test]
    fn codex_flags_follow_the_command_name() {
        let env = EnvEdit { flags: vec!["-c".into(), "a=\"b\"".into()], ..EnvEdit::default() };
        assert_eq!(
            resume_command("codex", "abc", None, ShellSyntax::Posix, &env).as_deref(),
            Some("codex -c 'a=\"b\"' resume abc")
        );
    }

    #[test]
    fn shell_syntax_follows_the_shell_program() {
        let shell = |program: &str| crate::terminal::ShellChoice {
            id: String::new(), label: String::new(), program: program.into(), args: Vec::new(),
            location: crate::agent::location::Location::Native,
        };
        for (program, syntax) in [
            ("/bin/zsh", ShellSyntax::Posix),
            ("/usr/bin/fish", ShellSyntax::Fish),
            ("pwsh.exe", ShellSyntax::Pwsh),
            ("C:\\Windows\\System32\\cmd.exe", ShellSyntax::Cmd),
            ("wsl.exe", ShellSyntax::Posix),
        ] {
            assert_eq!(ShellSyntax::of(&shell(program)), syntax, "{program}");
        }
    }

    fn session(items: Vec<TurnItem>) -> Session {
        serde_json::from_value(serde_json::json!({
            "id": "thread", "agent": "Codex", "model": {}, "turns": [Turn {
                index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
                items, user_message_sends: Default::default(), user_message_texts: Default::default(), tool_updates: Default::default(),
                event_ids: Default::default(),
                usage: None, reported_usage: Vec::new(), item_times: Default::default(), checkpoint: None,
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
