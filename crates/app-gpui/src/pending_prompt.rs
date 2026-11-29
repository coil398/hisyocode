use std::{path::PathBuf, sync::Arc};

use hisyocode_core::{
    agent::{bound, parse_slash, ITEM_TEXT_MAX_BYTES},
    session::{Session, TurnItem},
    threads::ThreadKey,
};

use super::{PromptStash, RootView};
use crate::{
    session_list::{user_message_attachments, TranscriptRow},
    transcript_cache::{self, Message},
};

pub(crate) struct PendingPrompt {
    pub(crate) id: usize,
    pub(crate) item: TurnItem,
    pub(crate) images: Vec<PathBuf>,
    pub(crate) message: Arc<Message>,
    // Only match items appended after the history visible when sending.
    from: (u32, usize),
}

impl RootView {
    pub(super) fn show_pending_prompt(
        &mut self,
        key: &ThreadKey,
        text: &str,
        images: &[PathBuf],
    ) -> Option<usize> {
        if parse_slash(text).is_some() {
            return None;
        }
        let selected = self.displayed_key().as_ref() == Some(key);
        let session = if selected {
            self.list.selected_session()
        } else {
            self.list
                .index_of(key)
                .map(|index| &self.list.sessions[index])
        }?;
        let from = session
            .turns
            .last()
            .map_or((0, 0), |turn| (turn.index, turn.items.len()));
        let id = self.next_pending_prompt;
        self.next_pending_prompt += 1;
        let text = if text.trim().is_empty() {
            String::new()
        } else {
            bound(text, ITEM_TEXT_MAX_BYTES)
        };
        let message = transcript_cache::build(text.as_str().into());
        self.pending_prompts
            .entry(key.clone())
            .or_default()
            .push(PendingPrompt {
                id,
                from,
                item: TurnItem::UserMessage { text },
                images: images.to_vec(),
                message,
            });
        if selected {
            self.scroll_to_sent_prompt = Some((key.clone(), id));
        }
        Some(id)
    }

    pub(super) fn remove_pending_prompt(&mut self, key: &ThreadKey, id: Option<usize>) {
        let Some(id) = id else { return };
        if self
            .scroll_to_sent_prompt
            .as_ref()
            .is_some_and(|(scheduled, prompt)| scheduled == key && *prompt == id)
        {
            self.scroll_to_sent_prompt = None;
        }
        if let Some(prompts) = self.pending_prompts.get_mut(key) {
            prompts.retain(|prompt| prompt.id != id);
            if prompts.is_empty() {
                self.pending_prompts.remove(key);
            }
        }
    }

    pub(super) fn restore_sent_draft(&mut self, mut recovered: PromptStash) {
        if !self.composer.draft.is_empty() {
            if !recovered.draft.is_empty() {
                recovered.draft.push_str("\n\n");
            }
            recovered.draft.push_str(&self.composer.draft);
        }
        for attachment in std::mem::take(&mut self.composer.attachments) {
            if !recovered
                .attachments
                .iter()
                .any(|item| item.path == attachment.path)
            {
                recovered.attachments.push(attachment);
            }
        }
        self.composer.set_draft(recovered.draft);
        self.composer.attachments = recovered.attachments;
    }

    pub(super) fn restore_failed_send_draft(&mut self) {
        if self.failed_send_drafts.is_empty() || self.queue_editing.is_some() {
            return;
        }
        let Some(key) = self.displayed_key() else {
            return;
        };
        if let Some((draft, error)) = self.failed_send_drafts.remove(&key) {
            self.restore_sent_draft(draft);
            self.fill.announce(hisyocode_core::announce::error(&error));
            self.last_error = Some(error);
        }
    }

    pub(super) fn reconcile_background_prompts(&mut self) {
        let selected = self.displayed_key();
        self.pending_prompts.retain(|key, prompts| {
            if selected.as_ref() != Some(key) {
                if let Some(index) = self.list.index_of(key) {
                    let session = &self.list.sessions[index];
                    let mut rows = crate::session_list::transcript_rows(
                        session,
                        false,
                        None,
                        &Default::default(),
                    );
                    reconcile_prompts(session, prompts, &mut rows);
                }
            }
            !prompts.is_empty()
        });
    }
}

/// A replay can contain the user item before its attachments. Keep the local
/// bubble in that row until replay has all its content.
pub(super) fn reconcile_prompts(
    session: &Session,
    prompts: &mut Vec<PendingPrompt>,
    rows: &mut Vec<TranscriptRow>,
) {
    let mut from = (0, 0);
    prompts.retain_mut(|prompt| {
        prompt.from = prompt.from.max(from);
        let text = prompt.message.source.trim();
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
            if (turn.index, item_index) < prompt.from {
                return None;
            }
            let paths = match row {
                TranscriptRow::Item(..) => {
                    let TurnItem::UserMessage { text: actual } = &turn.items[item_index] else {
                        return None;
                    };
                    if actual.trim() != text
                        && (actual.len() <= ITEM_TEXT_MAX_BYTES
                            || bound(actual, ITEM_TEXT_MAX_BYTES).trim() != text)
                    {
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
            let position = (turn.index, item_index + 1);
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
        if let Some((row_index, next, complete)) = user_echo.or(attachment_echo) {
            from = next;
            if complete {
                return false;
            }
            rows[row_index] = TranscriptRow::Pending(prompt.id);
        } else {
            rows.push(TranscriptRow::Pending(prompt.id));
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::TurnStatus;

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
            .show_pending_prompt(&key, "same prompt", std::slice::from_ref(&image))
            .unwrap();
        let second = root.show_pending_prompt(&key, "same prompt", &[]).unwrap();
        let prompts = root.pending_prompts.get_mut(&key).unwrap();
        let project = |session: &Session, prompts: &mut Vec<PendingPrompt>| {
            let mut rows =
                crate::session_list::transcript_rows(session, false, None, &Default::default());
            reconcile_prompts(session, prompts, &mut rows);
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
}
