//! 所有プロセスへ送る本文と画像、スラッシュ操作の分解。
//! 各アダプタは公式の送り方にだけ変換する。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::AgentError;

pub const IMAGE_UNSUPPORTED: &str = "このプロバイダーは画像を受け取れません";

pub const CONTEXT_OPEN: &str = "<hisyocode-session-context";
pub const CONTEXT_CLOSE: &str = "</hisyocode-session-context>";
pub const DIFF_CONTEXT_OPEN: &str = "<hisyocode-diff-context";
pub const DIFF_CONTEXT_CLOSE: &str = "</hisyocode-diff-context>";

/// 表示用の履歴を切り詰める前に、サイドセッションに添えた会話と差分を外す。
pub fn side_input(mut text: &str) -> &str {
    loop {
        let close = if text.starts_with(CONTEXT_OPEN) {
            CONTEXT_CLOSE
        } else if text.starts_with(DIFF_CONTEXT_OPEN) {
            DIFF_CONTEXT_CLOSE
        } else {
            return text;
        };
        let Some((index, _)) = text.match_indices(close)
            .find(|(index, _)| text[..*index].ends_with('\n')) else {
            // 以前の履歴で添付の途中までしか残っていない場合。
            return if text.ends_with(super::BOUND_MARKER) { "" } else { text };
        };
        text = text[index + close.len()..].trim_start();
    }
}

pub(crate) fn encode_image(path: &Path) -> Result<(&'static str, String), AgentError> {
    let mime = mime_of(path).ok_or_else(|| AgentError::Rejected {
        message: "画像の形式を確認".into(),
    })?;
    let data = std::fs::read(path).map_err(|err| AgentError::Io {
        message: err.to_string(),
    })?;
    if data.is_empty() {
        return Err(AgentError::Rejected { message: "画像を読み込めませんでした".into() });
    }
    // A compressed conversation image keeps its original name.
    let mime = crate::session::conversation_image::Format::detect(&data).map_or(mime, |format| format.mime());
    Ok((mime, base64(&data)))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptPart {
    Text(String),
    LocalImage { path: PathBuf },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashOp {
    Goal { objective: String },
    GoalPause,
    GoalResume,
    GoalClear,
    Compact,
    /// 所有スレッドで新しいプロバイダセッションを始める。プロバイダへ `/clear` は送らない。
    Clear,
}

/// `/goal` と `/compact` は公式手順があるときだけ実行する。`/clear` は hisyocode が新しいセッションを始める。他の `/` は本文のまま。
pub fn parse_slash(text: &str) -> Option<SlashOp> {
    let text = text.trim();
    if text == "/compact" || text.starts_with("/compact ") {
        return Some(SlashOp::Compact);
    }
    if text == "/clear" || text.starts_with("/clear ") {
        return Some(SlashOp::Clear);
    }
    if let Some(rest) = text.strip_prefix("/goal") {
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            let objective = rest.trim();
            return Some(match objective.to_ascii_lowercase().as_str() {
                "pause" => SlashOp::GoalPause,
                "resume" => SlashOp::GoalResume,
                "clear" => SlashOp::GoalClear,
                _ => SlashOp::Goal { objective: objective.to_string() },
            });
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppSlash {
    Mcp, Model, Status, Hooks, Permissions, Resume, New, Diff, DiffReview, Side, Plan, Rename, Exit, Help, Usage, Fork, Fast, SwarmBoard,
}

pub const APP_SLASH_COMMANDS: &[(&str, &str, AppSlash)] = &[
    ("mcp", "MCP サーバーを管理", AppSlash::Mcp),
    ("model", "モデルを選択", AppSlash::Model),
    ("fast", "速度を切り替え", AppSlash::Fast),
    ("status", "スレッド情報を表示", AppSlash::Status),
    ("context", "コンテキストの内訳を表示", AppSlash::Status),
    ("hooks", "フックを表示", AppSlash::Hooks),
    ("permissions", "承認方法を選択", AppSlash::Permissions),
    ("approvals", "承認方法を選択", AppSlash::Permissions),
    ("resume", "スレッドを検索", AppSlash::Resume),
    ("new", "新規スレッドを開く", AppSlash::New),
    ("fork", "会話をフォーク", AppSlash::Fork),
    ("diff", "差分を表示", AppSlash::Diff),
    ("code-review", "差分の AI レビューを開く", AppSlash::DiffReview),
    ("agent-review", "差分の AI レビューを開く", AppSlash::DiffReview),
    ("btw", "会話に残さず横で質問", AppSlash::Side),
    ("side", "会話に残さず横で質問", AppSlash::Side),
    ("plan", "計画モードを切り替え", AppSlash::Plan),
    ("rename", "会話名を変更", AppSlash::Rename),
    ("exit", "セッションを終了", AppSlash::Exit),
    ("quit", "セッションを終了", AppSlash::Exit),
    ("help", "コマンドの候補を表示", AppSlash::Help),
    ("usage", "使用量を表示", AppSlash::Usage),
    ("cost", "使用量を表示", AppSlash::Usage),
];

#[derive(Debug, PartialEq, Eq)]
pub enum AppSlashRoute<'a> {
    Provider,
    App(AppSlash, &'a str),
    NeedsThread,
}

pub fn app_slash<'a>(
    text: &'a str, provider: Option<&str>, advertised: &[super::SlashCommand], has_thread: bool,
) -> AppSlashRoute<'a> {
    let Some(slash) = text.trim().strip_prefix('/') else { return AppSlashRoute::Provider };
    let (name, args) = slash.split_once(char::is_whitespace).unwrap_or((slash, ""));
    let args = args.trim();
    if name == "swarm" && args == "board" {
        return AppSlashRoute::App(AppSlash::SwarmBoard, "");
    }
    let Some(&(_, _, action)) = APP_SLASH_COMMANDS.iter().find(|(id, _, _)| *id == name) else {
        return AppSlashRoute::Provider;
    };
    if matches!(action, AppSlash::DiffReview | AppSlash::Side | AppSlash::Plan) {
        return AppSlashRoute::App(action, args);
    }
    if (has_thread && provider != Some("claude")
        && advertised.iter().any(|command| command.name.trim_start_matches('/') == name))
        || (provider == Some("claude") && (name == "context"
            || action == AppSlash::Usage || action == AppSlash::Fast
            || (action == AppSlash::Model && !args.is_empty())))
    {
        return AppSlashRoute::Provider;
    }
    if !has_thread && matches!(action, AppSlash::Status | AppSlash::Rename | AppSlash::Exit | AppSlash::Diff | AppSlash::Fork) {
        return AppSlashRoute::NeedsThread;
    }
    AppSlashRoute::App(action, args)
}

pub fn mime_of(path: &std::path::Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("bmp") => Some("image/bmp"),
        Some("tif" | "tiff") => Some("image/tiff"),
        Some("svg") => Some("image/svg+xml"),
        _ => None,
    }
}

pub fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i];
        let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < data.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < data.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_slash_reads_goal_and_compact() {
        assert_eq!(parse_slash("/compact"), Some(SlashOp::Compact));
        assert_eq!(parse_slash("  /compact now"), Some(SlashOp::Compact));
        assert_eq!(parse_slash("/clear"), Some(SlashOp::Clear));
        assert!(parse_slash("/cleared").is_none());
        assert_eq!(
            parse_slash("/goal fix typo"),
            Some(SlashOp::Goal {
                objective: "fix typo".into()
            })
        );
        assert_eq!(
            parse_slash("/goal"),
            Some(SlashOp::Goal {
                objective: String::new()
            })
        );
        assert_eq!(parse_slash("/goal PaUsE"), Some(SlashOp::GoalPause));
        assert_eq!(parse_slash("/goal resume"), Some(SlashOp::GoalResume));
        assert_eq!(parse_slash("/goal clear"), Some(SlashOp::GoalClear));
        assert!(parse_slash("/goals").is_none());
        assert!(parse_slash("please /compact").is_none());
        assert!(parse_slash("hello").is_none());
    }

    #[test]
    fn app_slash_routes_side_questions_even_if_the_provider_announces_them() {
        let announced = ["btw", "side"].map(|name| super::super::SlashCommand {
            name: format!("/{name}"), description: String::new(),
        });
        for provider in [None, Some("claude"), Some("codex"), Some("custom-acp")] {
            for has_thread in [false, true] {
                for (command, args) in [("/btw 質問", "質問"), ("/side 質問", "質問"), ("/btw", "")] {
                    assert_eq!(app_slash(command, provider, &announced, has_thread),
                        AppSlashRoute::App(AppSlash::Side, args));
                }
            }
        }
    }

    #[test]
    fn app_slash_routes_by_provider_arguments_and_thread() {
        use AppSlashRoute::*;
        for command in ["/code-review", "/agent-review"] {
            assert_eq!(app_slash(command, Some("codex"), &[], true), App(AppSlash::DiffReview, ""));
        }
        let announced = [super::super::SlashCommand { name: "/mcp".into(), description: String::new() }];
        for provider in ["opencode", "devin", "cursor", "agy", "grok", "custom-acp"] {
            assert_eq!(app_slash("/mcp", Some(provider), &announced, true), Provider);
            assert_eq!(app_slash("/mcp", Some(provider), &[], true), App(AppSlash::Mcp, ""));
            assert_eq!(app_slash("/mcp", Some(provider), &announced, false), App(AppSlash::Mcp, ""));
        }
        assert_eq!(app_slash("/mcp", Some("claude"), &announced, true), App(AppSlash::Mcp, ""));
        assert_eq!(app_slash("/cost", Some("claude"), &[], true), Provider);
        assert_eq!(app_slash("/cost", Some("codex"), &[], false), App(AppSlash::Usage, ""));
        assert_eq!(app_slash("/model", Some("claude"), &[], false), App(AppSlash::Model, ""));
        assert_eq!(app_slash("/fast ultrafast", Some("codex"), &[], true), App(AppSlash::Fast, "ultrafast"));
        assert_eq!(app_slash("/fast", Some("claude"), &[], true), Provider);
        assert_eq!(app_slash("/fast", Some("codex"), &[], false), App(AppSlash::Fast, ""));
        assert_eq!(app_slash("/fast", None, &[], false), App(AppSlash::Fast, ""));
        assert_eq!(app_slash("/model sonnet", Some("claude"), &[], true), Provider);
        assert_eq!(app_slash("/model sonnet", Some("codex"), &[], true), App(AppSlash::Model, "sonnet"));
        assert_eq!(app_slash("/rename 新しい 名前", Some("codex"), &[], true), App(AppSlash::Rename, "新しい 名前"));
        assert_eq!(app_slash("/fork", Some("codex"), &[], false), NeedsThread);
        assert_eq!(app_slash("/fork", Some("codex"), &[], true), App(AppSlash::Fork, ""));
        assert_eq!(app_slash("/fork worktree feature", Some("codex"), &[], true), App(AppSlash::Fork, "worktree feature"));
        assert_eq!(app_slash("/fork", Some("codex"), &[super::super::SlashCommand { name: "/fork".into(), description: String::new() }], true), Provider);
        for command in ["/status", "/rename", "/exit", "/diff", "/fork"] {
            assert_eq!(app_slash(command, Some("codex"), &[], false), NeedsThread);
        }
        for command in ["/compact", "/clear", "/goal", "/context"] {
            assert_eq!(app_slash(command, Some("claude"), &[], true), Provider);
        }
        let swarm_announced = [super::super::SlashCommand { name: "/swarm".into(), description: String::new() }];
        for provider in [None, Some("agy"), Some("claude"), Some("codex")] {
            for has_thread in [false, true] {
                assert_eq!(app_slash("/swarm board", provider, &swarm_announced, has_thread), App(AppSlash::SwarmBoard, ""));
                assert_eq!(app_slash("  /swarm   board  ", provider, &[], has_thread), App(AppSlash::SwarmBoard, ""));
                assert_eq!(app_slash("/swarm", provider, &swarm_announced, has_thread), Provider);
                assert_eq!(app_slash("/swarm status", provider, &[], has_thread), Provider);
                assert_eq!(app_slash("/swarm board extra", provider, &[], has_thread), Provider);
            }
        }
    }

    #[test]
    fn context_routes_to_the_provider_or_thread_info() {
        use AppSlashRoute::*;
        let announced = [super::super::SlashCommand { name: "/context".into(), description: String::new() }];
        assert_eq!(app_slash("/context", Some("claude"), &[], false), Provider);
        assert_eq!(app_slash("/context", Some("claude"), &[], true), Provider);
        assert_eq!(app_slash("/context", Some("codex"), &[], false), NeedsThread);
        assert_eq!(app_slash("/context", Some("codex"), &[], true), App(AppSlash::Status, ""));
        assert_eq!(app_slash("/context", Some("codex"), &announced, true), Provider);
        for provider in [Some("codex"), None] {
            assert_eq!(app_slash("/context", provider, &announced, false), NeedsThread);
        }
    }

    #[test]
    fn base64_encodes_known_vector() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }
}
