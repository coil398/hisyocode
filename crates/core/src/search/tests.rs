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
        user_message_sends: Default::default(), user_message_texts: Default::default(),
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
            kind: crate::git::prlink::LinkKind::Pr,
            number: 12,
            url: "https://github.com/example-repo/pull/12".into(),
            title: Some("fix typo".into()),
            state: crate::git::prlink::PrState::Open,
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
