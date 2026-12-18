use crate::session::{AgentKind, Session, TurnItem, TurnStatus};
use crate::threads::{self, MetaStore, ThreadKey};
use crate::prlink::PrLink;

const RANK_TITLE: u32 = 400;
const RANK_PR: u32 = 350;
const RANK_BRANCH: u32 = 300;
const RANK_PROJECT: u32 = 250;
const RANK_CWD: u32 = 200;
const RANK_MESSAGE: u32 = 100;
const RANK_ACTIVE: u32 = 50;
const RECENCY_SPAN: u32 = 100;
const RECENT_DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RECENT_WINDOW_MS: u64 = 21 * RECENT_DAY_MS;
const RECENT_TIME_MAX: u32 = 60;
const RECENT_COUNT_MAX: u32 = 40;

/// Parsed palette query. Build it with [`Query::parse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub terms: Vec<Term>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    Word(String),
    Phrase(String),
}

impl Query {
    /// Split on Unicode whitespace. Text inside `"` is one phrase.
    /// An unclosed quote runs to the end. Empty phrases are dropped.
    pub fn parse(input: &str) -> Self {
        let mut terms = Vec::new();
        let mut buf = String::new();
        let mut in_phrase = false;
        for ch in input.chars() {
            if in_phrase {
                if ch == '"' {
                    push_phrase(&mut terms, &mut buf);
                    in_phrase = false;
                } else {
                    buf.push(ch);
                }
            } else if ch == '"' {
                push_word(&mut terms, &mut buf);
                in_phrase = true;
            } else if ch.is_whitespace() {
                push_word(&mut terms, &mut buf);
            } else {
                buf.push(ch);
            }
        }
        if in_phrase {
            push_phrase(&mut terms, &mut buf);
        } else {
            push_word(&mut terms, &mut buf);
        }
        Self { terms }
    }
}

fn push_word(terms: &mut Vec<Term>, buf: &mut String) {
    if buf.is_empty() {
        return;
    }
    terms.push(Term::Word(std::mem::take(buf).to_lowercase()));
}

fn push_phrase(terms: &mut Vec<Term>, buf: &mut String) {
    if buf.is_empty() {
        return;
    }
    terms.push(Term::Phrase(std::mem::take(buf).to_lowercase()));
}

fn term_text(term: &Term) -> &str {
    match term {
        Term::Word(text) | Term::Phrase(text) => text,
    }
}

/// Message search is off when every word is shorter than the minimum.
/// A phrase always counts as long enough.
fn searches_messages(query: &Query) -> bool {
    query.terms.iter().any(|term| match term {
        Term::Phrase(_) => true,
        Term::Word(word) => word_len_ok(word),
    })
}

fn word_len_ok(word: &str) -> bool {
    let len = word.chars().count();
    let min = if word.chars().all(is_cjk) { 2 } else { 3 };
    len >= min
}

/// Hiragana, Katakana, Han, and Hangul. A word of only these uses a 2-char minimum.
fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{11FF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3130}'..='\u{318F}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF66}'..='\u{FF9D}'
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Title,
    Pr,
    Cwd,
    Branch,
    Project,
    Message { turn: u32, item: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hit {
    pub session: usize,
    pub field: Field,
    pub rank: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Results {
    pub metadata: Vec<Hit>,
    pub messages: Vec<Hit>,
}

/// Stand-in for the thread key owned by another unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRef {
    pub agent: String,
    pub session_id: String,
}

impl ThreadRef {
    pub fn from_session(session: &Session) -> Self {
        Self {
            agent: agent_label(&session.agent).to_string(),
            session_id: session.id.0.clone(),
        }
    }
}

/// Labels stored on [`ThreadRef`]. Known kinds use the scan runtime name.
pub fn agent_label(agent: &AgentKind) -> &str {
    match agent {
        AgentKind::Codex => "codex",
        AgentKind::Claude => "claude",
        AgentKind::Cursor => "cursor",
        AgentKind::Grok => "grok",
        AgentKind::OpenCode => "opencode",
        AgentKind::Devin => "devin",
        AgentKind::DeepSeek => "deepseek",
        AgentKind::Sakana => "sakana",
        AgentKind::Other(name) => name.as_str(),
    }
}

/// Opens supplied by the caller. Nothing is read from disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recents {
    pub opened: Vec<(ThreadRef, u64, u32)>,
}

impl Recents {
    /// 0..=100. Up to 60 for an open in the last 24h, falling to 0 at 3 weeks,
    /// plus up to 40 from `min(count, 10) / 10`.
    pub fn boost(&self, session: &Session, now: u64) -> u32 {
        let agent = agent_label(&session.agent);
        let id = session.id.0.as_str();
        let Some((_, opened_at, count)) = self
            .opened
            .iter()
            .filter(|(key, _, _)| key.agent == agent && key.session_id == id)
            .max_by_key(|(_, opened_at, count)| (*opened_at, *count))
        else {
            return 0;
        };
        time_boost(now, *opened_at) + count_boost(*count)
    }
}

fn time_boost(now: u64, opened_at: u64) -> u32 {
    let age = now.saturating_sub(opened_at);
    if age <= RECENT_DAY_MS {
        return RECENT_TIME_MAX;
    }
    if age >= RECENT_WINDOW_MS {
        return 0;
    }
    let span = RECENT_WINDOW_MS - RECENT_DAY_MS;
    let remaining = RECENT_WINDOW_MS - age;
    ((u128::from(remaining) * u128::from(RECENT_TIME_MAX)) / u128::from(span)) as u32
}

fn count_boost(count: u32) -> u32 {
    count.min(10) * (RECENT_COUNT_MAX / 10)
}

struct Found {
    session: usize,
    field: Field,
}

/// Metadata hits and message hits for `query`. `now` is unix milliseconds.
pub fn search(sessions: &[Session], query: &Query, recent: &Recents, now: u64) -> Results {
    search_in(sessions, query, recent, now, None)
}

/// `store` があるときは削除済みを除き、PR も照合する。
pub fn search_in(
    sessions: &[Session],
    query: &Query,
    recent: &Recents,
    now: u64,
    store: Option<&MetaStore>,
) -> Results {
    search_in_with(sessions, query, recent, now, store, |_| None)
}

/// Load conversation text only for sessions that need a message lookup.
pub fn search_in_with(
    sessions: &[Session], query: &Query, recent: &Recents, now: u64, store: Option<&MetaStore>,
    load: impl Fn(&Session) -> Option<Session>,
) -> Results {
    if query.terms.is_empty() {
        return Results {
            metadata: Vec::new(),
            messages: Vec::new(),
        };
    }
    let messages_ok = searches_messages(query);
    let mut metadata = Vec::new();
    let mut messages = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        if threads::is_deleted(store.and_then(|item| item.threads.get(&ThreadKey::of(session)))) {
            continue;
        }
        if let Some(field) = match_metadata(session, query, store) {
            metadata.push(Found {
                session: index,
                field,
            });
        } else if messages_ok {
            let content = load(session);
            if let Some(field) = match_message(content.as_ref().unwrap_or(session), query) {
                messages.push(Found {
                    session: index,
                    field,
                });
            }
        }
    }
    let (any_stamp, min_at, max_at) = stamp_bounds(sessions, &metadata, &messages);
    Results {
        metadata: rank_hits(metadata, sessions, recent, now, any_stamp, min_at, max_at),
        messages: rank_hits(messages, sessions, recent, now, any_stamp, min_at, max_at),
    }
}

fn match_metadata(session: &Session, query: &Query, store: Option<&MetaStore>) -> Option<Field> {
    let title = session.title.as_deref().unwrap_or("").to_lowercase();
    let branch = session
        .git
        .as_ref()
        .and_then(|git| git.branch.as_deref())
        .unwrap_or("")
        .to_lowercase();
    let cwd = session
        .cwd
        .as_ref()
        .map(|path| path.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let project = session
        .cwd
        .as_ref()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let pr = store
        .and_then(|item| item.threads.get(&ThreadKey::of(session)))
        .map(|meta| meta.links.iter().map(pr_haystack).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let fields = [
        (Field::Title, title.as_str()),
        (Field::Pr, pr.as_str()),
        (Field::Branch, branch.as_str()),
        (Field::Project, project.as_str()),
        (Field::Cwd, cwd.as_str()),
    ];
    let mut first = None;
    for term in &query.terms {
        let matched = fields.iter().find_map(|(field, haystack)| {
            haystack.contains(term_text(term)).then_some(*field)
        });
        let field = matched?;
        if first.is_none() {
            first = Some(field);
        }
    }
    first
}

fn match_message(session: &Session, query: &Query) -> Option<Field> {
    let texts = message_texts(session);
    let mut first = None;
    for term in &query.terms {
        let needle = term_text(term);
        let found = texts.iter().find(|msg| msg.text.contains(needle));
        let msg = found?;
        if first.is_none() {
            first = Some(Field::Message {
                turn: msg.turn,
                item: msg.item,
            });
        }
    }
    first
}

struct Msg {
    turn: u32,
    item: usize,
    text: String,
}

fn message_texts(session: &Session) -> Vec<Msg> {
    let mut out = Vec::new();
    for turn in &session.turns {
        for (item, entry) in turn.items.iter().enumerate() {
            let text = match entry {
                TurnItem::UserMessage { text } | TurnItem::AssistantMessage { text } => text,
                _ => continue,
            };
            out.push(Msg {
                turn: turn.index,
                item,
                text: text.to_lowercase(),
            });
        }
    }
    out
}

fn stamp_bounds(sessions: &[Session], metadata: &[Found], messages: &[Found]) -> (bool, u64, u64) {
    let mut any = false;
    let mut min_at = u64::MAX;
    let mut max_at = 0u64;
    for found in metadata.iter().chain(messages.iter()) {
        let Some(at) = sessions.get(found.session).and_then(|session| session.updated_at) else {
            continue;
        };
        any = true;
        min_at = min_at.min(at);
        max_at = max_at.max(at);
    }
    (any, min_at, max_at)
}

fn rank_hits(
    found: Vec<Found>,
    sessions: &[Session],
    recent: &Recents,
    now: u64,
    any_stamp: bool,
    min_at: u64,
    max_at: u64,
) -> Vec<Hit> {
    let mut hits = Vec::with_capacity(found.len());
    for item in found {
        let Some(session) = sessions.get(item.session) else {
            continue;
        };
        let rank = field_rank(item.field)
            + activity_rank(session)
            + recency_rank(session.updated_at, any_stamp, min_at, max_at)
            + recent.boost(session, now);
        hits.push(Hit {
            session: item.session,
            field: item.field,
            rank,
        });
    }
    hits.sort_by(|left, right| {
        right
            .rank
            .cmp(&left.rank)
            .then_with(|| stamp_of(sessions, right.session).cmp(&stamp_of(sessions, left.session)))
            .then_with(|| left.session.cmp(&right.session))
    });
    hits
}

fn field_rank(field: Field) -> u32 {
    match field {
        Field::Title => RANK_TITLE,
        Field::Pr => RANK_PR,
        Field::Branch => RANK_BRANCH,
        Field::Project => RANK_PROJECT,
        Field::Cwd => RANK_CWD,
        Field::Message { .. } => RANK_MESSAGE,
    }
}

fn pr_haystack(pr: &PrLink) -> String {
    let mut parts = vec![pr.number.to_string(), pr.url.clone(), format!("#{}", pr.number)];
    if let Some(title) = &pr.title {
        parts.push(title.clone());
    }
    parts.join(" ").to_lowercase()
}

fn activity_rank(session: &Session) -> u32 {
    let running = matches!(
        session.turns.last().map(|turn| &turn.status),
        Some(TurnStatus::Running)
    );
    if running || !session.pending_approvals.is_empty() {
        RANK_ACTIVE
    } else {
        0
    }
}

fn recency_rank(updated_at: Option<u64>, any_stamp: bool, min_at: u64, max_at: u64) -> u32 {
    let Some(at) = updated_at else {
        return 0;
    };
    if !any_stamp || max_at <= min_at {
        return RECENCY_SPAN;
    }
    let span = max_at - min_at;
    let part = at.saturating_sub(min_at);
    ((u128::from(part) * u128::from(RECENCY_SPAN)) / u128::from(span)) as u32
}

fn stamp_of(sessions: &[Session], index: usize) -> u64 {
    sessions
        .get(index)
        .and_then(|session| session.updated_at)
        .unwrap_or(0)
}

/// Window of about `width` chars around the leftmost term match.
/// Cuts on char boundaries. `…` marks an end that was cut.
pub fn snippet(text: &str, query: &Query, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || chars.len() <= width {
        return text.to_string();
    }
    let focus = first_match_start(text, query).unwrap_or(0);
    let mut start = focus.saturating_sub(width / 2);
    if start + width > chars.len() {
        start = chars.len() - width;
    }
    let end = start + width;
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end].iter().copied());
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn first_match_start(text: &str, query: &Query) -> Option<usize> {
    let mut folded = Vec::new();
    let mut origin = Vec::new();
    for (index, ch) in text.chars().enumerate() {
        for lower in ch.to_lowercase() {
            folded.push(lower);
            origin.push(index);
        }
    }
    let mut best: Option<usize> = None;
    for term in &query.terms {
        let needle: Vec<char> = term_text(term).chars().collect();
        if needle.is_empty() || needle.len() > folded.len() {
            continue;
        }
        let last = folded.len() - needle.len();
        for index in 0..=last {
            if folded[index..index + needle.len()] != needle[..] {
                continue;
            }
            let start = origin[index];
            if best.is_none_or(|at| start < at) {
                best = Some(start);
            }
            break;
        }
    }
    best
}

/// クエリ語が `text` に現れるバイト範囲 `[start, end)`。大小無視。重なりは結合する。
pub fn match_spans(text: &str, query: &Query) -> Vec<(usize, usize)> {
    if query.terms.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let mut folded = Vec::new();
    let mut origin_byte = Vec::new();
    for (byte, ch) in text.char_indices() {
        for lower in ch.to_lowercase() {
            folded.push(lower);
            origin_byte.push(byte);
        }
    }
    let mut raw = Vec::new();
    for term in &query.terms {
        let needle: Vec<char> = term_text(term).chars().collect();
        if needle.is_empty() || needle.len() > folded.len() {
            continue;
        }
        let last = folded.len() - needle.len();
        let mut index = 0;
        while index <= last {
            if folded[index..index + needle.len()] == needle[..] {
                let start = origin_byte[index];
                let last_origin = origin_byte[index + needle.len() - 1];
                let end = last_origin
                    + text[last_origin..]
                        .chars()
                        .next()
                        .map(|ch| ch.len_utf8())
                        .unwrap_or(0);
                raw.push((start, end));
                index += needle.len();
            } else {
                index += 1;
            }
        }
    }
    raw.sort_by_key(|&(start, _)| start);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in raw {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

/// 1 スレッド内の本文ヒット。コマンド出力やファイル変更の文言も含む。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHit {
    pub turn: u32,
    pub item: usize,
    pub snippet: String,
}

/// 選択中スレッドの会話・コマンド出力・差分要約から、クエリに合う項目をすべて返す。
pub fn hits_in_session(session: &Session, query: &Query) -> Vec<SessionHit> {
    hits_in_turns(&session.turns, query)
}

pub(crate) fn hits_in_turns(turns: &[crate::session::Turn], query: &Query) -> Vec<SessionHit> {
    if query.terms.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for turn in turns {
        for (item, entry) in turn.items.iter().enumerate() {
            let Some(text) = searchable_text(entry) else {
                continue;
            };
            let hay = text.to_lowercase();
            if query.terms.iter().all(|term| hay.contains(term_text(term))) {
                hits.push(SessionHit {
                    turn: turn.index,
                    item,
                    snippet: snippet(&text, query, 80),
                });
            }
        }
    }
    hits
}

fn searchable_text(item: &TurnItem) -> Option<String> {
    match item {
        TurnItem::UserMessage { text } | TurnItem::AssistantMessage { text } | TurnItem::Reasoning { text } => {
            Some(text.clone())
        }
        TurnItem::Command {
            command,
            exit_code,
            output, .. } => {
            let mut text = command.clone();
            if let Some(code) = exit_code {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&format!("exit {code}"));
            }
            if let Some(output) = output.as_deref().filter(|output| !output.is_empty()) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(output);
            }
            Some(text)
        }
        TurnItem::FileChange {
            path,
            additions,
            deletions,
        } => {
            let mut text = path.display().to_string();
            if let Some(additions) = additions {
                text.push_str(&format!(" +{additions}"));
            }
            if let Some(deletions) = deletions {
                text.push_str(&format!(" -{deletions}"));
            }
            Some(text)
        }
        TurnItem::Plan { steps } => Some(
            steps
                .iter()
                .map(|step| step.text.clone())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        TurnItem::Error { message, .. } => Some(message.clone()),
        TurnItem::Notice { text } => Some(text.clone()),
        TurnItem::ApprovalReview(review) => Some(format!("{}\n{}", review.action_text(), review.reason.as_deref().unwrap_or(""))),
        TurnItem::McpCall { server, tool } => Some(format!("{server} {tool}")),
        TurnItem::OtherTool { name } => Some(name.clone()),
        TurnItem::Subagent { child } => Some(child.0.clone()),
        TurnItem::ProviderSubagent(_) | TurnItem::Attachment { .. } | TurnItem::Hook(_)
        | TurnItem::HookContext(_) | TurnItem::OutputImages { .. } | TurnItem::OutputPreviews { .. } => None,
    }
}


#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::session::{
        ApprovalKind, ApprovalRequest, GitContext, ModelSelection, SessionId, TokenUsage, Turn,
    };

    use super::*;

    const NOW: u64 = 1_700_000_000_000;

    fn bare(id: &str) -> Session {
        Session {
            id: SessionId(id.to_string()),
            agent: AgentKind::Codex,
            title: None,
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns: Vec::new(),
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: None,
        }
    }

    fn user_turn(index: u32, text: &str) -> Turn {
        turn(
            index,
            TurnStatus::Completed,
            vec![TurnItem::UserMessage {
                text: text.to_string(),
            }],
        )
    }

    fn turn(index: u32, status: TurnStatus, items: Vec<TurnItem>) -> Turn {
        Turn {
            index,
            status,
            started_at: None,
            completed_at: None,
            items,
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        }
    }

    fn titled(id: &str, title: &str) -> Session {
        let mut session = bare(id);
        session.title = Some(title.to_string());
        session
    }

    fn approval() -> ApprovalRequest {
        ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: String::new(),
            requested_at: None,
            call_id: String::new(),
        }
    }

    fn opened(agent: &str, id: &str, at: u64, count: u32) -> (ThreadRef, u64, u32) {
        (
            ThreadRef {
                agent: agent.to_string(),
                session_id: id.to_string(),
            },
            at,
            count,
        )
    }

    #[test]
    fn parse_words_phrases_quotes_and_spaces() {
        let query = Query::parse("  Foo   BAR\u{3000}Baz  ");
        assert_eq!(
            query.terms,
            vec![
                Term::Word("foo".into()),
                Term::Word("bar".into()),
                Term::Word("baz".into()),
            ]
        );

        let query = Query::parse("hello \"World  Of\" \"\" tail");
        assert_eq!(
            query.terms,
            vec![
                Term::Word("hello".into()),
                Term::Phrase("world  of".into()),
                Term::Word("tail".into()),
            ]
        );

        let query = Query::parse("pre \"unterminated end");
        assert_eq!(
            query.terms,
            vec![
                Term::Word("pre".into()),
                Term::Phrase("unterminated end".into()),
            ]
        );

        assert_eq!(
            Query::parse("\"ABC\"").terms,
            vec![Term::Phrase("abc".into())]
        );
        assert!(Query::parse("\"\"").terms.is_empty());
        assert!(Query::parse("   ").terms.is_empty());
        assert!(Query::parse("").terms.is_empty());
    }

    #[test]
    fn empty_query_matches_nothing() {
        let sessions = vec![titled("s", "anything")];
        for raw in ["", "   ", "\"\"", "\u{3000}"] {
            let results = search(&sessions, &Query::parse(raw), &Recents::default(), NOW);
            assert!(results.metadata.is_empty(), "{raw:?}");
            assert!(results.messages.is_empty(), "{raw:?}");
        }
    }

    #[test]
    fn metadata_is_case_insensitive_substring_across_fields() {
        let mut session = titled("s", "Read Category");
        session.git = Some(GitContext {
            branch: Some("Feature/Beta".into()),
            worktree: None,
        });
        session.cwd = Some(PathBuf::from("/Work/App"));
        let results = search(
            &[session],
            &Query::parse("CAT beta app"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(results.metadata.len(), 1);
        assert_eq!(results.metadata[0].field, Field::Title);
        assert!(results.messages.is_empty());

        let mut cwd_first = bare("c");
        cwd_first.title = Some("beta".into());
        cwd_first.cwd = Some(PathBuf::from("/work/alpha"));
        let results = search(
            &[cwd_first],
            &Query::parse("alpha beta"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(results.metadata[0].field, Field::Project);
        assert_eq!(results.metadata[0].rank, RANK_PROJECT);
    }

    #[test]
    fn message_hit_uses_turn_index_and_skips_non_messages() {
        let mut session = bare("s");
        session.turns = vec![
            turn(
                3,
                TurnStatus::Completed,
                vec![
                    TurnItem::Reasoning {
                        text: "alpha beta".into(),
                    },
                    TurnItem::Command {
                        context: Default::default(),
                        command: "echo".into(),
                        exit_code: Some(0),
                        output: Some("alpha beta".into()),
            end: crate::session::CommandEnd::Unspecified,
        },
                    TurnItem::AssistantMessage {
                        text: "ALPHA is here".into(),
                    },
                ],
            ),
            user_turn(9, "beta lands"),
        ];
        let results = search(
            &[session],
            &Query::parse("alpha beta"),
            &Recents::default(),
            NOW,
        );
        assert!(results.metadata.is_empty());
        assert_eq!(
            results.messages,
            vec![Hit {
                session: 0,
                field: Field::Message { turn: 3, item: 2 },
                rank: RANK_MESSAGE,
            }]
        );
    }

    #[test]
    fn metadata_hit_hides_the_same_session_in_messages() {
        let mut session = titled("s", "alpha beta");
        session.turns = vec![user_turn(0, "alpha beta")];
        let results = search(
            &[session],
            &Query::parse("alpha beta"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(results.metadata.len(), 1);
        assert!(results.messages.is_empty());
    }

    #[test]
    fn every_term_must_match() {
        let mut title_only = titled("t", "alpha");
        title_only.turns = vec![user_turn(0, "alpha")];
        let mut split = bare("m");
        split.turns = vec![user_turn(1, "alpha"), user_turn(2, "beta")];
        let results = search(
            &[title_only, split],
            &Query::parse("alpha beta"),
            &Recents::default(),
            NOW,
        );
        assert!(results.metadata.is_empty());
        assert_eq!(results.messages.len(), 1);
        assert_eq!(results.messages[0].session, 1);
        assert_eq!(
            results.messages[0].field,
            Field::Message { turn: 1, item: 0 }
        );
    }

    #[test]
    fn short_words_search_metadata_only() {
        let mut message = bare("m");
        message.turns = vec![user_turn(0, "ab 検索 検 あい 가나 가 hello")];
        let mut title = titled("t", "ab");
        title.updated_at = None;

        let ascii = search(
            &[message.clone(), title],
            &Query::parse("ab"),
            &Recents::default(),
            NOW,
        );
        assert!(ascii.messages.is_empty());
        assert_eq!(ascii.metadata.len(), 1);
        assert_eq!(ascii.metadata[0].session, 1);

        let han = search(&[message.clone()], &Query::parse("検索"), &Recents::default(), NOW);
        assert_eq!(han.messages.len(), 1);

        let one_han = search(
            &[message.clone(), titled("h", "検")],
            &Query::parse("検"),
            &Recents::default(),
            NOW,
        );
        assert!(one_han.messages.is_empty());
        assert_eq!(one_han.metadata.len(), 1);
        assert_eq!(one_han.metadata[0].field, Field::Title);

        let hira = search(&[message.clone()], &Query::parse("あい"), &Recents::default(), NOW);
        assert_eq!(hira.messages.len(), 1);

        let hangul = search(&[message.clone()], &Query::parse("가나"), &Recents::default(), NOW);
        assert_eq!(hangul.messages.len(), 1);
        let one_hangul = search(&[message.clone()], &Query::parse("가"), &Recents::default(), NOW);
        assert!(one_hangul.messages.is_empty());

        let mixed = search(
            &[message.clone()],
            &Query::parse("ab hello"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(mixed.messages.len(), 1);

        let short_phrase = search(&[message], &Query::parse("\"ab\""), &Recents::default(), NOW);
        assert_eq!(short_phrase.messages.len(), 1);
    }

    #[test]
    fn phrase_requires_the_exact_sequence() {
        let mut reordered = bare("r");
        reordered.turns = vec![user_turn(0, "bar foo")];
        let mut exact = bare("e");
        exact.turns = vec![user_turn(4, "see Foo Bar now")];
        let titled = titled("t", "foo bar baz");

        let phrase = Query::parse("\"foo bar\"");
        let results = search(
            &[reordered.clone(), exact.clone(), titled],
            &phrase,
            &Recents::default(),
            NOW,
        );
        assert_eq!(
            results
                .metadata
                .iter()
                .map(|hit| hit.session)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(results.messages.len(), 1);
        assert_eq!(results.messages[0].session, 1);
        assert_eq!(
            results.messages[0].field,
            Field::Message { turn: 4, item: 0 }
        );

        let words = search(
            &[reordered, exact],
            &Query::parse("foo bar"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(words.messages.len(), 2);
    }

    #[test]
    fn field_weight_orders_metadata_above_messages() {
        let mut message = bare("m");
        message.turns = vec![user_turn(0, "alpha")];
        let mut cwd = bare("c");
        cwd.cwd = Some(PathBuf::from("/work/alpha"));
        let mut branch = bare("b");
        branch.git = Some(GitContext {
            branch: Some("alpha".into()),
            worktree: None,
        });
        let title = titled("t", "Alpha");
        let sessions = vec![message, cwd, branch, title];
        let results = search(&sessions, &Query::parse("alpha"), &Recents::default(), NOW);
        let again = search(&sessions, &Query::parse("alpha"), &Recents::default(), NOW);
        assert_eq!(results, again);
        assert_eq!(
            results
                .metadata
                .iter()
                .map(|hit| (hit.session, hit.field, hit.rank))
                .collect::<Vec<_>>(),
            vec![
                (3, Field::Title, RANK_TITLE),
                (2, Field::Branch, RANK_BRANCH),
                (1, Field::Project, RANK_PROJECT),
            ]
        );
        assert_eq!(results.messages[0].session, 0);
        assert_eq!(results.messages[0].rank, RANK_MESSAGE);
    }

    #[test]
    fn activity_recency_and_recents_add_to_rank() {
        let mut pending = titled("pending", "alpha");
        pending.pending_approvals = vec![approval()];
        let idle = titled("idle", "alpha");
        let mut running = titled("running", "alpha");
        running.turns = vec![
            turn(0, TurnStatus::Completed, vec![]),
            turn(1, TurnStatus::Running, vec![]),
        ];
        let mut earlier = titled("earlier", "alpha");
        earlier.turns = vec![
            turn(0, TurnStatus::Running, vec![]),
            turn(1, TurnStatus::Completed, vec![]),
        ];
        let results = search(
            &[pending, idle, running, earlier],
            &Query::parse("alpha"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(
            results
                .metadata
                .iter()
                .map(|hit| (hit.session, hit.rank))
                .collect::<Vec<_>>(),
            vec![
                (0, RANK_TITLE + RANK_ACTIVE),
                (2, RANK_TITLE + RANK_ACTIVE),
                (1, RANK_TITLE),
                (3, RANK_TITLE),
            ]
        );

        let mut oldest = titled("old", "alpha");
        oldest.updated_at = Some(1_000);
        let mut middle = titled("mid", "alpha");
        middle.updated_at = Some(2_000);
        let mut newest = titled("new", "alpha");
        newest.updated_at = Some(3_000);
        let results = search(
            &[oldest, middle, newest],
            &Query::parse("alpha"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(
            results
                .metadata
                .iter()
                .map(|hit| (hit.session, hit.rank))
                .collect::<Vec<_>>(),
            vec![
                (2, RANK_TITLE + RECENCY_SPAN),
                (1, RANK_TITLE + 50),
                (0, RANK_TITLE),
            ]
        );

        let mut stamped = titled("stamped", "alpha");
        stamped.updated_at = Some(5_000);
        let missing = titled("missing", "alpha");
        let results = search(
            &[missing, stamped],
            &Query::parse("alpha"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(results.metadata[0].session, 1);
        assert_eq!(results.metadata[0].rank, RANK_TITLE + RECENCY_SPAN);
        assert_eq!(results.metadata[1].session, 0);
        assert_eq!(results.metadata[1].rank, RANK_TITLE);

        let mut low = titled("low", "alpha");
        low.updated_at = Some(0);
        let mut mid = titled("tie", "alpha");
        mid.updated_at = Some(1);
        let mut high = titled("high", "alpha");
        high.updated_at = Some(200);
        let results = search(
            &[low, mid, high],
            &Query::parse("alpha"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(results.metadata[0].session, 2);
        assert_eq!(results.metadata[1].session, 1);
        assert_eq!(results.metadata[1].rank, results.metadata[2].rank);
        assert_eq!(results.metadata[2].session, 0);

        let mut newest_message = bare("msg");
        newest_message.turns = vec![user_turn(0, "alpha")];
        newest_message.updated_at = Some(3_000);
        let mut oldest_title = titled("title", "alpha");
        oldest_title.updated_at = Some(1_000);
        let results = search(
            &[oldest_title, newest_message],
            &Query::parse("alpha"),
            &Recents::default(),
            NOW,
        );
        assert_eq!(results.metadata[0].rank, RANK_TITLE);
        assert_eq!(results.messages[0].rank, RANK_MESSAGE + RECENCY_SPAN);

        let plain = titled("plain", "alpha");
        let mut hot = titled("hot", "alpha");
        hot.id = SessionId("hot".into());
        let recent = Recents {
            opened: vec![opened("codex", "hot", NOW, 10)],
        };
        let results = search(&[plain, hot.clone()], &Query::parse("alpha"), &recent, NOW);
        assert_eq!(results.metadata[0].session, 1);
        assert_eq!(results.metadata[0].rank, RANK_TITLE + RECENT_TIME_MAX + RECENT_COUNT_MAX);
        assert_eq!(results.metadata[1].rank, RANK_TITLE);

        hot.turns = vec![turn(0, TurnStatus::Running, vec![])];
        hot.updated_at = Some(9);
        let results = search(std::slice::from_ref(&hot), &Query::parse("alpha"), &recent, NOW);
        assert_eq!(
            results.metadata[0].rank,
            RANK_TITLE + RANK_ACTIVE + RECENCY_SPAN + RECENT_TIME_MAX + RECENT_COUNT_MAX
        );
    }

    #[test]
    fn recents_boost_scales_time_and_count() {
        let session = titled("hot", "alpha");
        assert_eq!(Recents::default().boost(&session, NOW), 0);

        let boost = |at, count| {
            Recents {
                opened: vec![opened("codex", "hot", at, count)],
            }
            .boost(&session, NOW)
        };
        assert_eq!(boost(NOW, 1), 60 + 4);
        assert_eq!(boost(NOW - RECENT_DAY_MS, 0), 60);
        assert_eq!(boost(NOW - RECENT_WINDOW_MS, 0), 0);
        assert_eq!(boost(NOW - RECENT_WINDOW_MS - 1, 10), 40);
        assert_eq!(boost(NOW - RECENT_WINDOW_MS - 1, 11), 40);
        assert_eq!(boost(NOW - RECENT_WINDOW_MS - 1, 5), 20);

        let age = (RECENT_DAY_MS + RECENT_WINDOW_MS) / 2;
        assert_eq!(boost(NOW - age, 0), 30);

        let other = Recents {
            opened: vec![opened("claude", "hot", NOW, 10)],
        };
        assert_eq!(other.boost(&session, NOW), 0);

        let mut custom = bare("sai-1");
        custom.agent = AgentKind::Other("sai".into());
        let recent = Recents {
            opened: vec![opened("sai", "sai-1", NOW, 0)],
        };
        assert_eq!(recent.boost(&custom, NOW), 60);
        assert_eq!(agent_label(&AgentKind::OpenCode), "opencode");
        assert_eq!(ThreadRef::from_session(&session).agent, "codex");
        assert_eq!(ThreadRef::from_session(&session).session_id, "hot");
    }

    #[test]
    fn duplicate_opens_use_the_latest() {
        let session = titled("hot", "alpha");
        let recent = Recents {
            opened: vec![
                opened("codex", "hot", NOW - RECENT_WINDOW_MS - 5, 10),
                opened("codex", "hot", NOW, 0),
            ],
        };
        assert_eq!(recent.boost(&session, NOW), 60);
    }

    #[test]
    fn snippet_keeps_char_boundaries() {
        assert_eq!(snippet("あいうえお", &Query::parse("う"), 1), "…う…");
        assert_eq!(snippet("あいうえお", &Query::parse("あ"), 2), "あい…");
        assert_eq!(snippet("あいうえお", &Query::parse("お"), 2), "…えお");
        assert_eq!(snippet("あい", &Query::parse("あ"), 10), "あい");
        assert_eq!(snippet("あい", &Query::parse("zzz"), 1), "あ…");
        assert_eq!(snippet("Hello", &Query::parse("HELLO"), 10), "Hello");
        assert_eq!(snippet("abcd", &Query::parse("ab"), 0), "");
        assert_eq!(snippet("", &Query::parse("a"), 4), "");

        let text = "zzzz alpha zzzz beta";
        let got = snippet(text, &Query::parse("beta alpha"), 5);
        assert_eq!(got, "…z alp…");
        assert!(got.contains("alp"));
    }

    #[test]
    fn pr_and_project_hits_and_deleted_are_skipped() {
        let mut by_pr = bare("pr");
        by_pr.title = Some("unrelated".into());
        let mut by_cwd = bare("path");
        by_cwd.cwd = Some(std::path::PathBuf::from("/tmp/example/demo"));
        let mut hidden = titled("hid", "secret-pr-title");
        hidden.cwd = Some(std::path::PathBuf::from("/tmp/example/secret"));
        let sessions = vec![by_pr, by_cwd, hidden];
        let mut store = MetaStore::default();
        store.link(
            ThreadKey::of(&sessions[0]),
            PrLink {
                kind: crate::prlink::LinkKind::Pr,
                number: 12,
                url: "https://github.com/example-repo/pull/12".into(),
                title: Some("fix typo".into()),
                state: crate::prlink::PrState::Open,
            },
            1,
        );
        store.delete(ThreadKey::of(&sessions[2]), 2);

        let pr_hit = search_in(&sessions, &Query::parse("#12"), &Recents::default(), NOW, Some(&store));
        assert_eq!(pr_hit.metadata[0].session, 0);
        assert_eq!(pr_hit.metadata[0].field, Field::Pr);

        let project = search_in(&sessions, &Query::parse("demo"), &Recents::default(), NOW, Some(&store));
        assert_eq!(project.metadata[0].session, 1);
        assert_eq!(project.metadata[0].field, Field::Project);

        let skipped = search_in(
            &sessions,
            &Query::parse("secret-pr-title"),
            &Recents::default(),
            NOW,
            Some(&store),
        );
        assert!(skipped.metadata.is_empty());
        let still = search(&sessions, &Query::parse("secret-pr-title"), &Recents::default(), NOW);
        assert_eq!(still.metadata[0].session, 2);
    }

    #[test]
    fn hits_in_session_finds_messages_and_command_output() {
        let mut session = titled("sess-find", "README");
        session.turns = vec![
            turn(
                0,
                TurnStatus::Completed,
                vec![
                    TurnItem::UserMessage {
                        text: "README のセットアップ手順を更新".into(),
                    },
                    TurnItem::AssistantMessage {
                        text: "## 方針

- ミドルウェアを追加
".into(),
                    },
                    TurnItem::Command {
                        context: Default::default(),
                        command: "git diff".into(),
                        exit_code: Some(0),
                        output: Some("fn limit() {}
".into()),
            end: crate::session::CommandEnd::Unspecified,
        },
                ],
            ),
        ];
        let hits = hits_in_session(&session, &Query::parse("ミドルウェア"));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].turn, 0);
        assert_eq!(hits[0].item, 1);
        assert!(hits[0].snippet.contains("ミドルウェア"), "{:?}", hits[0].snippet);

        let hits = hits_in_session(&session, &Query::parse("limit"));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].item, 2);
        assert!(hits[0].snippet.contains("limit"), "{:?}", hits[0].snippet);

        let hits = hits_in_session(&session, &Query::parse("いない語"));
        assert!(hits.is_empty());
        assert!(hits_in_session(&session, &Query::parse("")).is_empty());
    }

    #[test]
    fn match_spans_finds_ascii_and_cjk_and_merges() {
        let text = "fn limit() {}";
        assert_eq!(match_spans(text, &Query::parse("limit")), vec![(3, 8)]);
        assert_eq!(match_spans(text, &Query::parse("LIMIT")), vec![(3, 8)]);
        assert_eq!(match_spans(text, &Query::parse("fn limit")), vec![(0, 2), (3, 8)]);
        let cjk = "・ミドルウェアを追加";
        let spans = match_spans(cjk, &Query::parse("ミドルウェア"));
        assert_eq!(spans.len(), 1);
        assert_eq!(&cjk[spans[0].0..spans[0].1], "ミドルウェア");
        assert!(match_spans(text, &Query::parse("")).is_empty());
        assert!(match_spans("", &Query::parse("limit")).is_empty());
        let twice = "limit then LIMIT";
        assert_eq!(
            match_spans(twice, &Query::parse("limit")),
            vec![(0, 5), (11, 16)]
        );
    }
}
