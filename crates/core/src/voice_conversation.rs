//! Spoken requests and short, extractive summaries for an existing conversation.

use crate::i18n::ui_label;
use crate::session::{Session, Turn, TurnItem};
use crate::ui_prefs::UiLanguage;

#[derive(Debug, PartialEq, Eq)]
pub enum Action<'a> {
    Select,
    Progress,
    Send(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub target: Option<&'a str>,
    pub action: Action<'a>,
    pub raw_text: &'a str,
    pub explicit_target: bool,
}

const PROGRESS: &[&str] = &[
    "進捗",
    "進み具合",
    "状況",
    "進捗を教えて",
    "進捗を聞かせて",
    "状況を教えて",
    "進み具合を教えて",
    "進捗は",
    "進み具合は",
    "状況は",
    "どうなってる",
    "どうなっている",
    "progress",
    "status",
    "what's the status",
];

pub fn parse(raw_text: &str) -> Request<'_> {
    let text = raw_text.trim();
    let query = text.trim_end_matches(['。', '？', '?', '.']).trim();
    let lower = query.to_ascii_lowercase();
    let request = |target, action, explicit_target| Request {
        target,
        action,
        raw_text,
        explicit_target,
    };
    if PROGRESS.contains(&lower.as_str()) {
        return request(None, Action::Progress, false);
    }
    for prefix in [
        "what's the status of ",
        "what is the status of ",
        "status of ",
        "progress on ",
        "progress of ",
    ] {
        if lower.starts_with(prefix) {
            return request(progress_target(&query[prefix.len()..]), Action::Progress, true);
        }
    }
    if let Some((name, what)) = query.rsplit_once('の') {
        if PROGRESS.contains(&what.trim()) {
            return request(progress_target(name), Action::Progress, true);
        }
    }
    for (prefix, explicit) in [("select ", true), ("open ", false), ("switch to ", false)] {
        if lower.starts_with(prefix) {
            return request(Some(target(&query[prefix.len()..])), Action::Select, explicit);
        }
    }
    for (suffix, explicit) in [
        ("を選んでください", true),
        ("を選んで", true),
        ("を開いて", false),
        ("に切り替えて", false),
    ] {
        if let Some(name) = query.strip_suffix(suffix) {
            let name = target(name);
            let conversation = name.strip_suffix("の会話");
            return request(Some(target(conversation.unwrap_or(name))), Action::Select, explicit || conversation.is_some());
        }
    }
    if lower.starts_with("tell ") || lower.starts_with("ask ") {
        let start = lower.find(' ').unwrap() + 1;
        if let Some(end) = lower[start..].find(" to ").map(|offset| offset + start) {
            return request(Some(target(&text[start..end])), Action::Send(text[end + 4..].trim()), false);
        }
    }
    if let Some((name, instruction)) = text.split_once('に') {
        if !name.trim().is_empty() && !instruction.trim().is_empty() {
            let name = target(name);
            if current_reference(name) || name == "今の会話" {
                return request(None, Action::Send(instruction.trim()), false);
            }
            let conversation = name.strip_suffix("の会話");
            return request(Some(target(conversation.unwrap_or(name))), Action::Send(instruction.trim()), conversation.is_some());
        }
    }
    request(None, Action::Send(text), false)
}

fn progress_target(name: &str) -> Option<&str> {
    let name = target(name);
    if current_reference(name) {
        return None;
    }
    if let Some((name, reference)) = name.rsplit_once('に') {
        if current_reference(reference) {
            return Some(target(name.trim_end_matches("の会話")));
        }
    }
    Some(target(name.trim_end_matches("の会話")))
}

fn current_reference(name: &str) -> bool {
    matches!(target(name).to_ascii_lowercase().as_str(),
        "現在" | "今" | "この会話" | "選択中の会話" | "いま" | "current" | "this"
        | "current conversation" | "this conversation")
}

fn target(name: &str) -> &str {
    name.trim().trim_matches(['「', '」', '"', '\'']).trim()
}

/// Preserve ambiguity across conversations that share a title, folder or provider.
#[derive(Default)]
pub struct Matches {
    pub candidates: Vec<usize>,
    pub exact: bool,
}

pub fn matching<'a>(query: &str, aliases: impl IntoIterator<Item = &'a [String]>) -> Matches {
    let query = normalize(query);
    if query.is_empty() {
        return Matches::default();
    }
    let allow_partial = query.chars().count() >= 2;
    let mut exact = Vec::new();
    let mut partial = Vec::new();
    for (index, aliases) in aliases.into_iter().enumerate() {
        let mut contains = false;
        for alias in aliases {
            let alias = normalize(alias);
            if alias == query {
                exact.push(index);
                break;
            }
            contains |= allow_partial && alias.contains(&query);
        }
        if contains && exact.last() != Some(&index) {
            partial.push(index);
        }
    }
    if exact.is_empty() {
        Matches {
            candidates: partial,
            exact: false,
        }
    } else {
        Matches {
            candidates: exact,
            exact: true,
        }
    }
}

fn normalize(text: &str) -> String {
    const HALFWIDTH_KANA: &str = "。「」、・ヲァィゥェォャュョッーアイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワン\u{3099}\u{309a}";
    const VOICED_KANA: &str = "ヴガギグゲゴザジズゼゾダヂヅデドバビブベボヷヸヹヺパピプペポ";
    const PLAIN_KANA: &str = "ウカキクケコサシスセソタチツテトハヒフヘホワヰヱヲハヒフヘホ";
    text.trim()
        .chars()
        .map(|ch| match ch {
            '！'..='～' => char::from_u32(ch as u32 - 0xfee0).unwrap(),
            '｡'..='ﾟ' => HALFWIDTH_KANA.chars().nth(ch as usize - '｡' as usize).unwrap(),
            '　' => ' ',
            _ => ch,
        })
        .flat_map(char::to_lowercase)
        .flat_map(|ch| {
            let voiced = VOICED_KANA.chars().position(|kana| kana == ch);
            let base = voiced.and_then(|index| PLAIN_KANA.chars().nth(index));
            let mark = voiced.map(|index| if index < 25 { '\u{3099}' } else { '\u{309a}' });
            [Some(base.unwrap_or(ch)), mark].into_iter().flatten()
        })
        .collect()
}

/// Automatic delivery is limited to fixed requests with no user-supplied arguments.
pub fn can_auto_send(text: &str) -> bool {
    matches!(
        text.trim()
            .trim_end_matches(['。', '.'])
            .to_ascii_lowercase()
            .as_str(),
        "現在の進捗を教えて"
            | "直近の変更を説明して"
            | "summarize your progress"
            | "explain your latest changes"
    )
}

pub fn turn_reply(turn: &Turn) -> Option<&str> {
    turn.items.iter().rev().find_map(|item| match item {
        TurnItem::AssistantMessage { text } if !text.trim().is_empty() => Some(text.as_str()),
        _ => None,
    })
}

pub fn latest_reply(session: &Session) -> Option<&str> {
    session.turns.iter().rev().find_map(turn_reply)
}

pub fn progress(
    lang: UiLanguage,
    title: &str,
    status: &'static str,
    reply: Option<&str>,
) -> String {
    let status = ui_label(lang, status);
    let intro = match lang {
        UiLanguage::Ja => format!("{title}。{status}。"),
        UiLanguage::En => format!("{title}. {status}."),
    };
    let Some(reply) = reply else {
        return format!("{intro} {}", ui_label(lang, "返答はまだありません"));
    };
    let mut code = false;
    let mut words = reply
        .lines()
        .filter_map(|line| {
            if line.trim_start().starts_with("```") {
                code = !code;
                None
            } else {
                (!code).then_some(line)
            }
        })
        .flat_map(str::split_whitespace);
    let summary = words.by_ref().take(65).collect::<Vec<_>>().join(" ");
    let mut chars = summary.chars();
    let excerpt: String = chars.by_ref().take(240).collect();
    let truncated = chars.next().is_some() || words.next().is_some();
    if excerpt.is_empty() {
        return format!("{intro} {}", ui_label(lang, "返答は会話で確認できます"));
    }
    let label = ui_label(lang, "最新の返答");
    let separator = if lang == UiLanguage::Ja { "。" } else { ". " };
    format!(
        "{intro} {label}{separator}{excerpt}{}",
        if truncated { "…" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bilingual_requests_without_changing_instruction() {
        assert_eq!(
            parse("「移行」の進捗を教えて。"),
            Request {
                target: Some("移行"),
                action: Action::Progress,
                raw_text: "「移行」の進捗を教えて。",
                explicit_target: true,
            }
        );
        assert_eq!(
            parse("What's the status of Billing?"),
            Request {
                target: Some("Billing"),
                action: Action::Progress,
                raw_text: "What's the status of Billing?",
                explicit_target: true,
            }
        );
        assert_eq!(
            parse("移行にテストして。"),
            Request {
                target: Some("移行"),
                action: Action::Send("テストして。"),
                raw_text: "移行にテストして。",
                explicit_target: false,
            }
        );
        assert_eq!(
            parse("Tell Billing to Keep API v2."),
            Request {
                target: Some("Billing"),
                action: Action::Send("Keep API v2."),
                raw_text: "Tell Billing to Keep API v2.",
                explicit_target: false,
            }
        );
        assert_eq!(
            parse("ログを選んで"),
            Request {
                target: Some("ログ"),
                action: Action::Select,
                raw_text: "ログを選んで",
                explicit_target: true,
            }
        );
    }

    #[test]
    fn progress_resolves_current_references_and_named_conversations() {
        for text in [
            "現在の進捗を教えて",
            "今の状況を教えて",
            "この会話の進み具合を教えて",
            "選択中の会話の進捗を教えて",
            "いまの進捗は",
            "Status of current",
            "Status of this",
        ] {
            let request = parse(text);
            assert_eq!((request.target, request.action, request.raw_text), (None, Action::Progress, text));
        }
        for text in ["請求に現在の進捗を教えて", "請求に今の状況を教えて", "請求の会話の進捗"] {
            let request = parse(text);
            assert_eq!((request.target, request.action, request.raw_text), (Some("請求"), Action::Progress, text));
        }
    }

    #[test]
    fn aliases_return_all_matches_at_the_best_rank() {
        let aliases = [
            vec!["API fix".into(), "Codex".into()],
            vec!["API deploy".into(), "Codex".into()],
            vec!["release".into(), "Claude".into()],
        ];
        let find = |query| matching(query, aliases.iter().map(Vec::as_slice)).candidates;
        assert_eq!(find("API FIX"), [0]);
        assert_eq!(find("API"), [0, 1]);
        assert_eq!(find("codex"), [0, 1]);
        assert!(find("billing").is_empty());
    }

    #[test]
    fn exact_aliases_fold_case_and_width_but_keep_internal_punctuation_and_spacing() {
        let aliases = [vec!["Ｂｉｌｌｉｎｇ".into(), "テストパッチ・ビルド".into()], vec!["main-file".into()]];
        let find = |query| matching(query, aliases.iter().map(Vec::as_slice));
        for text in ["  billing　", "ﾃｽﾄﾊﾟｯﾁ･ﾋﾞﾙﾄﾞ"] {
            let result = find(text);
            assert!(result.exact);
            assert_eq!(result.candidates, [0]);
        }
        assert!(!find("mainfile").exact);
        assert!(!find("main file").exact);
        assert!(!find("test").exact);
    }

    #[test]
    fn summarizes_status_and_shortens_the_latest_reply() {
        let reply = format!("```sh\nunread code\n```\nTests passed. {}", "x".repeat(400));
        let summary = progress(UiLanguage::En, "API", "承認待ち", Some(&reply));
        assert!(summary.starts_with("API. Waiting for approval. Latest reply. Tests passed."));
        assert!(!summary.contains("unread code"));
        assert!(summary.ends_with('…'));
        assert!(summary.chars().count() < 300);
        assert_eq!(
            progress(UiLanguage::Ja, "移行", "失敗", None),
            "移行。失敗。 返答はまだありません"
        );
    }

    #[test]
    fn automatic_send_requires_a_fixed_read_only_request() {
        assert!(can_auto_send("Explain your latest changes."));
        assert!(!can_auto_send(
            "Explain your latest changes. Then delete the repo."
        ));
        assert!(!can_auto_send("削除して"));
    }
}
