use hisyocode_core::ui_prefs::TranscriptDetail;
use std::{collections::VecDeque, path::PathBuf};

use hisyocode_core::{
    agent::{bound, parse_slash, ITEM_TEXT_MAX_BYTES},
    session::{Session, TurnItem},
    threads::ThreadKey,
};

use super::{PromptStash, RootView};
use crate::session_list::{user_message_attachments, TranscriptRow};

pub(crate) struct PendingPrompt {
    pub(crate) id: usize,
    pub(crate) item: TurnItem,
    pub(crate) images: Vec<PathBuf>,
    pub(crate) receipt_unconfirmed: bool,
    claude: bool,
    pub(in crate::root) send_id: Option<String>,
    // Only match items appended after the history visible when sending.
    from: (u32, usize),
}

impl RootView {
    pub(in crate::root) fn show_pending_prompt(
        &mut self,
        key: &ThreadKey,
        text: &str,
        images: &[PathBuf],
        reveal: bool,
    ) -> Option<usize> {
        if parse_slash(text).is_some() {
            return None;
        }
        let selected = self.displayed_key().as_ref() == Some(key);
        let session = if selected {
            self.transcript_session()
        } else {
            self.sidebar_session(key)
        }?;
        let from = session
            .turns
            .last()
            .map_or((0, 0), |turn| (turn.index, turn.items.len()));
        let claude = self.pending_provider_switch_for(key).map_or(
            self.active_switch_session(session).agent == hisyocode_core::session::AgentKind::Claude,
            |pending| pending.provider == "claude",
        );
        let id = self.next_pending_prompt;
        self.next_pending_prompt += 1;
        let text = if text.trim().is_empty() {
            String::new()
        } else {
            bound(text, ITEM_TEXT_MAX_BYTES)
        };
        self.pending_prompts
            .entry(key.clone())
            .or_default()
            .push(PendingPrompt {
                id,
                from,
                claude,
                send_id: None,
                receipt_unconfirmed: false,
                item: TurnItem::UserMessage { text },
                images: images.to_vec(),
            });
        if selected {
            if self.message_jump.is_some() {
                self.follow_latest_message();
            }
            if reveal {
                self.reveal_pending_prompt = Some((key.clone(), id));
            }
        }
        Some(id)
    }

    /// The bubble already waiting for this send, or a new one that the same send confirms.
    pub(in crate::root) fn bubble_for_resend(&mut self, key: &ThreadKey, prompt: &hisyocode_core::agent::SentPrompt) -> Option<usize> {
        let waiting = |prompts: &Vec<PendingPrompt>| prompts.iter()
            .find(|pending| pending.send_id.is_some() && pending.send_id == prompt.send_id).map(|pending| pending.id);
        if let Some(id) = self.pending_prompts.get(key).and_then(waiting) {
            return Some(id);
        }
        let id = self.show_pending_prompt(key, &prompt.shown_text(), &prompt.images, false)?;
        if let Some(pending) = self.pending_prompts.get_mut(key).and_then(|prompts| prompts.last_mut()) {
            pending.send_id.clone_from(&prompt.send_id);
        }
        Some(id)
    }

    pub(in crate::root) fn track_pending_send(&mut self, key: &ThreadKey, id: Option<usize>) -> Option<String> {
        let id = id?;
        let prompt = self.pending_prompts.get_mut(key)?.iter_mut().find(|prompt| prompt.id == id)?;
        prompt.claude.then(|| prompt.send_id.get_or_insert_with(|| uuid::Uuid::new_v4().to_string()).clone())
    }

    pub(in crate::root) fn mark_receipt_unconfirmed(&mut self, key: &ThreadKey, id: usize) -> bool {
        let Some(prompt) = self.pending_prompts.get_mut(key)
            .and_then(|prompts| prompts.iter_mut().find(|prompt| prompt.id == id))
        else { return false };
        !std::mem::replace(&mut prompt.receipt_unconfirmed, true)
    }

    pub(in crate::root) fn remove_pending_prompt(&mut self, key: &ThreadKey, id: Option<usize>) {
        let Some(id) = id else { return };
        if self.reveal_pending_prompt.as_ref().is_some_and(|(thread, prompt)| thread == key && *prompt == id) {
            self.reveal_pending_prompt = None;
        }
        if let Some(prompts) = self.pending_prompts.get_mut(key) {
            prompts.retain(|prompt| prompt.id != id);
            if prompts.is_empty() {
                self.pending_prompts.remove(key);
            }
        }
    }

    pub(in crate::root) fn restore_sent_draft(&mut self, recovered: PromptStash) {
        let current = PromptStash {
            draft: std::mem::take(&mut self.composer.draft),
            attachments: std::mem::take(&mut self.composer.attachments),
        };
        let draft = merge_recovered_draft(recovered, current);
        self.composer.set_draft(draft.draft);
        self.composer.attachments = draft.attachments;
    }

    pub(in crate::root) fn recover_failed_send(&mut self, key: ThreadKey, mut draft: PromptStash, error: String) {
        // The rest of a resend would fail the same way. Return them together, in the order they were sent.
        let (resends, waiting): (VecDeque<_>, VecDeque<_>) = self.queued_local_sends.remove(&key)
            .unwrap_or_default().into_iter().partition(|send| send.resend);
        if !waiting.is_empty() {
            self.queued_local_sends.insert(key.clone(), waiting);
        }
        for send in resends {
            self.remove_pending_prompt(&key, send.pending);
            if let Some(next) = send.draft {
                draft = merge_recovered_draft(draft, next);
            }
        }
        if let Some((earlier, _)) = self.failed_send_drafts.remove(&key) {
            draft = merge_recovered_draft(earlier, draft);
        }
        if self.displayed_key().as_ref() == Some(&key) {
            self.failed_send_drafts.insert(key, (draft, error));
            self.restore_failed_send_draft();
        } else {
            let current = self.conversation_draft(&key);
            self.save_conversation_draft(&key, merge_recovered_draft(draft, current));
            let _ = self.thread_failed(Some(key), error);
        }
    }

    pub(in crate::root) fn restore_failed_send_draft(&mut self) {
        if self.failed_send_drafts.is_empty() || self.queue_editing.is_some() {
            return;
        }
        let Some(key) = self.displayed_key() else {
            return;
        };
        if let Some((draft, error)) = self.failed_send_drafts.remove(&key) {
            self.restore_sent_draft(draft);
            let _ = self.thread_failed(Some(key), error);
        }
    }

    pub(in crate::root) fn reconcile_background_prompts(&mut self) {
        let selected = self.displayed_key();
        let remotes = &self.remotes;
        let list = &self.list;
        self.pending_prompts.retain(|key, prompts| {
            if selected.as_ref() != Some(key) {
                if let Some(session) = Self::session_for_key(remotes, list, key) {
                    let mut rows = crate::session_list::transcript_rows(
                        session,
                        TranscriptDetail::Replies,
                        None,
                        None,
                    );
                    reconcile_prompts(session, prompts, &mut rows, |_, _| {});
                }
            }
            !prompts.is_empty()
        });
    }
}

pub(in crate::root) fn merge_recovered_draft(mut recovered: PromptStash, current: PromptStash) -> PromptStash {
    if !current.draft.is_empty() {
        if !recovered.draft.is_empty() {
            recovered.draft.push_str("\n\n");
        }
        recovered.draft.push_str(&current.draft);
    }
    for attachment in current.attachments {
        if !recovered.attachments.iter().any(|item| item.path == attachment.path) {
            recovered.attachments.push(attachment);
        }
    }
    recovered
}

/// A replay can contain the user item before its attachments. Keep the local
/// bubble there until all its content arrives or replay confirms the send ID.
/// Report each confirmed prompt with the row that takes its place.
pub(in crate::root) fn reconcile_prompts(
    session: &Session,
    prompts: &mut Vec<PendingPrompt>,
    rows: &mut Vec<TranscriptRow>,
    mut confirmed: impl FnMut(usize, &TranscriptRow),
) {
    let mut from = (0, 0);
    prompts.retain_mut(|prompt| {
        prompt.from = prompt.from.max(from);
        let TurnItem::UserMessage { text } = &prompt.item else { unreachable!("pending prompt item") };
        let text = text.trim();
        let mut attachment_echo = None;
        let user_echo = rows.iter().enumerate().find_map(|(row_index, row)| {
            let (turn_index, item_index) = match row {
                TranscriptRow::Item(turn, item) => (*turn, *item),
                TranscriptRow::Attachments { turn, range } if !prompt.images.is_empty() => {
                    (*turn, range.start)
                }
                _ => return None,
            };
            let turn = &session.turns[turn_index];
            let position = (turn.index, item_index + 1);
            if let Some(wanted) = &prompt.send_id {
                return (matches!(row, TranscriptRow::Item(..))
                    && turn.user_message_sends.get(&item_index) == Some(wanted))
                    .then_some((row_index, position, true));
            }
            if (turn.index, item_index) < prompt.from {
                return None;
            }
            let paths = match row {
                TranscriptRow::Item(..) => {
                    let TurnItem::UserMessage { text: actual } = &turn.items[item_index] else {
                        return None;
                    };
                    if !user_text_matches(actual, text) {
                        return None;
                    }
                    user_message_attachments(turn, item_index)
                }
                TranscriptRow::Attachments { range, .. } => turn.items[range.clone()]
                    .iter()
                    .filter_map(|item| match item {
                        TurnItem::Attachment { path } => Some(path.clone()),
                        _ => None,
                    })
                    .collect(),
                _ => unreachable!(),
            };
            let complete = prompt.images.iter().all(|path| paths.contains(path));
            if matches!(row, TranscriptRow::Attachments { .. }) {
                if prompt.images.iter().any(|image| paths.contains(image)) {
                    attachment_echo.get_or_insert((
                        row_index,
                        position,
                        complete && text.is_empty(),
                    ));
                }
                return None;
            }
            Some((row_index, position, complete))
        });
        let echo = user_echo.or(attachment_echo);
        // Codex can report consecutive image-only sends as one row, then echo empty
        // user messages. Consume the actual attachment positions, one send at a time.
        if text.is_empty() && prompt.send_id.is_none() && !prompt.images.is_empty() {
            if let Some(next) = image_receipt(session, prompt) {
                if let Some((row_index, _, true)) = echo {
                    confirmed(prompt.id, &rows[row_index]);
                }
                from = next;
                return false;
            }
        }
        if let Some((row_index, next, complete)) = echo {
            from = next;
            if complete {
                confirmed(prompt.id, &rows[row_index]);
                return false;
            }
            rows[row_index] = TranscriptRow::Pending(prompt.id);
        } else if let Some(next) = delivered_echo(session, prompt, text) {
            from = next;
            return false;
        } else {
            rows.push(TranscriptRow::Pending(prompt.id));
        }
        true
    });
}

fn image_receipt(session: &Session, prompt: &PendingPrompt) -> Option<(u32, usize)> {
    let (first_turn, first_item) = prompt.from;
    session.turns.iter().filter(|turn| turn.index >= first_turn).find_map(|turn| {
        let start = if turn.index == first_turn { first_item } else { 0 };
        let mut items = turn.items.iter().enumerate().skip(start);
        let mut next = start;
        for image in &prompt.images {
            let (index, _) = items.find(|(_, item)| {
                matches!(item, TurnItem::Attachment { path } if path == image)
            })?;
            next = index + 1;
        }
        Some((turn.index, next))
    })
}

fn user_text_matches(actual: &str, text: &str) -> bool {
    actual.trim() == text
        || (actual.len() > ITEM_TEXT_MAX_BYTES && bound(actual, ITEM_TEXT_MAX_BYTES).trim() == text)
}

fn delivered_echo(session: &Session, prompt: &PendingPrompt, text: &str) -> Option<(u32, usize)> {
    if let Some(wanted) = &prompt.send_id {
        return session.turns.iter().find_map(|turn| {
            turn.user_message_sends.iter().find_map(|(&item, id)| {
                (id == wanted).then_some((turn.index, item + 1))
            })
        });
    }
    session.turns.iter().find_map(|turn| {
        if turn.items.is_empty() {
            return turn.user_message_texts.iter().find_map(|(&item, actual)| {
                ((turn.index, item) >= prompt.from && user_text_matches(actual, text))
                    .then_some((turn.index, item + 1))
            });
        }
        turn.items.iter().enumerate().find_map(|(item, entry)| {
            if (turn.index, item) < prompt.from {
                return None;
            }
            let TurnItem::UserMessage { text: actual } = entry else {
                return None;
            };
            if !user_text_matches(actual, text) {
                return None;
            }
            let paths = user_message_attachments(turn, item);
            prompt.images.iter().all(|path| paths.contains(path)).then_some((turn.index, item + 1))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, FakeAdapter, FakeScript, ItemKind, ProviderId, StartParams, Supervisor, ThreadEvent};
    use hisyocode_core::event_replay::{self, History, ThreadMeta};
    use hisyocode_core::session::{PermissionMode, TurnStatus};
    use std::{fs, io::Write, sync::Arc};

    #[test]
    fn claude_resume_keeps_the_interrupted_notification_before_the_sent_message() {
        const EVENTS: &str = include_str!("../../../../core/tests/fixtures/claude/resume-after-notification.jsonl");
        const NATIVE: &str = include_str!("../../../../core/tests/fixtures/claude/resume-after-notification-native.jsonl");
        const TEXT: &str = "そしたらこれはどこから見える想定？";
        let records: Vec<ThreadEvent> = EVENTS.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let id = records[0].thread_id.clone();
        let before_resume = records.partition_point(|record| record.seq <= 824);
        let before_turn = records.partition_point(|record| record.seq < 834);
        let echo = records.partition_point(|record| record.seq < 835);
        let home = tempfile::tempdir().unwrap();
        let log = hisyocode_core::events::log_path(home.path(), &id.0).unwrap();
        let native_id = "28ca24c3-ff07-45c3-98c2-0dab6e8884b5";
        let native = home.path().join(format!(".claude/projects/fixture/{native_id}.jsonl"));
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        fs::write(&native, NATIVE).unwrap();
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        event_replay::save_meta(home.path(), &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: id.0.clone(),
            agent: "claude".into(),
            cwd: Some(home.path().to_string_lossy().into_owned()),
            location: None,
            title: None,
            native_session_id: Some(native_id.into()),
            model: None,
            parent: None,
        }).unwrap();
        let append = |events: &[ThreadEvent]| {
            let mut file = fs::OpenOptions::new().create(true).append(true).open(&log).unwrap();
            for record in events {
                serde_json::to_writer(&mut file, record).unwrap();
                writeln!(file).unwrap();
            }
        };
        append(&records[..before_resume]);
        let mut history = History::new(home.path(), &id.0);
        history.refresh().unwrap();
        history.set_window(0..records.len()).unwrap();

        let before = history.snapshot(None).0;
        let key = ThreadKey::of(&before);
        let mut root = RootView::with_sessions(vec![before.clone()]);
        root.show_pending_prompt(&key, TEXT, &[], false).unwrap();
        let project = |session: &Session, root: &mut RootView| {
            let mut rows = crate::session_list::transcript_rows(session, TranscriptDetail::Replies, None, None);
            if let Some(prompts) = root.pending_prompts.get_mut(&key) {
                reconcile_prompts(session, prompts, &mut rows, |_, _| {});
            }
            rows
        };
        let assert_order = |session: &Session, rows: &[TranscriptRow], expected| {
            let interrupted: Vec<_> = session.turns.iter().enumerate().filter_map(|(pos, turn)| {
                crate::session_list::interrupted_message_index(turn).map(|item| (pos, item))
            }).collect();
            let &[(interrupted_turn, interrupted_item)] = interrupted.as_slice() else {
                panic!("expected one interrupted message, got {interrupted:?}");
            };
            assert_eq!(session.turns.iter().filter(|turn| turn.status == TurnStatus::Interrupted).count(), 1);
            assert!(session.turns[interrupted_turn].completed_at.is_none());
            assert!(matches!(session.turns[interrupted_turn].items[interrupted_item], TurnItem::AssistantMessage { .. }));
            assert!(!session.turns[interrupted_turn].items.iter().any(|item| matches!(item, TurnItem::UserMessage { .. })));
            let messages: Vec<_> = rows.iter().enumerate().filter(|(_, row)| match row {
                TranscriptRow::Pending(_) => true,
                TranscriptRow::Item(turn, item) => matches!(&session.turns[*turn].items[*item],
                    TurnItem::UserMessage { text } if text == TEXT),
                _ => false,
            }).collect();
            let &[(message_row, message)] = messages.as_slice() else {
                panic!("expected one sent message, got {messages:?}");
            };
            assert_eq!(matches!(message, TranscriptRow::Pending(_)), expected);
            let last_work = rows.iter().rposition(|row| matches!(row,
                TranscriptRow::WorkLog { turn, open: false, .. } if *turn == interrupted_turn)).unwrap();
            assert!(last_work < message_row);
        };
        assert_order(&before, &project(&before, &mut root), true);

        // The replacement process can already be live while Started is still absent from disk.
        let mut script = FakeScript::new(native_id);
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let params = StartParams {
            project: None,
            side_session: false,
            account_profile: None,
            cwd: home.path().to_owned(), initial_prompt: None, resume_native_id: Some(native_id.into()),
            permission_mode: PermissionMode::Supervised, additional_folders: Vec::new(),
            model: None, effort: None, fork_from_native_id: None, service_tier: None, location: Default::default(),
        };
        supervisor.resume_owned(&ProviderId("claude".into()), params, id.clone(), 824).unwrap();
        let resuming = history.snapshot(Some(&supervisor)).0;
        assert_order(&resuming, &project(&resuming, &mut root), true);

        append(&records[before_resume..before_turn]);
        history.refresh().unwrap();
        let before_echo = history.snapshot(None).0;
        assert_order(&before_echo, &project(&before_echo, &mut root), true);
        append(&records[before_turn..]);
        history.refresh().unwrap();
        let complete = history.snapshot(None).0;
        assert_order(&complete, &project(&complete, &mut root), false);
        assert!(root.pending_prompts[&key].is_empty());
        assert_eq!(complete, event_replay::replay(home.path(), &id.0).unwrap());

        let record = |seq| records.iter().find(|record| record.seq == seq).unwrap().clone();
        let resumed_turn = match record(834).event {
            AgentEvent::TurnStarted { turn_id } => turn_id,
            _ => unreachable!(),
        };
        append(&[record(717), record(730)]);
        let mut replayed = [record(721), record(730), record(737)];
        for (index, event) in replayed.iter_mut().enumerate() {
            event.seq = 993 + index as u64;
            event.at_ms = records.last().unwrap().at_ms;
            match &mut event.event {
                AgentEvent::Item { turn_id, .. } | AgentEvent::Delta { turn_id, .. } => turn_id.clone_from(&resumed_turn),
                _ => unreachable!(),
            }
        }
        append(&replayed);
        history.refresh().unwrap();
        let deduped = history.snapshot(None).0;
        assert_eq!(deduped, complete);
        assert_eq!(deduped, event_replay::replay(home.path(), &id.0).unwrap());
        assert_order(&deduped, &project(&deduped, &mut root), false);

        // Apply the current send token to the captured echo. Identical text from a
        // different send cannot consume the pending bubble.
        let mut tracked = RootView::with_sessions(vec![before]);
        let tracked_id = tracked.show_pending_prompt(&key, TEXT, &[], false);
        let send_id = tracked.track_pending_send(&key, tracked_id).unwrap();
        assert!(project(&complete, &mut tracked).contains(&TranscriptRow::Pending(tracked_id.unwrap())));
        let mut tagged = records;
        assert!(matches!(&mut tagged[echo].event,
            AgentEvent::Item { kind: ItemKind::UserMessage, item_id, .. }
            if item_id.ends_with("-user")));
        if let AgentEvent::Item { item_id, .. } = &mut tagged[echo].event {
            *item_id = format!("hisyocode-send:{send_id}");
        }
        fs::write(&log, "").unwrap();
        append(&tagged);
        let tagged = event_replay::replay(home.path(), &id.0).unwrap();
        assert_order(&tagged, &project(&tagged, &mut tracked), false);
        assert!(tracked.pending_prompts[&key].is_empty());
    }

    /// 「すぐ送る」で作業中の Claude に送った文は、Claude が取り込んだ所の項目で置き換わり、
    /// 返信の下に送信中の行として残らない。
    #[test]
    fn a_follow_up_taken_into_the_running_claude_turn_replaces_its_pending_row_in_place() {
        let mut session = super::super::test_session("follow", "follow", TurnStatus::Running);
        session.agent = hisyocode_core::session::AgentKind::Claude;
        session.turns[0].items = vec![
            TurnItem::UserMessage { text: "first".into() },
            TurnItem::AssistantMessage { text: "working".into() },
        ];
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        let image = PathBuf::from("/tmp/follow-up.png");
        let pending = root.show_pending_prompt(&key, "follow-up", std::slice::from_ref(&image), false);
        let send_id = root.track_pending_send(&key, pending).expect("Claude send id");
        session.turns[0].items.push(TurnItem::Attachment { path: image.clone() });
        session.turns[0].items.push(TurnItem::UserMessage { text: "follow-up".into() });
        session.turns[0].user_message_sends.insert(3, send_id);
        session.turns[0].items.push(TurnItem::AssistantMessage { text: "answer".into() });
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        let mut rows = crate::session_list::transcript_rows(&session, TranscriptDetail::Replies, None, None);
        reconcile_prompts(&session, prompts, &mut rows, |_, _| {});
        assert!(prompts.is_empty());
        assert!(!rows.iter().any(|row| matches!(row, TranscriptRow::Pending(_))), "{rows:?}");
        let at = |item| rows.iter().position(|row| *row == TranscriptRow::Item(0, item)).unwrap();
        assert!(at(3) < at(4), "{rows:?}");
        assert_eq!(user_message_attachments(&session.turns[0], 3), vec![image]);
    }

    #[test]
    fn remote_claude_echoes_confirm_only_the_matching_send() {
        let mut session = super::super::test_session("remote", "remote", TurnStatus::Running);
        session.agent = hisyocode_core::session::AgentKind::Claude;
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        let mut pending = [
            ("same prompt", "first.png"),
            ("same prompt", "second.png"),
            ("", "image-only.png"),
        ].map(|(text, name)| {
            let local = PathBuf::from("/client").join(name);
            let id = root.show_pending_prompt(&key, text, &[local], false).unwrap();
            let send_id = root.track_pending_send(&key, Some(id)).unwrap();
            (id, send_id, text)
        });

        // An unconfirmed send stays recoverable and a late exact echo clears it,
        // without clearing another pending send with the same text.
        assert!(root.mark_receipt_unconfirmed(&key, pending[0].0));
        assert!(!root.mark_receipt_unconfirmed(&key, pending[0].0));
        assert!(root.pending_prompts[&key][0].receipt_unconfirmed);
        assert!(!root.pending_prompts[&key][1].receipt_unconfirmed);
        pending.swap(0, 1);
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        for (index, (id, send_id, text)) in pending.iter().enumerate() {
            let turn = &mut session.turns[0];
            let stored = PathBuf::from("/server/remote-images").join(format!("{send_id}.png"));
            turn.items.push(TurnItem::Attachment { path: stored.clone() });
            let item = turn.items.len();
            turn.items.push(TurnItem::UserMessage { text: (*text).into() });
            turn.user_message_sends.insert(item, send_id.clone());

            let mut rows = crate::session_list::transcript_rows(&session, TranscriptDetail::Replies, None, None);
            let echo = TranscriptRow::Item(0, item);
            let mut confirmed = Vec::new();
            reconcile_prompts(&session, prompts, &mut rows, |id, row| confirmed.push((id, row.clone())));
            assert_eq!(confirmed, [(*id, echo.clone())]);
            assert!(rows.contains(&echo));
            assert_eq!(user_message_attachments(&session.turns[0], item), vec![stored]);
            for (expected, _, _) in &pending[index + 1..] {
                assert!(rows.contains(&TranscriptRow::Pending(*expected)), "{rows:?}");
            }
            assert_eq!(prompts.len(), pending.len() - index - 1);
        }
    }

    #[test]
    fn consecutive_image_sends_are_confirmed_even_when_history_groups_them() {
        let mut session = super::super::test_session("images", "images", TurnStatus::Running);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        let images = ["first.png", "second.png"].map(PathBuf::from);
        for path in &images {
            root.show_pending_prompt(&key, "", std::slice::from_ref(path), false).unwrap();
        }
        let original = root.pending_prompts.get_mut(&key).unwrap();
        let project = |session: &Session, prompts: &mut Vec<PendingPrompt>| {
            let mut rows = crate::session_list::transcript_rows(session, TranscriptDetail::Replies, None, None);
            reconcile_prompts(session, prompts, &mut rows, |_, _| {});
            rows
        };
        session.turns[0].items.push(TurnItem::Attachment { path: images[0].clone() });
        project(&session, original);
        assert_eq!(original.len(), 1);
        assert_eq!(original[0].images, [images[1].clone()]);
        session.turns[0].items.push(TurnItem::Attachment { path: images[1].clone() });
        assert_eq!(project(&session, original), [TranscriptRow::Attachments { turn: 0, range: 0..2 }]);
        assert!(original.is_empty());

        // The first refresh may arrive after both empty messages as well.
        for path in &images {
            root.show_pending_prompt(&key, "", std::slice::from_ref(path), false).unwrap();
            session.turns[0].items.push(TurnItem::UserMessage { text: String::new() });
        }
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        let rows = project(&session, prompts);
        assert!(prompts.is_empty(), "{rows:?}");
        assert!(!rows.iter().any(|row| matches!(row, TranscriptRow::Pending(_))));
    }

    #[test]
    fn repeated_text_matches_once_and_keeps_images_while_replay_catches_up() {
        let mut session = super::super::test_session("repeat", "repeat", TurnStatus::Running);
        let user = TurnItem::UserMessage {
            text: "same prompt".into(),
        };
        session.turns[0].items.push(user.clone());
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        let image = PathBuf::from("/tmp/image.png");
        let first = root
            .show_pending_prompt(&key, "same prompt", std::slice::from_ref(&image), false)
            .unwrap();
        let second = root.show_pending_prompt(&key, "same prompt", &[], false).unwrap();
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        let project = |session: &Session, prompts: &mut Vec<PendingPrompt>| {
            let mut rows =
                crate::session_list::transcript_rows(session, TranscriptDetail::Replies, None, None);
            reconcile_prompts(session, prompts, &mut rows, |_, _| {});
            rows
        };
        assert_eq!(
            project(&session, prompts),
            [
                TranscriptRow::Item(0, 0),
                TranscriptRow::Pending(first),
                TranscriptRow::Pending(second),
            ]
        );
        session.turns[0].items.push(user.clone());
        assert_eq!(
            project(&session, prompts),
            [
                TranscriptRow::Item(0, 0),
                TranscriptRow::Pending(first),
                TranscriptRow::Pending(second),
            ]
        );
        session.turns[0]
            .items
            .push(TurnItem::Attachment { path: image });
        assert_eq!(
            project(&session, prompts),
            [
                TranscriptRow::Item(0, 0),
                TranscriptRow::Item(0, 1),
                TranscriptRow::Pending(second),
            ]
        );
        assert_eq!(
            project(&session, prompts),
            [
                TranscriptRow::Item(0, 0),
                TranscriptRow::Item(0, 1),
                TranscriptRow::Pending(second),
            ]
        );
        session.turns[0].items.push(user);
        assert_eq!(
            project(&session, prompts),
            [
                TranscriptRow::Item(0, 0),
                TranscriptRow::Item(0, 1),
                TranscriptRow::Item(0, 3),
            ]
        );
        assert!(prompts.is_empty());
    }

    /// 届いた送信のターンが履歴の窓から外れて項目が空になっても、送信中の吹き出しを末尾へ戻さない。
    #[test]
    fn a_confirmed_claude_send_does_not_return_after_its_turn_is_evicted() {
        let mut session = super::super::test_session("evicted", "later", TurnStatus::Completed);
        session.agent = hisyocode_core::session::AgentKind::Claude;
        session.turns[0].items = vec![
            TurnItem::UserMessage { text: "失敗時の再送はちゃんとデザインしてもらえよ".into() },
            TurnItem::AssistantMessage { text: "working".into() },
        ];
        session.turns.push(hisyocode_core::session::Turn {
            index: 1,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![TurnItem::AssistantMessage { text: "done".into() }],
            usage: None,
            user_message_sends: Default::default(), user_message_texts: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        let pending = root.show_pending_prompt(&key, "失敗時の再送はちゃんとデザインしてもらえよ", &[], false);
        let send_id = root.track_pending_send(&key, pending).expect("Claude send id");
        session.turns[0].user_message_sends.insert(0, send_id);
        session.turns[0].items.clear();
        session.turns[0].item_times.clear();
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        let mut rows = crate::session_list::transcript_rows(&session, TranscriptDetail::Replies, None, None);
        reconcile_prompts(&session, prompts, &mut rows, |_, _| {});
        assert!(prompts.is_empty());
        assert!(!rows.iter().any(|row| matches!(row, TranscriptRow::Pending(_))), "{rows:?}");
    }

    /// 本文だけで照合する送信も、ターンの項目が空になったあとに末尾へ戻さない。
    #[test]
    fn a_confirmed_text_send_does_not_return_after_its_turn_is_evicted() {
        let mut session = super::super::test_session("evicted-text", "later", TurnStatus::Completed);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        root.show_pending_prompt(&key, "失敗時の再送はちゃんとデザインしてもらえよ", &[], false).unwrap();
        session.turns[0].items = vec![
            TurnItem::UserMessage { text: "失敗時の再送はちゃんとデザインしてもらえよ".into() },
            TurnItem::AssistantMessage { text: "working".into() },
        ];
        session.turns.push(hisyocode_core::session::Turn {
            index: 1,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![TurnItem::AssistantMessage { text: "done".into() }],
            usage: None,
            user_message_sends: Default::default(), user_message_texts: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        session.turns[0]
            .user_message_texts
            .insert(0, "失敗時の再送はちゃんとデザインしてもらえよ".into());
        session.turns[0].items.clear();
        session.turns[0].item_times.clear();
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        let mut rows = crate::session_list::transcript_rows(&session, TranscriptDetail::Replies, None, None);
        reconcile_prompts(&session, prompts, &mut rows, |_, _| {});
        assert!(prompts.is_empty());
        assert!(!rows.iter().any(|row| matches!(row, TranscriptRow::Pending(_))), "{rows:?}");
    }

    /// まだ届いていない送信は、ほかのターンが退避しても送信中の吹き出しを残す。
    #[test]
    fn an_undelivered_pending_prompt_still_shows_after_another_turn_is_evicted() {
        let mut session = super::super::test_session("undelivered", "later", TurnStatus::Completed);
        session.agent = hisyocode_core::session::AgentKind::Claude;
        session.turns[0].items = vec![
            TurnItem::UserMessage { text: "earlier".into() },
            TurnItem::AssistantMessage { text: "working".into() },
        ];
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        let pending = root.show_pending_prompt(&key, "まだ届いていない", &[], false);
        let send_id = root.track_pending_send(&key, pending).expect("Claude send id");
        session.turns[0].items.clear();
        session.turns[0].item_times.clear();
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        let mut rows = crate::session_list::transcript_rows(&session, TranscriptDetail::Replies, None, None);
        reconcile_prompts(&session, prompts, &mut rows, |_, _| {});
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].send_id.as_deref(), Some(send_id.as_str()));
        assert!(rows.contains(&TranscriptRow::Pending(pending.unwrap())), "{rows:?}");
    }
}
