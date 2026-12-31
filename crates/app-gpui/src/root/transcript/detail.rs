use super::*;

/// 詳細の追従スクロールの状態。画面の外へ出た最新の発言を見失わないための判定だけを持つ。
#[derive(Default)]
pub(in crate::root) struct DetailFollow {
    pub(in crate::root) last_key: std::cell::RefCell<Option<String>>,
    pub(in crate::root) keep_offset: std::cell::Cell<bool>,
}

impl DetailFollow {
    /// 描画前の位置が下端なら、次のレイアウトでも下端へ送る。
    pub(in crate::root) fn step(&self, key: Option<String>, offset: f32, max: f32) -> bool {
        let changed = *self.last_key.borrow() != key;
        if changed {
            *self.last_key.borrow_mut() = key;
        }
        let keep_offset = self.keep_offset.replace(false);
        changed || (!keep_offset && offset + max <= 1.0)
    }

    pub(in crate::root) fn keep_offset(&self) {
        self.keep_offset.set(true);
    }
}

impl RootView {
    pub(in crate::root) fn transcript_session(&self) -> Option<&Session> {
        if self.displaying_web_plugin() {
            return None;
        }
        if self.displaying_hermes() {
            return self.hermes.transcript();
        }
        if let Some((remote, thread)) = self.selected_remote() {
            return remote.session(thread);
        }
        self.provider_switch_transcript().map(|(session, _)| session.as_ref()).or_else(|| self.list.selected_session())
    }

    pub(crate) fn transcript_target(&self) -> Option<(ThreadKey, TranscriptRevision)> {
        let key = self.displayed_key()?;
        let revision = if self.displaying_hermes() {
            self.hermes.transcript()?;
            TranscriptRevision::Hermes(self.hermes.transcript_revision)
        } else if let Some((remote, thread)) = self.selected_remote() {
            TranscriptRevision::Snapshot(Arc::downgrade(&remote.session_ref(thread)?))
        } else if let Some((session, _)) = self.provider_switch_transcript() {
            TranscriptRevision::Snapshot(Arc::downgrade(session))
        } else {
            self.list.selected_session()?;
            self.list.selected_detail().map_or(
                TranscriptRevision::Local(self.refresh.revision, self.list.detail_revision),
                |session| TranscriptRevision::Snapshot(Arc::downgrade(session)),
            )
        };
        Some((key, revision))
    }

    pub(crate) fn transcript_snapshot(&self) -> Option<Arc<Session>> {
        if self.displaying_hermes() {
            self.hermes.transcript().map(|session| Arc::new(session.clone()))
        } else if let Some((remote, thread)) = self.selected_remote() {
            remote.session_ref(thread)
        } else {
            self.provider_switch_transcript().map(|(session, _)| session.clone()).or_else(|| self.list.selected_snapshot())
        }
    }

    pub(in crate::root) fn transcript_hit(&self) -> Option<(u32, usize)> {
        if !self.find.open {
            return None;
        }
        self.find.current().map(|hit| (hit.turn, hit.item))
    }

    pub(in crate::root) fn transcript_plan(&self, session: &Session) -> Option<&session_list::TranscriptPlan> {
        if self.displaying_hermes() {
            self.hermes.transcript_plan.as_ref()
        } else if let Some((remote, thread)) = self.selected_remote() {
            remote.transcript_plan(thread)
        } else {
            self.companion_transcript_plan().or_else(|| self.owned_transcript_plan(session))
        }
    }

    fn render_transcript_rows(
        &self,
        rows: &[session_list::TranscriptRow],
        find_scroll: Option<gpui::ScrollHandle>,
        message_scroll: Option<gpui::ScrollHandle>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let _span = ui_diagnostics::span("render.transcript.rows");
        if let [session_list::TranscriptRow::History(pos)] = rows {
            let stub = self.history_stubs().and_then(|stubs| stubs.get(pos));
            let theme = Theme::current();
            return div().min_h(px(56.)).text_color(rgb(theme.fg[2]))
                .child(SharedString::from(stub.and_then(|stub| stub.title.clone()).unwrap_or_default()))
                .into_any_element();
        }
        let Some(session) = self.transcript_session() else {
            return div().into_any_element();
        };
        let local = self.remote_selected.is_none();
        let hit = self.transcript_hit();
        let query = (self.find.open && !self.find.query.trim().is_empty())
            .then_some(self.find.query.as_str());
        let key = self.displayed_key().unwrap_or_else(|| ThreadKey::of(session));
        let pending = self.pending_prompts.get(&key).map_or(&[][..], Vec::as_slice);
        let auto_resume = self.auto_resume_banner(&key, session).map(|entry| (entry, self.sidebar.now_ms));
        let previews = conversation_preview_view::Surface {
            thread: &key, revision: self.selection_revision, panel: self.conversation_preview.as_ref(),
        };
        let content = session_list::render_rows(
            session, self.fill.prefs.language, rows, local, self.fill.prefs.transcript_detail, hit, query,
            &self.expanded_tools, &self.expanded_reasoning, &self.markdown_cache, pending, self.visible_live_durations(),
            self.transcript_plan(session), Some((&self.transcript_entrances, self.detail_list_key.is_some())), find_scroll, auto_resume, self.provider_switch_transcript().map(|(_, attributions)| attributions),
            self.message_jump.as_ref().filter(|jump| jump.thread == key).map(|jump| &jump.target),
            message_scroll, self.approval_review_thread(), &previews, cx,
        );
        if self.detail_list_key.is_some() {
            return content.into_any_element();
        }
        let root = cx.entity();
        content.on_children_prepainted(move |bounds, _, cx| {
            root.update(cx, |root, _| {
                let origin = root.detail_scroll.bounds().top() + root.detail_scroll.offset().y;
                root.detail_row_tops.clear();
                root.detail_row_tops.extend(bounds.iter().map(|row| row.top() - origin));
            });
        }).into_any_element()
    }

    /// 仮想リスト各行の高さに関わる状態だけを軽量にハッシュ化する。
    pub(in crate::root) fn detail_row_stamps(
        &self,
        rows: &[session_list::TranscriptRow],
        hit: Option<(u32, usize)>,
    ) -> Vec<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let Some(session) = self.transcript_session() else {
            return Vec::new();
        };
        let thread_key = self.displayed_key().unwrap_or_else(|| ThreadKey::of(session));
        let auto_resume = self.auto_resume_banner(&thread_key, session);
        let cache = self.markdown_cache.borrow();
        let stubs = self.history_stubs();
        let attributions = self.provider_switch_transcript().map(|(_, attributions)| attributions);
        let finding =
            self.find.open && !self.find.query.trim().is_empty();
        rows.iter()
            .map(|row| {
                let mut hasher = DefaultHasher::new();
                match row {
                    session_list::TranscriptRow::History(pos) => {
                        pos.hash(&mut hasher);
                        stubs.and_then(|stubs| stubs.get(pos))
                            .and_then(|stub| stub.title.as_ref()).hash(&mut hasher);
                    }
                    session_list::TranscriptRow::Item(turn_index, item_index) => {
                        let turn = &session.turns[*turn_index];
                        let key = (turn.index, *item_index);
                        0u8.hash(&mut hasher);
                        (hit == Some(key)).hash(&mut hasher);
                        finding.hash(&mut hasher);
                        self.conversation_preview.as_ref().and_then(|panel| panel.stamp(key)).hash(&mut hasher);
                        self.expanded_tools.contains(&key).hash(&mut hasher);
                        if let Some(attribution) = attributions.and_then(|turns| turns.get(*turn_index))
                            .filter(|_| session_list::first_assistant_message(turn, *item_index))
                        {
                            (&attribution.provider, &attribution.model).hash(&mut hasher);
                        }
                        match &turn.items[*item_index] {
                            TurnItem::UserMessage { text }
                            | TurnItem::AssistantMessage { text } => {
                                let mine = matches!(
                                    &turn.items[*item_index],
                                    TurnItem::UserMessage { .. }
                                );
                                (
                                    0u8,
                                    mine,
                                    text.len(),
                                    cache.row_versions(&thread_key, key),
                                )
                                    .hash(&mut hasher);
                            }
                            TurnItem::OutputPreviews { previews } => {
                                conversation_preview_view::hash_card_layout(previews, &mut hasher);
                            }
                            TurnItem::ApprovalReview(review) => {
                                (review.id.as_str(), review.decision, review.reason.as_deref(), review.can_retry(),
                                    self.approval_review_thread() == Some(review.thread_id.as_str())).hash(&mut hasher);
                            }
                            TurnItem::Error { class, message } => {
                                (1u8, message.len()).hash(&mut hasher);
                                if *class == ErrorClass::UsageLimit && *turn_index + 1 == session.turns.len() {
                                    auto_resume.map(|entry| {
                                        (entry.reset_at_ms, entry.cancelled,
                                            entry.reset_at_ms.saturating_sub(self.sidebar.now_ms).div_ceil(60_000))
                                    }).hash(&mut hasher);
                                }
                            }
                            TurnItem::Command {
                                command, output, ..
                            } => {
                                (2u8, command.len(), output.as_deref().map(str::len))
                                    .hash(&mut hasher);
                            }
                            other => {
                                (
                                    3u8,
                                    hisyocode_core::session::tool_view::compaction_running(session.compacting_since, turn, *item_index),
                                    std::mem::discriminant(other),
                                    session_list::item_text(other).map(|text| text.len()),
                                )
                                    .hash(&mut hasher);
                            }
                        }
                    }
                    session_list::TranscriptRow::JoinedAssistant { turn, first, last } => {
                        let data = &session.turns[*turn];
                        let key = (data.index, *first);
                        (
                            7u8,
                            hit.is_some_and(|hit| row.matches(session, hit)),
                            finding,
                            session_list::joined_assistant_text(data, *first, *last),
                            cache.row_versions(&thread_key, key),
                        ).hash(&mut hasher);
                        self.conversation_preview.as_ref().and_then(|panel| panel.stamp(key)).hash(&mut hasher);
                        if let Some(attribution) = attributions.and_then(|turns| turns.get(*turn))
                            .filter(|_| session_list::first_assistant_message(data, *first))
                        {
                            (&attribution.provider, &attribution.model).hash(&mut hasher);
                        }
                    }
                    session_list::TranscriptRow::Attachments { turn, range } => {
                        (4u8, range.len(), cache.row_versions(&thread_key, (session.turns[*turn].index, range.start)))
                            .hash(&mut hasher);
                    }
                    session_list::TranscriptRow::Pending(id) =>
                        (5u8, id, cache.row_versions(&thread_key, (u32::MAX, *id))).hash(&mut hasher),
                    session_list::TranscriptRow::WorkLog { open, .. } => {
                        (1u8, *open).hash(&mut hasher);
                    }
                    session_list::TranscriptRow::WorkImages { range, slots, .. } => {
                        (6u8, range.start, range.end).hash(&mut hasher);
                        slots.hash(&mut hasher);
                    }
                    session_list::TranscriptRow::WorkMore { hidden, .. } => {
                        (2u8, *hidden).hash(&mut hasher);
                    }
                    session_list::TranscriptRow::WorkItem(turn_index, item_index, _) => {
                        let turn = &session.turns[*turn_index];
                        let key = (turn.index, *item_index);
                        let active = turn.status.is_active();
                        3u8.hash(&mut hasher);
                        (hit == Some(key)).hash(&mut hasher);
                        finding.hash(&mut hasher);
                        match &turn.items[*item_index] {
                            TurnItem::Reasoning { text } => {
                                let open = hit == Some(key)
                                    || ((self.fill.prefs.transcript_detail != TranscriptDetail::Replies)
                                        ^ self.expanded_reasoning
                                            .contains(&(turn.index, *item_index, active)));
                                (0u8, open, open.then_some(text.len())).hash(&mut hasher);
                            }
                            TurnItem::Command {
                                command, output, ..
                            } => {
                                let open = hit == Some(key)
                                    || ((self.fill.prefs.transcript_detail == TranscriptDetail::Tools) ^ self.expanded_tools.contains(&key));
                                (
                                    1u8,
                                    open,
                                    open.then(|| (command.len(), output.as_deref().map(str::len))),
                                )
                                    .hash(&mut hasher);
                            }
                            other => {
                                let open = hit == Some(key)
                                    || ((self.fill.prefs.transcript_detail == TranscriptDetail::Tools) ^ self.expanded_tools.contains(&key));
                                (
                                    2u8,
                                    open,
                                    open.then(|| {
                                        session_list::item_text(other).map(|text| text.len())
                                    }),
                                )
                                    .hash(&mut hasher);
                            }
                        }
                    }
                }
                hasher.finish()
            })
            .collect()
    }

    /// 仮想リストの 1 行だけを再計測対象へ戻し、同じ行を読みかけの位置は保ったままにする。
    fn invalidate_detail_list_row(list: &gpui::ListState, item_ix: usize) {
        let count = list.item_count();
        let top = list.logical_scroll_top();
        let restore = (top.item_ix < count && top.item_ix == item_ix).then_some(top);
        list.splice(item_ix..item_ix + 1, 1);
        if let Some(top) = restore {
            list.scroll_to(top);
        }
    }

    fn prefetch_detail_history(&mut self, hit: Option<(u32, usize)>, drawn: Option<usize>, cx: &mut Context<Self>) {
        let Some(stubs) = self.history_stubs() else { return };
        if let Some((turn, _)) = hit.filter(|hit| Some(*hit) != self.detail_list_hit) {
            let pos = turn as usize;
            if stubs.contains_key(&pos) {
                self.request_history_window(pos.saturating_sub(2)..pos.saturating_add(3), cx);
                return;
            }
        }
        let top = self.detail_list.logical_scroll_top().item_ix;
        let follow_tail = top >= self.detail_list.item_count();
        let (first, last) = if follow_tail {
            // 下端に追従中は、前の描画で並べた行がある場合だけ範囲を見直す。
            let Some(first) = drawn.filter(|_| !self.detail_rows.is_empty()) else {
                self.request_tail_history_window(0..0, cx);
                return;
            };
            let last = self.detail_rows.len() - 1;
            // 先頭まで描画されたフレームでも、画面に入らない過去の行は読まない。
            const TAIL_ROW_CAP: usize = 128;
            let first = first.max(last.saturating_sub(TAIL_ROW_CAP));
            (first.saturating_sub(1).min(last), last)
        } else {
            let first = top.saturating_sub(1);
            if first >= self.detail_rows.len() { return; }
            let bottom = self.detail_list.viewport_bounds().bottom();
            let last = (first..self.detail_rows.len()).take_while(|&ix|
                ix == first || self.detail_list.bounds_for_item(ix + 1).is_some_and(|bounds| bounds.top() < bottom)
            ).last().unwrap_or(first);
            (first, last)
        };
        let mut turns = self.detail_rows[first..=last].iter()
            .map(session_list::TranscriptRow::turn_pos)
            .filter(|&pos| pos != usize::MAX);
        let window = turns.next().map_or(0..0, |first| {
            first.saturating_sub(2)..turns.next_back().unwrap_or(first).saturating_add(3)
        });
        if follow_tail {
            self.request_tail_history_window(window, cx);
        } else {
            self.request_history_window(window, cx);
        }
    }

    pub(in crate::root) fn render_detail(&mut self, content_width: gpui::Pixels, cx: &mut Context<Self>) -> gpui::AnyElement {
        let _span = ui_diagnostics::span("render.transcript");
        // The sidebar summary can contain an attachment without its message body.
        if self.refresh.detail_busy && self.list.selected_detail().is_none()
            && self.provider_switch_transcript().is_none()
            && self.local_detail_session().is_some_and(|session| self.owned_history_target(session).is_some())
        {
            let key = self.local_detail_session().map(ThreadKey::of);
            let messages = self.refresh.recent_message_preview.as_ref()
                .filter(|(loaded, _)| Some(loaded) == key.as_ref())
                .and_then(|(_, messages)| messages.as_deref())
                .filter(|messages| !messages.is_empty());
            if let Some(messages) = messages {
                let offset: f32 = self.detail_scroll.offset().y.into();
                let max: f32 = self.detail_scroll.max_offset().height.into();
                if self.detail_follow.step(key.as_ref().map(|key| key.0.clone()), offset, max) {
                    self.detail_scroll.scroll_to_bottom();
                }
                let scroll = div().id("transcript-scroll")
                    .flex().flex_col().flex_1().items_center()
                    .w_full().min_w_0().min_h_0().overflow_x_hidden().overflow_y_scroll()
                    .track_scroll(&self.detail_scroll).px(crate::theme::SP_4)
                    .on_scroll_wheel(cx.listener(|root, _, _, cx| {
                        root.message_jump = None;
                        cx.notify();
                    }));
                return div().id("detail").debug_selector(|| "detail".into())
                    .tab_group()
                    .flex().flex_col().flex_1().items_center().relative()
                    .size_full().min_w_0().min_h_0()
                    .child(scroll.child(
                        div().flex().flex_col().flex_shrink_0().w(content_width).min_w_0()
                            .min_h_full().justify_end().pt_3().pb_4()
                            .child(session_list::render_recent_message_preview(messages, content_width)),
                    ))
                    .into_any_element();
            }
            return div().id("detail").debug_selector(|| "detail".into())
                .flex().size_full().items_center().justify_center()
                .child(crate::ui::empty_message(Some("読み込み中…".into()), Theme::current()))
                .into_any_element();
        }
        let key = self.displayed_key();
        let hit = self.transcript_hit();
        if let Some(key) = &key {
            let opened = if let Some(session) = self.transcript_session() {
                session_list::unobserved_work_logs(session, self.transcript_plan(session), self.work_logs.get(key))
            } else if let Some(session) = self.hermes.transcript() {
                session_list::unobserved_work_logs(session, self.hermes.transcript_plan.as_ref(), self.work_logs.get(key))
            } else {
                Vec::new()
            };
            if !opened.is_empty() {
                let logs = self.work_logs.entry(key.clone()).or_default();
                for group in opened {
                    logs.choices.entry(group).or_default().open.get_or_insert(self.fill.prefs.transcript_detail == TranscriptDetail::Tools);
                    logs.auto_open.insert(group);
                }
            }
        }
        let mut rows = self.transcript_session().map_or_else(Arc::default, |session| {
            let plan = self.transcript_plan(session);
            let logs = self.selected_work_logs();
            plan.and_then(|plan| plan.default_rows(session, self.fill.prefs.transcript_detail, hit, logs)).unwrap_or_else(|| {
                Arc::new(session_list::windowed_rows(session, self.fill.prefs.transcript_detail, hit, logs, self.provider_switch_transcript().is_none().then(|| self.history_stubs()).flatten(), plan))
            })
        });
        let composed = self.provider_switch_transcript().map(|(session, _)| session.clone());
        let pending_session = if let Some((remote_id, thread_id)) = &self.remote_selected {
            self.remotes.iter().find(|remote| remote.remote.id == *remote_id)
                .filter(|remote| key.as_ref() == Some(&remote.key(thread_id)))
                .and_then(|remote| remote.session(thread_id))
        } else {
            self.list.selected_session()
                .filter(|session| key.as_ref() == Some(&ThreadKey::of(session)))
                .map(|session| composed.as_deref().unwrap_or(session))
        };
        let mut confirmed = Vec::new();
        if let Some((session, prompts)) = pending_session
            .and_then(|session| self.pending_prompts.get_mut(key.as_ref()?).map(|prompts| (session, prompts)))
        {
            pending_prompt::reconcile_prompts(session, prompts, Arc::make_mut(&mut rows), |id, row| {
                let (session_list::TranscriptRow::Item(turn, item)
                    | session_list::TranscriptRow::Attachments { turn, range: std::ops::Range { start: item, .. } }) = row
                else { unreachable!("confirmed prompt row") };
                self.markdown_cache.get_mut().confirm(id, (session.turns[*turn].index, *item));
                confirmed.extend(session_list::TranscriptRow::Pending(id).appearance_key().zip(row.appearance_key()));
                if let Some(jump) = self.message_jump.as_mut().filter(|jump| jump.target == session_list::TranscriptRow::Pending(id)) {
                    if matches!(row, session_list::TranscriptRow::Item(..)) {
                        jump.target = row.clone();
                    }
                }
            });
            if prompts.is_empty() {
                self.pending_prompts.remove(key.as_ref().unwrap());
            }
        }
        let message_reveal = self.resolve_message_jump(&rows);
        let now = cx.background_executor().now();
        self.transcript_entrances.retain(|_, started| now.saturating_duration_since(*started) < crate::theme::MOTION_BASE);
        // A confirmed prompt continues the fade of its pending bubble.
        for (pending, row) in &confirmed {
            if let Some(started) = self.transcript_entrances.remove(pending) {
                self.transcript_entrances.insert(*row, started);
            }
        }
        let mut image_scroll_anchor = None;
        if let Some(key) = key.as_ref() {
            match &self.presented_transcript {
                Some((previous_key, previous_rows)) if previous_key == key => {
                    if !Arc::ptr_eq(previous_rows, &rows) && previous_rows != &rows {
                        let prefix = previous_rows.iter().zip(rows.iter()).take_while(|(a, b)| a == b).count();
                        let changed_image = matches!((previous_rows.get(prefix), rows.get(prefix)),
                            (Some(session_list::TranscriptRow::WorkImages { slots: old_slots, .. }),
                                Some(session_list::TranscriptRow::WorkImages { slots, .. })) if old_slots != slots)
                            && previous_rows.get(prefix).zip(rows.get(prefix)).is_some_and(|(old, new)| old.same_slot(new));
                        let detail_scroll = self.detail_scroll.offset().y;
                        if changed_image && self.detail_list_key.is_none()
                            && detail_scroll + self.detail_scroll.max_offset().height > px(1.)
                        {
                            let index = self.detail_row_tops.partition_point(|&top| top <= -detail_scroll).saturating_sub(1);
                            if index > prefix && index < self.detail_row_tops.len()
                                && previous_rows.get(index).zip(rows.get(index)).is_some_and(|(old, new)| old.same_slot(new))
                            {
                                image_scroll_anchor = Some(gpui::ListOffset {
                                    item_ix: index + 1,
                                    offset_in_item: -detail_scroll - self.detail_row_tops[index],
                                });
                            }
                        }
                        // Loading a placeholder's turn shows old messages, not new ones.
                        let loaded: BTreeSet<_> = previous_rows[prefix..].iter()
                            .filter(|row| matches!(row, session_list::TranscriptRow::History(_)))
                            .map(session_list::TranscriptRow::turn_pos).collect();
                        let mut existing: BTreeSet<_> = previous_rows[prefix..].iter()
                            .filter_map(session_list::TranscriptRow::appearance_key).collect();
                        existing.extend(confirmed.iter().filter(|(pending, _)| existing.contains(pending))
                            .map(|(_, row)| *row).collect::<Vec<_>>());
                        for item in rows[prefix..].iter().filter_map(session_list::TranscriptRow::appearance_key) {
                            if !existing.contains(&item) && !loaded.contains(&item.0) {
                                self.transcript_entrances.insert(item, now);
                            }
                        }
                    }
                }
                _ => {
                    self.transcript_entrances.clear();
                    self.transcript_switch = Some(now);
                }
            }
            self.presented_transcript = Some((key.clone(), rows.clone()));
        }
        let reveal_sent = self.reveal_pending_prompt.take().is_some_and(|(thread, _)| key.as_ref() == Some(&thread));
        let mut detail = div().id("detail").debug_selector(|| "detail".into())
            .tab_group()
            .capture_any_mouse_down(cx.listener(|root, _, _, cx| {
                if root.message_jump.take().is_some() { cx.notify(); }
            }))
            .flex().flex_col().flex_1().items_center().relative()
            .size_full().min_w_0().min_h_0();

        // Keep the same scroll container for this thread once it has grown into a list.
        let offset: f32 = self.detail_scroll.offset().y.into();
        let max: f32 = self.detail_scroll.max_offset().height.into();
        let windowed = self.history_stubs().is_some();
        let virtualized = rows.len() > 32 || (key.is_some() && self.detail_list_key == key)
            || self.history_stubs().is_some_and(|stubs| !stubs.is_empty())
            || image_scroll_anchor.is_some();
        let follow_work_log = std::mem::take(&mut self.follow_work_log);
        let stamps = if virtualized {
            self.detail_row_stamps(&rows, hit)
        } else {
            Vec::new()
        };
        let away;
        detail = detail.when(self.find.open, |detail| detail.child(self.render_find_bar(content_width, cx)));
        if virtualized {
            let rows_changed = rows != self.detail_rows;
            let stamps_changed = stamps != self.detail_row_stamps;
            if self.detail_list_key != key {
                self.detail_list_key = key.clone();
                self.detail_list.reset(rows.len() + 1);
                self.detail_list_drawn = None;
                self.detail_list_hit = None;
                let previous = self.detail_follow.last_key.borrow_mut().take();
                if key.as_ref().map(|key| &key.0) == previous.as_ref() && max > 0.0 && offset + max > 1.0 {
                    // The old viewport stored pixels. Keep the reader near that position
                    // when the transcript first crosses the virtualization threshold.
                    let previous_count = 32.0;
                    let item_ix = (previous_count * (-offset / max)).floor() as usize;
                    self.detail_list.scroll_to(gpui::ListOffset { item_ix, offset_in_item: px(0.) });
                }
                if let Some(anchor) = image_scroll_anchor {
                    self.detail_list.scroll_to(anchor);
                }
            } else if rows_changed {
                let old = &self.detail_rows;
                let top = self.detail_list.logical_scroll_top();
                let restore = (windowed || self.detail_follow.keep_offset.get()).then(|| {
                    let previous = old.get(top.item_ix.checked_sub(1)?)?;
                    let pos = previous.turn_pos();
                    if pos == usize::MAX {
                        return None;
                    }
                    let first = rows.iter().position(|row| row.turn_pos() == pos)?;
                    let same = rows[first..].iter()
                        .take_while(|row| matches!(row.turn_pos(), candidate if candidate == pos || candidate == usize::MAX))
                        .position(|row| row.same_slot(previous));
                    let keep_offset = same.is_some() || matches!(previous, session_list::TranscriptRow::History(_));
                    Some(gpui::ListOffset {
                        item_ix: first + same.unwrap_or(0) + 1,
                        offset_in_item: if keep_offset { top.offset_in_item } else { px(0.) },
                    })
                }).flatten();
                let prefix = old.iter().zip(rows.iter()).take_while(|(a, b)| a.same_slot(b)).count();
                let suffix = if prefix < old.len() || prefix < rows.len() {
                    let suffix = old[prefix..].iter().rev().zip(rows[prefix..].iter().rev())
                        .take_while(|(a, b)| a.same_slot(b)).count();
                    let range = prefix + 1..old.len() - suffix + 1;
                    let top = self.detail_list.logical_scroll_top();
                    let replace_pending = old.get(top.item_ix.saturating_sub(1)).is_some_and(|row|
                        matches!(row, session_list::TranscriptRow::Pending(_)))
                        && rows.get(top.item_ix.saturating_sub(1)).is_some_and(|row|
                            matches!(row, session_list::TranscriptRow::Item(..)
                                | session_list::TranscriptRow::JoinedAssistant { .. }
                                | session_list::TranscriptRow::Attachments { .. }));
                    self.detail_list.splice(range.clone(), rows.len() - prefix - suffix);
                    if replace_pending && range.contains(&top.item_ix) {
                        self.detail_list.scroll_to(top);
                    }
                    suffix
                } else {
                    0
                };
                if let Some(top) = restore {
                    self.detail_list.scroll_to(top);
                }
                for index in 0..prefix {
                    if self.detail_row_stamps.get(index) != stamps.get(index) {
                        Self::invalidate_detail_list_row(&self.detail_list, index + 1);
                    }
                }
                for suffix_offset in 0..suffix {
                    let old_index = old.len() - suffix + suffix_offset;
                    let new_index = rows.len() - suffix + suffix_offset;
                    if self.detail_row_stamps.get(old_index) != stamps.get(new_index) {
                        Self::invalidate_detail_list_row(&self.detail_list, new_index + 1);
                    }
                }
            } else if stamps_changed {
                for (index, stamp) in stamps.iter().enumerate() {
                    if self.detail_row_stamps.get(index) != Some(stamp) {
                        Self::invalidate_detail_list_row(&self.detail_list, index + 1);
                    }
                }
            }
            if rows_changed {
                self.detail_rows = rows;
            }
            if stamps_changed {
                self.detail_row_stamps = stamps;
            }
            if follow_work_log {
                self.detail_list.scroll_to(gpui::ListOffset {
                    item_ix: self.detail_list.item_count(), offset_in_item: px(0.),
                });
            }
            if hit != self.detail_list_hit {
                if let Some(hit) = hit {
                    if let Some(index) = self.transcript_session().and_then(|session|
                        self.detail_rows.iter().position(|row| row.matches(session, hit)))
                    {
                        self.detail_list.scroll_to(gpui::ListOffset { item_ix: index + 1, offset_in_item: px(0.) });
                        self.detail_list_hit = Some(hit);
                    }
                } else {
                    self.detail_list_hit = None;
                }
            }
            let drawn = self.detail_list_drawn.take();
            if let Some(index) = message_reveal {
                let list_index = index + 1; // The list starts with a transcript header.
                let measured = self.detail_list.bounds_for_item(list_index).is_some();
                self.detail_list.scroll_to_reveal_item(list_index);
                if !measured {
                    self.detail_list.scroll_to(gpui::ListOffset { item_ix: list_index, offset_in_item: px(0.) });
                }
            }
            let prefetch_after_layout = if windowed {
                if let Some(session_list::TranscriptRow::History(turn)) = self.message_jump.as_ref().map(|jump| &jump.target) {
                    self.request_history_window(turn.saturating_sub(2)..turn.saturating_add(3), cx);
                    if !self.refresh.detail_busy {
                        self.message_jump = None;
                    }
                    false
                } else if self.detail_list.logical_scroll_top().item_ix >= self.detail_list.item_count() {
                    self.prefetch_detail_history(hit, drawn, cx);
                    false
                } else {
                    true
                }
            } else {
                false
            };
            self.detail_follow.keep_offset.set(false);
            if reveal_sent {
                self.detail_list.scroll_to(gpui::ListOffset { item_ix: self.detail_list.item_count(), offset_in_item: px(0.) });
            }
            away = self.detail_list.logical_scroll_top().item_ix < self.detail_list.item_count();
            let rows = self.detail_rows.clone();
            let root = cx.entity();
            let measure_root = root.clone();
            let scroll_root = root.downgrade();
            let has_message_focus = self.message_jump.is_some();
            detail = detail.child(
                // Run before the list's prepaint, using the laid-out width even when
                // the transcript column is already capped at its maximum width.
                gpui::canvas(move |bounds, _, cx| {
                    measure_root.update(cx, |root, _| {
                        let width = bounds.size.width;
                        let previous = root.detail_list_widths.replace((width, content_width));
                        if let Some((old_width, old_content_width)) = previous {
                            let list = &root.detail_list;
                            if old_width == width && old_content_width != content_width {
                                crate::theme::remeasure_text_rows(list, 1.);
                            }
                        }
                    });
                }, move |bounds, (), window, cx| {
                    if prefetch_after_layout {
                        // List prepaint has measured the rows replaced above. A gap in
                        // the measurements would otherwise evict still-visible history.
                        let _ = scroll_root.update(cx, |root, cx| {
                            let list = &root.detail_list;
                            if list.logical_scroll_top().item_ix < list.item_count() {
                                root.prefetch_detail_history(hit, None, cx);
                            }
                        });
                    }
                    window.on_mouse_event(move |event: &gpui::ScrollWheelEvent, phase, _, cx| {
                        let delta = event.delta.pixel_delta(px(20.)).y;
                        if phase != gpui::DispatchPhase::Capture
                            || (!has_message_focus && delta <= TRANSCRIPT_OVERDRAW)
                            || !bounds.contains(&event.position)
                        {
                            return;
                        }
                        let _ = scroll_root.update(cx, |root, cx| {
                            if root.message_jump.take().is_some() { cx.notify(); }
                            if delta <= TRANSCRIPT_OVERDRAW { return; }
                            let list = &root.detail_list;
                            let top = list.logical_scroll_top();
                            let known_offset = if top.item_ix == list.item_count() {
                                list.max_offset_for_scrollbar().height
                            } else {
                                -list.scroll_px_offset_for_scrollbar().y
                            };
                            if delta <= known_offset {
                                return;
                            }
                            // GPUI's pixel offset ignores unmeasured rows. Continue beyond
                            // the measured prefix using the nominal height of a history row.
                            list.scroll_by(-delta - list.viewport_bounds().size.height);
                            let start = list.logical_scroll_top().item_ix;
                            let remaining = f32::from(delta - known_offset);
                            let advance = (remaining / 56.).ceil() as usize;
                            list.scroll_to(gpui::ListOffset {
                                item_ix: start.saturating_sub(advance), offset_in_item: px(0.),
                            });
                            cx.stop_propagation();
                            cx.notify();
                        });
                    });
                }).absolute().inset_0(),
            ).child(
                gpui::list(self.detail_list.clone(), move |index, _, cx| {
                    root.update(cx, |root, cx| {
                        // Browsing history can paint a much earlier row; don't reuse
                        // that row as a live-edge viewport after a jump to the end.
                        if !away {
                            root.detail_list_drawn = Some(root.detail_list_drawn.map_or(index, |drawn| drawn.min(index)));
                        }
                        // リストの内在幅の計測でも、吹き出しの割合は会話の幅を基準にする。
                        div().w_full().px(crate::theme::SP_4)
                            .child(div().w(content_width).mx_auto()
                                .pt(if index == 0 { crate::theme::SP_3 } else { rows[index - 1].gap_before(index.checked_sub(2).and_then(|previous| rows.get(previous))) })
                                .child(if index == 0 {
                                    root.render_transcript_header(cx).into_any_element()
                                } else {
                                    root.render_transcript_rows(&rows[index - 1..index], None, None, cx)
                                }))
                            .into_any_element()
                    })
                }).flex_1().w_full().min_h_0().pb(crate::theme::SP_4)
            );
        } else {
            if windowed {
                // Every turn is on screen here.
                self.request_history_window(0..usize::MAX, cx);
            }
            self.detail_list_key = None;
            self.detail_row_tops.clear();
            self.detail_list_drawn = None;
            self.detail_row_stamps.clear();
            let find_scroll = if hit != self.detail_list_hit {
                self.detail_list_hit = hit;
                hit.map(|_| self.detail_scroll.clone())
            } else {
                None
            };
            let follow = self.detail_follow.step(key.map(|key| key.0), offset, max)
                || follow_work_log || reveal_sent;
            away = !follow && offset + max > 1.;
            if follow && find_scroll.is_none() && message_reveal.is_none() {
                self.detail_scroll.scroll_to_bottom();
            }
            let mut viewport = div().id("transcript-scroll")
                .flex().flex_col().flex_1().items_center()
                .w_full().min_w_0().min_h_0().overflow_x_hidden().overflow_y_scroll()
                .track_scroll(&self.detail_scroll).px(crate::theme::SP_4)
                .on_scroll_wheel(cx.listener(|root, _, _, cx| {
                    root.message_jump = None;
                    cx.notify();
                }));
            let message_scroll = message_reveal.map(|_| self.detail_scroll.clone());
            viewport.style().restrict_scroll_to_axis = Some(true);
            // A definite width keeps the flex basis and final markdown layout at the same width.
            detail = detail.child(viewport.child(
                div().flex().flex_col().flex_shrink_0().w(content_width).min_w_0()
                    .min_h_full().pt_3().pb_4()
                    .child(self.render_transcript_header(cx))
                    .when(!rows.is_empty(), |content| content.child(self.render_transcript_rows(&rows, find_scroll, message_scroll, cx))),
            ));
        }
        let theme = Theme::current();
        let detail = detail.when(away, |detail| detail.child(
            div().absolute().bottom(crate::theme::SP_2).left_0().right_0()
                .flex().justify_center()
                .child(crate::ui::surface_motion("transcript-latest-motion",
                    icon_button("transcript-latest", Icon::ArrowDown, "最新へ", ButtonVariant::Secondary,
                        false, true, theme)
                        .block_mouse_except_scroll()
                        .debug_selector(|| "transcript-latest".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.follow_latest_message();
                            cx.notify();
                        })),
                    crate::theme::MOTION_POP, crate::theme::MOTION_SHIFT,
                )),
        ));
        if let Some(started) = self.transcript_switch.filter(|started|
            now.saturating_duration_since(*started) < crate::theme::MOTION_FAST)
        {
            crate::ui::timed_appearance(detail, started, crate::theme::MOTION_FAST, px(0.)).into_any_element()
        } else {
            detail.into_any_element()
        }
    }
}
