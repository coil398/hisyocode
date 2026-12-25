use crate::session::{AgentKind, Session, TurnItem, TurnStatus};
use crate::threads::{self, MetaStore, ThreadKey};
use crate::git::prlink::PrLink;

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
#[cfg(test)]
fn search(sessions: &[Session], query: &Query, recent: &Recents, now: u64) -> Results {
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
mod tests;
