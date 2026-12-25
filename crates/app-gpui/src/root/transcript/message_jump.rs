use super::*;

impl RootView {
    pub(in crate::root) fn jump_to_message(&mut self, backwards: bool) {
        use session_list::TranscriptRow;
        let Some(thread) = self.displayed_key() else { return };
        let Some(session) = self.transcript_session() else { return };
        let Some((_, rows)) = self.presented_transcript.as_ref().filter(|(key, _)| *key == thread) else { return };
        let previous = self.message_jump.as_ref().filter(|jump| jump.thread == thread);
        if previous.is_some_and(|jump| matches!(jump.target, TranscriptRow::History(_))) {
            return;
        }
        let previous_index = previous.and_then(|jump| rows.iter().position(|row| *row == jump.target));
        let (at_bottom, visible_index) = if self.detail_list_key.as_ref() == Some(&thread) {
            let top = self.detail_list.logical_scroll_top().item_ix;
            // The list has a header at index zero and a bottom sentinel after the rows.
            (top >= self.detail_list.item_count(), top.checked_sub(1))
        } else {
            let offset = self.detail_scroll.offset().y;
            let visible = self.detail_row_tops.partition_point(|&top| top <= -offset);
            (offset + self.detail_scroll.max_offset().height <= px(1.), visible.checked_sub(1))
        };
        let origin = previous_index.or_else(|| if at_bottom { Some(rows.len()) } else { visible_index });
        let target = if backwards {
            rows[..origin.unwrap_or(0).min(rows.len())].iter().rfind(|row| row.is_navigation_anchor(session))
        } else {
            let start = origin.map_or(0, |index| index + 1);
            rows[start.min(rows.len())..].iter().find(|row| row.is_navigation_anchor(session))
        };
        if let Some(target) = target {
            self.message_jump = Some(MessageJump { thread, target: target.clone(), backwards, needs_reveal: true });
            self.detail_follow.keep_offset();
        } else if !backwards {
            self.follow_latest_message();
        }
    }

    pub(in crate::root) fn follow_latest_message(&mut self) {
        self.message_jump = None;
        self.detail_follow.keep_offset.set(false);
        if self.detail_list_key.is_some() {
            self.detail_list.scroll_to(gpui::ListOffset { item_ix: self.detail_list.item_count(), offset_in_item: px(0.) });
        } else {
            self.detail_scroll.scroll_to_bottom();
        }
    }

    pub(in crate::root) fn resolve_message_jump(&mut self, rows: &[session_list::TranscriptRow]) -> Option<usize> {
        use session_list::TranscriptRow;
        let jump = self.message_jump.as_ref()?;
        let session = self.transcript_session()?;
        let target = match jump.target {
            TranscriptRow::History(turn) if !rows.contains(&jump.target) => {
                let candidates = rows.iter().enumerate().filter(|(_, row)| row.is_navigation_anchor(session));
                if jump.backwards {
                    candidates.rev().find(|(_, row)| row.turn_pos() <= turn)
                } else {
                    candidates.into_iter().find(|(_, row)| row.turn_pos() >= turn)
                }
            }
            _ => rows.iter().enumerate().find(|(_, row)| **row == jump.target),
        };
        let Some((index, row)) = target else {
            self.message_jump = None;
            return None;
        };
        let jump = self.message_jump.as_mut().unwrap();
        let needs_reveal = std::mem::take(&mut jump.needs_reveal) || jump.target != *row;
        jump.target = row.clone();
        needs_reveal.then_some(index)
    }
}
