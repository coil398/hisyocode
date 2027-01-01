use super::*;

pub(crate) fn render_rows(
    session: &Session,
    lang: hisyocode_core::ui_prefs::UiLanguage,
    rows: &[TranscriptRow],
    local: bool,
    mode: TranscriptDetail,
    find_hit: Option<(u32, usize)>,
    find_query: Option<&str>,
    expanded: &BTreeSet<(u32, usize)>,
    expanded_reasoning: &BTreeSet<(u32, usize, bool)>,
    markdown_cache: &std::cell::RefCell<crate::transcript::cache::MarkdownCache>,
    pending: &[crate::root::PendingPrompt],
    live_durations: Option<&LiveDurations>,
    plan: Option<&TranscriptPlan>,
    entrances: Option<(&BTreeMap<TranscriptAppearance, std::time::Instant>, bool)>,
    find_scroll: Option<gpui::ScrollHandle>,
    auto_resume: Option<(&AutoResume, u64)>,
    turn_attributions: Option<&[hisyocode_core::providers::provider_switch::TurnAttribution]>,
    message_focus: Option<&TranscriptRow>,
    message_scroll: Option<gpui::ScrollHandle>,
    approval_review_thread: Option<&str>,
    previews: &crate::root::conversation_preview_view::Surface<'_>,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let theme = crate::theme::Theme::current();
    let mono = crate::theme::conversation_code_font(cx).unwrap_or_else(|| markdown_cache.borrow().monospace(cx));
    let copied = markdown_cache.borrow().copied_code.as_ref().map(|(region, id, _)| (region.clone(), *id));
    let markdown = crate::transcript::view::MarkdownView::new(session, theme, find_query, mono, local, copied, cx);
    markdown_cache.borrow_mut().begin(ThreadKey::of(session));
    let mut body = div().debug_selector(|| "transcript-rows".into()).flex().flex_col().flex_shrink_0().w_full().min_w_0();
    if let Some(font) = crate::theme::conversation_body_font(cx) {
        body = body.font_family(font);
    }
    for (position, row) in rows.iter().enumerate() {
        let content = match row {
            TranscriptRow::Item(turn_index, first) | TranscriptRow::JoinedAssistant { turn: turn_index, first, .. } => {
                let turn = &session.turns[*turn_index];
                // The last fragment owns completion metadata. The first identifies the
                // visual row so streaming continuations keep its scroll slot, parsed
                // text, selection, and open preview.
                let joined;
                let (index, item) = match row {
                    TranscriptRow::JoinedAssistant { last, .. } => {
                        joined = TurnItem::AssistantMessage { text: joined_assistant_text(turn, *first, *last) };
                        (*last, &joined)
                    }
                    _ => (*first, &turn.items[*first]),
                };
                let key = (turn.index, *first);
                let (document, attachments) = match item {
                    TurnItem::AssistantMessage { text } => (
                        markdown_cache.borrow_mut().document(key, text, false), None,
                    ),
                    TurnItem::UserMessage { text } => {
                        let mut cache = markdown_cache.borrow_mut();
                        let document = cache.document(key, text, session.agent == AgentKind::Claude);
                        let attachments = cache.attachments(
                            key, AttachmentContext::of(session, local), adjacent_attachments(turn, *first),
                            true,
                        );
                        (document, attachments)
                    }
                    _ => (None, None),
                };
                let attribution = turn_attributions.and_then(|attributions| attributions.get(*turn_index))
                    .filter(|_| first_assistant_message(turn, *first));
                let container = div().when_some(attribution, |row, attribution| row.child(
                    crate::root::provider_switch_ui::provider_badge(&attribution.provider, attribution.model.as_deref(), theme)
                        .debug_selector(|| "turn-provider-badge".into()),
                ));
                append_turn_item(container, turn.index, index, key, item, attachments.as_deref().unwrap_or_default(),
                    theme, find_hit.is_some_and(|hit| row.matches(session, hit)), find_query, expanded, interrupted_message_index(turn) == Some(index),
                    session, &markdown, document.as_deref(), None, tool_view::compaction_running(session.compacting_since, turn, index),
                    auto_resume.filter(|_| *turn_index + 1 == session.turns.len()), lang, approval_review_thread, previews, cx)
            }
            TranscriptRow::Pending(id) => {
                let prompt = pending.iter().find(|prompt| prompt.id == *id).expect("pending transcript row");
                let TurnItem::UserMessage { text } = &prompt.item else { unreachable!("pending prompt item") };
                let key = (u32::MAX, *id);
                let mut cache = markdown_cache.borrow_mut();
                let document = cache.document(key, text, false);
                let attachments = cache.attachments(key, AttachmentContext::of(session, local), prompt.images.clone(), false)
                    .unwrap_or_else(|| prompt.images.iter().map(|path| {
                        PreparedAttachment::from_path(path, local.then(|| path.clone()))
                    }).collect());
                div().debug_selector(|| "pending-user-message".into())
                    .child(append_turn_item(
                        div(), u32::MAX, *id, key, &prompt.item, &attachments, theme, false, None,
                        expanded, false, session, &markdown, document.as_deref(), Some(prompt), false, None, lang, None, previews, cx,
                    ))
            }
            TranscriptRow::Attachments { turn, range } => {
                let turn_obj = &session.turns[*turn];
                let paths = attachment_paths(turn_obj, range.clone());
                let attachments = markdown_cache.borrow_mut().attachments(
                    (turn_obj.index, range.start), AttachmentContext::of(session, local), paths, false,
                );
                let attachments = attachments.as_deref().unwrap_or_default();
                div().child(message_bubble(
                    true,
                    attachments.len() <= 1,
                    format!("transcript-message-{}-{}", turn_obj.index, range.start),
                    message_footer(None, None, turn_obj.index, range.start, false, false, None, theme, cx),
                    render_attachments(turn_obj.index, range.start, attachments, theme, cx),
                    theme,
                    false,
                ))
            }
            TranscriptRow::WorkLog { key, turn, range, open } => {
                let on_demand;
                let presentation = if let Some(header) = plan.and_then(|plan| plan.work_logs.get(key)) {
                    header
                } else {
                    let turn = &session.turns[*turn];
                    let entries = range.clone().filter(|&index| shows_in_detail(&turn.items[index]));
                    on_demand = WorkLogPresentation::from_turn(turn, range.clone(), entries);
                    &on_demand
                };
                div().child(work_log_header(*key, presentation, mode == TranscriptDetail::Thinking, *open, theme, live_durations, cx))
            }
            TranscriptRow::WorkImages { key, turn, range, slots } => {
                let images = tool_images(&session.turns[*turn], range.clone());
                markdown.images_with_slots(&images, Some(slots), &work_images_id(*key))
            }
            TranscriptRow::WorkMore { key, hidden, .. } => {
                let key = *key;
                div().pl(crate::theme::SP_4).child(disclosure(
                    format!("work-log-more-{}", key.element_id()), false, None,
                    format!("さらに {hidden} 件"), String::new(), theme.fg[1], theme, cx,
                    move |root| root.show_all_work_log_entries(key),
                ))
            }
            TranscriptRow::History(_) => unreachable!("history placeholders are rendered by the virtual list"),
            TranscriptRow::WorkItem(turn_index, index, _) => {
                let turn = &session.turns[*turn_index];
                let on_demand;
                let create_presentation = || WorkPresentation::new(turn, *index, session.cwd.as_deref());
                let presentation = if let Some(presentation) = plan.and_then(|plan| plan.work_items.get(&(*turn_index, *index))) {
                    presentation.get_or_init(create_presentation)
                } else {
                    on_demand = create_presentation();
                    &on_demand
                };
                let index = *index;
                let key = (turn.index, index);
                let hit = find_hit == Some(key);
                div().pl(crate::theme::SP_4).child(match presentation {
                    WorkPresentation::Reasoning { closed_title } => reasoning_block(turn, index, closed_title, hit,
                        find_query, mode != TranscriptDetail::Replies, expanded_reasoning, theme, cx),
                    WorkPresentation::Tool(tool) => {
                        let open = hit || ((mode == TranscriptDetail::Tools) ^ expanded.contains(&key));
                        tool_row(turn, index, tool, (open, hit), find_query, theme, cx)
                    }
                })
            }
        };
        let scroll = find_scroll.as_ref().filter(|_| find_hit.is_some_and(|hit| row.matches(session, hit)));
        let focused = message_focus == Some(row);
        let content = content.w_full().min_w_0()
            .when(focused, |content| {
                content.relative().child(div().absolute().inset_0()
                    .debug_selector(|| "transcript-message-focus".into())
                    .rounded(crate::theme::R_SM).border_1().border_color(rgb(theme.ring)))
            })
            .when_some(message_scroll.clone().filter(|_| focused), |content, scroll| {
                let view = cx.entity_id();
                content.relative().child(gpui::canvas(|_, _, _| (), move |bounds, (), _, cx| {
                    let viewport = scroll.bounds();
                    let offset = scroll.offset();
                    let dy = if bounds.top() < viewport.top() || bounds.size.height > viewport.size.height {
                        viewport.top() - bounds.top()
                    } else {
                        (viewport.bottom() - bounds.bottom()).min(px(0.))
                    };
                    if dy != px(0.) {
                        scroll.set_offset(gpui::point(offset.x,
                            (offset.y + dy).clamp(-scroll.max_offset().height, px(0.))));
                        cx.defer(move |cx| cx.notify(view));
                    }
                }).absolute().inset_0())
            })
            .when_some(scroll.cloned(), |content, scroll| {
                let view = cx.entity_id();
                content.relative().child(gpui::canvas(|_, _, _| (), move |bounds, (), _, cx| {
                    let offset = scroll.offset();
                    let y = (scroll.bounds().top() - bounds.top() + offset.y)
                        .clamp(-scroll.max_offset().height, px(0.));
                    if y != offset.y {
                        scroll.set_offset(gpui::point(offset.x, y));
                        cx.defer(move |cx| cx.notify(view));
                    }
                }).absolute().inset_0())
            });
        if let Some((started, virtualized)) = entrances.and_then(|(entrances, virtualized)|
            entrances.get(&row.appearance_key()?).map(|started| (*started, virtualized)))
        {
            let shift = if virtualized { px(0.) } else { crate::theme::MOTION_SHIFT };
            body = body.child(div().when(position > 0, |outer| outer.pt(row.gap_before(rows.get(position - 1))))
                .child(crate::ui::timed_appearance(content, started, crate::theme::MOTION_BASE, shift)));
        } else {
            body = body.child(div().when(position > 0, |outer| outer.pt(row.gap_before(rows.get(position - 1))))
                .child(content));
        }
    }
    crate::transcript::cache::MarkdownCache::finish(markdown_cache, cx);
    body
}

pub(crate) fn interrupted_message_index(turn: &hisyocode_core::session::Turn) -> Option<usize> {
    if turn.status != TurnStatus::Interrupted {
        return None;
    }
    turn.items.iter().rposition(|item| matches!(item,
        TurnItem::UserMessage { .. } | TurnItem::AssistantMessage { .. }))
}

pub(crate) fn usage_limit_completed_at(session: &Session) -> Option<u64> {
    let turn = session.turns.last()?;
    (turn.status == TurnStatus::Failed(ErrorClass::UsageLimit)).then_some(turn.completed_at).flatten()
}

fn usage_reset_time(reset_at_ms: u64, now_ms: u64) -> String {
    use hisyocode_core::sys::{local_clock, local_date};

    let clock = local_clock(reset_at_ms);
    let clock = &clock[..5];
    let clock = clock.strip_prefix('0').unwrap_or(clock);
    let date = local_date(reset_at_ms);
    if date == local_date(now_ms) {
        clock.to_owned()
    } else {
        let month = date[5..7].trim_start_matches('0');
        let day = date[8..10].trim_start_matches('0');
        format!("{month}/{day} {clock}")
    }
}

#[derive(Clone, Copy)]
pub(super) enum UsageLimitMessageKind { Retry, AutoResume, Cancelled }

pub(super) fn usage_limit_message(reset_at_ms: u64, now_ms: u64, lang: hisyocode_core::ui_prefs::UiLanguage,
    kind: UsageLimitMessageKind) -> String {
    let reset = usage_reset_time(reset_at_ms, now_ms);
    if lang == hisyocode_core::ui_prefs::UiLanguage::En {
        let until = hisyocode_core::session::remaining_time_en(reset_at_ms, now_ms);
        return match kind {
            UsageLimitMessageKind::Retry => format!("Usage limit reached. Will try again at {reset} ({until})"),
            UsageLimitMessageKind::AutoResume => format!("Usage limit reached. Will resume automatically at {reset} ({until})"),
            UsageLimitMessageKind::Cancelled => format!("Usage limit reached. Resets at {reset} ({until})"),
        };
    }
    let until = hisyocode_core::session::remaining_time(reset_at_ms, now_ms);
    match kind {
        UsageLimitMessageKind::Retry => format!("利用上限に達しました。{reset}（{until}）に再開を試します"),
        UsageLimitMessageKind::AutoResume => format!("利用上限に達しました。{reset}（{until}）に自動で再開します"),
        UsageLimitMessageKind::Cancelled => format!("利用上限に達しました。{reset}（{until}）にリセットされます"),
    }
}

fn append_turn_item<E: ParentElement>(
    body: E,
    turn: u32,
    item_index: usize,
    row: (u32, usize),
    item: &TurnItem,
    attachments: &[PreparedAttachment],
    theme: crate::theme::Theme,
    hit: bool,
    find_query: Option<&str>,
    expanded: &BTreeSet<(u32, usize)>,
    interrupted: bool,
    session: &Session,
    markdown: &crate::transcript::view::MarkdownView<'_>,
    message: Option<&crate::transcript::cache::Message>,
    pending_prompt: Option<&crate::root::PendingPrompt>,
    compacting: bool,
    auto_resume: Option<(&AutoResume, u64)>,
    lang: hisyocode_core::ui_prefs::UiLanguage,
    approval_review_thread: Option<&str>,
    previews: &crate::root::conversation_preview_view::Surface<'_>,
    cx: &mut Context<crate::root::RootView>,
) -> E {
    match item {
        TurnItem::UserMessage { text } | TurnItem::AssistantMessage { text } => {
            let mine = matches!(item, TurnItem::UserMessage { .. });
            let pending = pending_prompt.is_some();
            let key = (turn, item_index);
            if let Some((summary, decoded)) = message.and_then(|model| model.system_note.as_ref()) {
                let expanded = hit || expanded.contains(&key);
                return body.child(div().w_full().min_w_0()
                    .child(disclosure(format!("system-note-{turn}-{item_index}"), expanded, None, summary.clone(),
                        String::new(), theme.fg[2], theme, cx, move |root| root.toggle_tool(turn, item_index)))
                    .when(expanded, |note| note.child(div().pl_4().text_color(rgb(theme.fg[1]))
                        .child(stacked_text(decoded, theme, find_query)))));
            }
            if mine && !pending && text.trim().is_empty() && attachments.is_empty() {
                return body;
            }
            let preview = message.is_none().then(|| crate::transcript::cache::plain_preview(text)).flatten();
            let message = message.or(preview.as_ref());
            let short = attachments.len() <= 1 && (message.is_some_and(|message| message.short)
                || (mine && text.trim().is_empty()));
            // 会話を巻き戻す公式の手順があるプロバイダーだけ「ここから編集」を出す。
            let editable = mine && !pending && !session.id.0.starts_with('@')
                && hisyocode_core::git::rollback::official_method(runtime_name(&session.agent)).is_some();
            let source = message.filter(|m| m.source.as_ref() == text)
                .map_or_else(|| Arc::<str>::from(text.as_str()), |m| m.source.clone());
            let plain = message.map_or_else(|| source.clone(), |m| m.document.plain.clone());
            let selection = markdown.selection(row, plain, source, cx);
            let rendered = message.map_or_else(div, |m| markdown.render(&m.document, row, short, &selection, cx));
            let rendered = rendered.when_some(message.filter(|m| !mine && !m.previews.is_empty()), |body, m| {
                div().w_full().min_w_0().flex().flex_col().gap(crate::theme::SP_2)
                    .child(previews.cards(row, &m.previews, lang, theme, cx))
                    .child(body)
            });
            let content = if attachments.is_empty() {
                rendered
            } else {
                let thumbs = render_attachments(turn, item_index, attachments, theme, cx);
                if text.trim().is_empty() {
                    thumbs
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap(crate::theme::SP_2)
                        .min_w_0()
                        .child(thumbs)
                        .child(rendered)
                }
            };
            // Use the existing footer so the message stays put when the receipt arrives.
            let footer = message_footer(
                Some(Arc::<str>::from(text.as_str())), message.map(|m| m.source.clone()), turn, item_index, editable, interrupted,
                (!pending).then(|| message_meta(session, turn, item_index, mine, cx)).flatten(), theme, cx,
            ).when_some(pending_prompt, |footer, prompt| {
                let (selector, label) = if prompt.receipt_unconfirmed {
                    ("unconfirmed-user-message", "受け取りを確認できません")
                } else {
                    ("sending-user-message", "送信中")
                };
                footer.child(div().debug_selector(|| selector.into()).min_w_0().truncate()
                    .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                    .child(hisyocode_core::i18n::ui_label(lang, label)))
            });
            let bubble = message_bubble(
                mine,
                short,
                format!("transcript-message-{turn}-{item_index}"),
                footer,
                mark_hit(content, hit, theme),
                theme,
                pending,
            );
            body.child(selection.with_context_menu(bubble, None))
        }
        TurnItem::ApprovalReview(review) => {
            use hisyocode_core::i18n::ui_label;
            let heading = ui_label(lang, review.decision.label());
            let open = expanded.contains(&(turn, item_index));
            let button = |id, label, variant| crate::ui::compact_button(
                SharedString::from(format!("{id}-{turn}-{item_index}")), ui_label(lang, label), variant, false, true, theme,
            );
            let toggle = move |root: &mut crate::root::RootView, _: &ClickEvent, _: &mut Window, cx: &mut Context<crate::root::RootView>| {
                root.toggle_tool(turn, item_index);
                cx.notify();
            };
            let eligible = review.can_retry() && approval_review_thread == Some(review.thread_id.as_str());
            let detail = div().flex().flex_col().gap(crate::theme::SP_2)
                .child(stacked_text(&review.action_text(), theme, find_query).debug_selector(|| "approval-review-action".into()))
                .when_some(review.reason.as_deref(), |row, reason| row.child(
                    stacked_text(reason, theme, find_query).debug_selector(|| "approval-review-reason".into())));
            let content = if eligible && open {
                let review = review.clone();
                crate::ui::popover_surface(theme).flex().flex_col().gap(crate::theme::SP_2).p_3()
                    .debug_selector(|| "approval-review-confirmation".into())
                    .child(detail)
                    .child(ui_label(lang, "この操作を確認したことを Codex に伝え、同じ会話で再試行を頼みます。"))
                    .child(div().flex().gap(crate::theme::SP_2)
                        .child(button("cancel-review", "キャンセル", crate::ui::ButtonVariant::Ghost).on_click(cx.listener(toggle)))
                        .child(button("retry-review", "再審査を頼む", crate::ui::ButtonVariant::Primary)
                            .debug_selector(|| "approval-review-retry".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.toggle_tool(turn, item_index);
                                root.last_error = root.retry_approval_review(review.clone()).err();
                                cx.notify();
                            }))))
            } else {
                detail.when(eligible, |row| row.child(
                    button("review-denial", "確認して再審査", crate::ui::ButtonVariant::Ghost)
                        .debug_selector(|| "approval-review-open".into())
                        .on_click(cx.listener(toggle))))
            };
            body.child(div().w_full().min_w_0().flex().flex_col().gap(crate::theme::SP_2)
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .debug_selector(|| "approval-review".into())
                .child(div().debug_selector(|| "approval-review-result".into()).child(heading))
                .child(content))
        }
        TurnItem::Notice { text } if text == "送信前に圧縮" => {
            if compacting {
                body
            } else {
                body.child(div().w_full().min_w(px(0.))
                    .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                    .debug_selector(|| "cache-compaction-done".into())
                    .child("圧縮しました"))
            }
        }
        TurnItem::Error { class, message } => {
            let key = (turn, item_index);
            let open = hit || expanded.contains(&key);
            let auto_resume = auto_resume.filter(|_| *class == ErrorClass::UsageLimit);
            let title: SharedString = match (class, auto_resume) {
                (ErrorClass::UsageLimit, Some((entry, _))) if entry.estimated && entry.cancelled =>
                    "利用上限に達しました。リセットされたら送り直してください".into(),
                (ErrorClass::UsageLimit, Some((entry, now_ms))) if entry.estimated => {
                    let resume_at_ms = entry.resume_at_ms();
                    usage_limit_message(resume_at_ms, now_ms, lang, UsageLimitMessageKind::Retry).into()
                }
                (ErrorClass::UsageLimit, Some((entry, now_ms))) => {
                    usage_limit_message(entry.reset_at_ms, now_ms, lang,
                        if entry.cancelled { UsageLimitMessageKind::Cancelled } else { UsageLimitMessageKind::AutoResume }).into()
                }
                (ErrorClass::UsageLimit, None) => "利用上限に達しました。リセットされたら送り直してください".into(),
                (ErrorClass::Transport, _) => "接続が切れました。接続先を確認してください".into(),
                (ErrorClass::Permission, _) => "操作を許可できません。権限を確認してください".into(),
                _ => "応答が止まりました。詳細を確認して再試行してください".into(),
            };
            let title = hisyocode_core::i18n::format_error(lang, &title);
            let banner = crate::ui::error_banner_shell(theme)
                .id(("transcript-error", item_index))
                .debug_selector(|| "transcript-error".into())
                .child(div().flex_1().min_w_0().child(title))
                .when_some(auto_resume.filter(|(entry, _)| !entry.cancelled), |banner, (entry, _)| {
                    let thread = ThreadKey::of(session);
                    let completed_at_ms = entry.completed_at_ms;
                    banner.child(crate::ui::compact_button(("cancel-auto-resume", item_index), hisyocode_core::i18n::ui_label(lang, "自動再開を止める"),
                        crate::ui::ButtonVariant::Ghost, false, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            if root.cancel_auto_resume(&thread, completed_at_ms) {
                                cx.notify();
                            }
                        })))
                })
                .when(!message.is_empty(), |banner| banner.child(
                    crate::ui::compact_button(("transcript-error-details", item_index), hisyocode_core::i18n::ui_label(lang, "詳細"),
                        crate::ui::ButtonVariant::Ghost, open, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.toggle_tool(turn, item_index);
                            cx.notify();
                        }))));
            body.child(div().when(hit, |row| row.debug_selector(|| "error-search-hit".into()))
                .child(banner)
                .when(open && !message.is_empty(), |row| row.child(
                    crate::ui::error_banner_details(message.clone(), theme))))
        }
        TurnItem::OutputPreviews { previews: tool } => body.child(previews.cards((turn, item_index), tool, lang, theme, cx)),
        TurnItem::OutputImages { images, .. } => body.child(markdown.images(images, &format!("output-{turn}-{item_index}"))),
        other => match item_text(other) {
            Some(text) => body.child(mark_hit(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(stacked_text(&text, theme, find_query)),
                hit,
                theme,
            )),
            None => body,
        },
    }
}

/// 横幅に余裕があれば一行で収まる短い発言。
pub(crate) fn is_short_message(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty()
        && text.len() <= 160
        && !text.contains('\n')
        && !text.contains('$')
        && !text.contains('`')
        && !text.starts_with('#')
        && !text.starts_with("- ")
        && text.chars().count() <= 40
}

const MESSAGE_LINE_HEIGHT: f32 = 1.6;

/// 自分の発言は右寄せの吹き出し、相手の発言は左寄せの本文。
fn message_bubble(
    mine: bool,
    short: bool,
    group: String,
    footer: gpui::Div,
    content: gpui::Div,
    theme: crate::theme::Theme,
    pending: bool,
) -> gpui::Div {
    let bubble = div()
        .flex()
        .flex_col()
        .gap(crate::theme::SP_1)
        .max_w(gpui::relative(if mine { 0.8 } else { 1. }))
        .min_w(px(0.))
        // 長い発言は幅を決めてから折り返す（縮む箱のままだと高さを狭い幅で測ってしまう）。
        .when(!short || !mine, |bubble| bubble.w(gpui::relative(if mine { 0.8 } else { 1. })))
        .px(crate::theme::SP_3)
        .py(crate::theme::SP_2)
        .rounded(crate::theme::R_LG)
        .text_size(crate::theme::TEXT_BASE)
        .line_height(gpui::relative(MESSAGE_LINE_HEIGHT))
        .child(content);
    // 相手の発言は囲まずに本文として置く（カードを重ねない）。自分の発言だけ控えめな面に載せる。
    let bubble = if mine {
        bubble
            .px(crate::theme::SP_4)
            .py(crate::theme::SP_2_5)
            .bg(rgb(if pending { theme.bg[1] } else { theme.card }))
            .border_1()
            .border_color(rgb(theme.line))
            .debug_selector(|| "user-message-bubble".into())
    } else {
        bubble.px(px(0.)).py_0().debug_selector(|| "assistant-message".into())
    };
    // 操作は吹き出しの下に確保した行へ出す（吹き出しの中に重ねると最後の行を隠す）。
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.))
        .group(group)
        .child(div()
            .flex()
            .w_full()
            .min_w(px(0.))
            .when(mine, |row| row.justify_end())
            .child(bubble))
        .child(footer)
}

#[derive(Clone)]
pub(crate) struct RecentMessagePreview {
    pub(crate) items: Arc<[TurnItem]>,
    pub(crate) list: gpui::ListState,
}

impl RecentMessagePreview {
    pub(crate) fn new(items: Vec<TurnItem>) -> Self {
        // 画面の下端から折り返し後の高さを測り、表示領域が埋まったところで止める。
        let list = gpui::ListState::new(items.len(), gpui::ListAlignment::Bottom, px(0.));
        Self { items: items.into(), list }
    }

    pub(crate) fn render(&self, content_width: gpui::Pixels) -> gpui::AnyElement {
        let items = self.items.clone();
        div().id("transcript-scroll").debug_selector(|| "recent-message-preview".into())
            .flex().flex_col().flex_1().w_full().min_w_0().min_h_0()
            .child(gpui::list(self.list.clone(), move |index, window, _| {
                let (mine, text) = match &items[index] {
                    TurnItem::UserMessage { text } => (true, text.as_str()),
                    TurnItem::AssistantMessage { text } => (false, text.as_str()),
                    _ => return div().into_any_element(),
                };
                // 長い 1 件のうち画面外に出る行も組版しない。改行がなくても全角で一画面を目安にする。
                let font = crate::theme::TEXT_BASE.to_pixels(window.rem_size());
                let lines = (window.viewport_size().height / (font * MESSAGE_LINE_HEIGHT)).ceil().max(1.) as usize;
                let columns = (content_width / font).ceil().max(1.) as usize;
                let offset = text.floor_char_boundary(text.len().saturating_sub(lines * columns * 3));
                let start = text[offset..].rmatch_indices('\n').nth(lines - 1)
                    .map_or(offset, |(at, _)| offset + at + 1);
                let text = if start == 0 { text.to_owned() } else { format!("（前の内容を省略）\n{}", &text[start..]) };
                let short = is_short_message(&text);
                let content = div().w_full().min_w_0().whitespace_normal().child(text);
                let bubble = message_bubble(mine, short, format!("recent-message-{index}"),
                    div(), content, crate::theme::Theme::current(), false);
                div().w_full().px(crate::theme::SP_4)
                    .child(div().w(content_width).mx_auto().pt(crate::theme::SP_4)
                        .child(bubble.debug_selector(move || format!("recent-message-{index}"))))
                    .into_any_element()
            }).flex_1().w_full().min_h_0().pb(crate::theme::SP_4))
            .into_any_element()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TimelineSegment {
    Item(usize),
    JoinedAssistant { first: usize, last: usize },
    Attachments(Range<usize>),
    Work(Range<usize>),
}

pub(super) fn is_tool_image(item: &TurnItem) -> bool {
    matches!(item, TurnItem::OutputImages { tool: true, .. })
}

pub(super) fn tool_images(turn: &Turn, range: Range<usize>) -> Vec<ConversationImage> {
    turn.items[range].iter().flat_map(|item| match item {
        TurnItem::OutputImages { images, tool: true } => images.as_slice(),
        _ => &[],
    }).cloned().collect()
}

pub(super) fn work_images_id(key: WorkLogKey) -> String {
    format!("work-{}", key.element_id())
}

pub(super) fn is_work(item: &TurnItem) -> bool {
    tool_view::is_tool(item) || matches!(item, TurnItem::Reasoning { .. }) || is_tool_image(item)
}

fn is_attachment(item: &TurnItem) -> bool {
    matches!(item, TurnItem::Attachment { .. })
}

pub(crate) fn joined_assistant_text(turn: &Turn, first: usize, last: usize) -> String {
    turn.items[first..=last].iter().filter_map(|item| match item {
        TurnItem::AssistantMessage { text } => Some(text.as_str()),
        _ => None,
    }).collect()
}

// Require a literal run of blank reasoning items between two reply fragments.
// Other hidden items still end the run, as do visible reasoning and tools.
fn last_joined_assistant(items: &[TurnItem], first: usize) -> usize {
    let mut last = first;
    loop {
        let mut next = last + 1;
        while matches!(items.get(next), Some(TurnItem::Reasoning { text }) if text.trim().is_empty()) {
            next += 1;
        }
        if next == last + 1 || !matches!(items.get(next), Some(TurnItem::AssistantMessage { .. })) {
            return last;
        }
        last = next;
    }
}

// A tool can arrive between streamed fragments of one Japanese sentence.
fn tool_continuation(items: &[TurnItem], previous: usize) -> Option<(usize, Range<usize>)> {
    let TurnItem::AssistantMessage { text } = &items[previous] else { return None };
    let end = text.chars().next_back()?;
    if !matches!(end, '\u{3041}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}') {
        return None;
    }
    let mut work_first = None;
    let mut work_last = 0;
    let mut has_tool = false;
    for (i, item) in items.iter().enumerate().skip(previous + 1) {
        if is_work(item) && !is_tool_image(item)
            && !matches!(item, TurnItem::Reasoning { text } if !text.trim().is_empty())
        {
            work_first.get_or_insert(i);
            work_last = i;
            has_tool |= tool_view::is_tool(item);
        } else if let TurnItem::AssistantMessage { text } = item {
            return (has_tool && text.starts_with(|c: char| matches!(c, '\u{3041}'..='\u{3096}')))
                .then(|| (i, work_first.unwrap()..work_last + 1));
        } else if is_work(item) || shows_in_detail(item) || is_attachment(item) {
            return None;
        }
    }
    None
}

pub(super) fn timeline_segments(all_items: &[TurnItem]) -> impl Iterator<Item = TimelineSegment> + '_ {
    let mut items = all_items.iter().enumerate()
        .filter(|(_, item)| is_work(item) || shows_in_detail(item) || is_attachment(item))
        .peekable();
    let mut prev_user = false;
    let mut pending_work = std::collections::VecDeque::new();
    std::iter::from_fn(move || loop {
        if let Some(range) = pending_work.pop_front() {
            return Some(TimelineSegment::Work(range));
        }
        let (first, item) = items.next()?;
        if is_attachment(item) {
            let mut last = first;
            while let Some((index, _)) = items.next_if(|(_, item)| is_attachment(item)) {
                last = index;
            }
            let next_is_user = items
                .peek()
                .is_some_and(|(_, next)| matches!(next, TurnItem::UserMessage { .. }));
            let absorbed = next_is_user || prev_user;
            prev_user = false;
            if absorbed {
                continue;
            }
            return Some(TimelineSegment::Attachments(first..last + 1));
        }
        if !is_work(item) {
            prev_user = matches!(item, TurnItem::UserMessage { .. });
            if matches!(item, TurnItem::AssistantMessage { .. }) {
                let mut last = last_joined_assistant(all_items, first);
                while let Some((next, work)) = tool_continuation(all_items, last) {
                    pending_work.push_back(work);
                    last = last_joined_assistant(all_items, next);
                }
                if last > first {
                    while items.next_if(|&(index, _)| index <= last).is_some() {}
                    return Some(TimelineSegment::JoinedAssistant { first, last });
                }
            }
            return Some(TimelineSegment::Item(first));
        }
        prev_user = false;
        let mut last = first;
        let mut visible = shows_in_detail(item) || is_tool_image(item);
        while let Some((index, item)) = items.next_if(|(_, item)| is_work(item)) {
            last = index;
            visible |= shows_in_detail(item) || is_tool_image(item);
        }
        if visible {
            return Some(TimelineSegment::Work(first..last + 1));
        }
    })
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

/// ユーザー発言の直前・直後の添付と、本文内 `添付画像:` 行を重複なく集める。
pub(crate) fn user_message_attachments(turn: &Turn, item_index: usize) -> Vec<PathBuf> {
    let mut out = adjacent_attachments(turn, item_index);
    if let TurnItem::UserMessage { text } = &turn.items[item_index] {
        append_text_attachments(&mut out, text);
    }
    out
}

pub(super) fn attachment_paths(turn: &Turn, range: Range<usize>) -> Vec<PathBuf> {
    turn.items[range].iter().filter_map(|item| match item {
        TurnItem::Attachment { path } => Some(path.clone()),
        _ => None,
    }).collect()
}

pub(super) fn adjacent_attachments(turn: &Turn, item_index: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut before = Vec::new();
    for item in turn.items[..item_index].iter().rev() {
        if let TurnItem::Attachment { path } = item {
            before.push(path.clone());
        } else if is_work(item) || shows_in_detail(item) {
            break;
        }
    }
    for path in before.into_iter().rev() {
        push_unique_path(&mut out, path);
    }
    let mut after = Vec::new();
    let mut followed_by_user = false;
    for item in &turn.items[item_index + 1..] {
        if let TurnItem::Attachment { path } = item {
            after.push(path.clone());
        } else if is_work(item) || shows_in_detail(item) {
            followed_by_user = matches!(item, TurnItem::UserMessage { .. });
            break;
        }
    }
    if !followed_by_user {
        for path in after {
            push_unique_path(&mut out, path);
        }
    }
    out
}

pub(crate) fn append_text_attachments(out: &mut Vec<PathBuf>, text: &str) {
    let mut in_images = false;
    for line in text.lines() {
        if line == "添付画像:" {
            in_images = true;
        } else if in_images {
            let path = Path::new(line);
            in_images = path.has_root() || line.as_bytes().get(1) == Some(&b':');
            if in_images {
                push_unique_path(out, path.to_path_buf());
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AttachmentContext {
    pub(super) local: bool,
    pub(super) cwd: Option<PathBuf>,
    pub(super) location: Option<hisyocode_core::agent::location::Location>,
}

pub(crate) struct PreparedAttachment {
    pub(super) name: String,
    pub(super) resolved: Option<PathBuf>,
    pub(super) is_image: bool,
}

impl PreparedAttachment {
    fn from_path(path: &Path, resolved: Option<PathBuf>) -> Self {
        let name = path.file_name()
            .map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned());
        let is_image = hisyocode_core::text::file_view::is_image(resolved.as_deref().unwrap_or(path));
        Self { name, resolved, is_image }
    }
}

impl AttachmentContext {
    pub(super) fn of(session: &Session, local: bool) -> Self {
        Self { local, cwd: session.cwd.clone(), location: session.location.clone() }
    }

    pub(crate) fn prepare(&self, paths: &[PathBuf]) -> Arc<[PreparedAttachment]> {
        let _span = hisyocode_core::dlog::slow("transcript.attachments");
        paths.iter().map(|path| PreparedAttachment::from_path(path, self.resolve(path))).collect()
    }

    pub(super) fn resolve(&self, path: &Path) -> Option<PathBuf> {
        if !self.local {
            return None;
        }
        if path.is_file() {
            return Some(path.to_path_buf());
        }
        let location = self.location.clone().or_else(|| {
            let (distro, _) = hisyocode_core::agent::location::unc_linux(
                &self.cwd.as_ref()?.to_string_lossy(),
            )?;
            Some(hisyocode_core::agent::location::Location::Wsl { distro })
        }).unwrap_or_default();
        crate::transcript::link::resolve_file(
            &path.to_string_lossy(),
            self.cwd.as_deref(),
            &location,
            hisyocode_core::agent::location::HostOs::current(),
            Some(&hisyocode_core::sys::home_dir()),
            std::env::var("WSL_DISTRO_NAME").ok().as_deref(),
        ).ok().filter(|resolved| resolved.is_file())
    }
}

fn render_attachments(
    turn: u32,
    item_index: usize,
    paths: &[PreparedAttachment],
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let mut row = div()
        .flex()
        .flex_wrap()
        .gap(crate::theme::SP_2)
        .pt(crate::theme::SP_1)
        .min_w_0();
    for (index, attachment) in paths.iter().enumerate() {
        let PreparedAttachment { name, resolved, is_image } = attachment;
        if *is_image {
            if let Some(file_path) = resolved.clone() {
                let thumb = div()
                    .id(SharedString::from(format!("transcript-attachment-{turn}-{item_index}-{index}")))
                    .debug_selector(|| "transcript-attachment-thumb".into())
                    .flex_shrink_0()
                    .w(px(180.))
                    .h(px(112.))
                    .overflow_hidden()
                    .rounded(crate::theme::R_SM)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.bg[1]))
                    .cursor_pointer()
                    .hover(move |style| style.border_color(rgb(theme.line_strong)))
                    .tooltip(crate::theme::tooltip(format!("画像を開く · {name}")))
                    .child(crate::transcript::image::attachment_thumbnail(&file_path, name.clone().into(), theme, cx.weak_entity()).size_full())
                    .on_click(cx.listener({
                        let file_path = file_path.clone();
                        move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.load_file_view(&file_path).err();
                            cx.notify();
                        }
                    }));
                row = row.child(crate::transcript::image::ImageTarget::file(&file_path).attach(thumb, cx.weak_entity()));
                continue;
            }
        }
        let kind = if *is_image { "画像" } else { "添付" };
        let mut chip = div()
            .id(SharedString::from(format!("transcript-attachment-{turn}-{item_index}-{index}")))
            .debug_selector(|| "transcript-attachment-chip".into())
            .flex()
            .items_center()
            .gap_1()
            .max_w(px(240.))
            .px(crate::theme::SP_2)
            .py(crate::theme::SP_1)
            .rounded(crate::theme::R_SM)
            .border_1()
            .border_color(rgb(theme.line))
            .bg(rgb(theme.bg[1]))
            .text_size(crate::theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[1]))
            .child(crate::theme::single_line(format!("{kind} · {name}")));
        if let Some(file_path) = resolved.clone() {
            chip = chip
                .cursor_pointer()
                .hover(move |style| style.border_color(rgb(theme.line_strong)))
                .tooltip(crate::theme::tooltip(format!("開く · {name}")))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.load_file_view(&file_path).err();
                    cx.notify();
                }));
        }
        row = row.child(chip);
    }
    row
}

pub(super) fn tool_output(item: &TurnItem) -> Option<&str> {
    match item {
        TurnItem::Command { output, .. } => output.as_deref(),
        _ => None,
    }
}

fn tool_row(
    turn: &Turn,
    index: usize,
    tool: &ToolPresentation,
    (open, hit): (bool, bool),
    find_query: Option<&str>,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    use crate::theme::StatusTone;
    let item = &turn.items[index];
    let turn_index = turn.index;
    let color = match tool.tone {
        StatusTone::Running => theme.info,
        StatusTone::Error => theme.danger,
        _ => theme.fg[1],
    };
    let mut row = div().flex().flex_col().gap(crate::theme::SP_1).w_full().min_w_0()
        .child(disclosure(
            format!("tool-toggle-{turn_index}-{index}"), open, Some(tool.icon), tool.activity.text.clone(),
            tool.summary.clone(), color, theme, cx, move |root| root.toggle_tool(turn_index, index),
        ).when(tool.activity.monospace, |label| label.font_family(crate::theme::font_mono())));
    if open {
        if let Some(arguments) = tool_view::tool_arguments(turn, index) {
            row = row.child(code_block(format!("tool-command-{turn_index}-{index}"), None, &arguments, theme, find_query));
        }
        if let Some(output) = tool_output(item).filter(|output| !output.is_empty()) {
            row = row.child(code_block(format!("tool-output-{turn_index}-{index}"), None, output, theme, find_query));
        }
    }
    mark_hit(row, hit, theme)
}

pub(super) fn disclosure(
    id: String,
    open: bool,
    icon: Option<crate::ui::Icon>,
    title: String,
    summary: String,
    color: u32,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
    toggle: impl Fn(&mut crate::root::RootView) + Copy + 'static,
) -> gpui::Stateful<gpui::Div> {
    let selector = if id.starts_with("work-log-more-") { "work-log-more" }
        else if id.starts_with("work-log-") { "work-log" }
        else if id.starts_with("reasoning-") { "reasoning-block" }
        else if icon.is_none() { "system-note" } else { "tool-row" };
    div().id(SharedString::from(id))
        .debug_selector(move || selector.into())
        .key_context("tool-disclosure")
        .tab_index(0)
        .cursor_pointer()
        .flex().items_center().gap_2().w_full().min_w_0()
        .px(crate::theme::SP_2_5).py(crate::theme::SP_1).h(crate::theme::CONTROL_SM_H)
        .rounded(crate::theme::R_SM)
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .border_1().border_color(gpui::transparent_black())
        .hover(move |style| style.bg(rgb(theme.bg[2])))
        .focus_visible(move |style| style.border_color(rgb(theme.ring)))
        .transition_colors(crate::theme::MOTION_FAST, crate::theme::ease_out,
            |cx| !crate::theme::reduce_motion(cx))
        .child(crate::ui::animated_disclosure_icon(open, px(14.), theme.fg[1]))
        .children(icon.map(|icon| crate::ui::icon(icon, px(14.), theme.fg[1])))
        .child(crate::theme::single_line(title).flex_1())
        .when(!summary.is_empty(), |row| row.child(div().flex_shrink_0().whitespace_nowrap()
            .when(selector == "work-log", |value| value.font_family(crate::theme::font_mono()))
            .text_color(rgb(color)).child(SharedString::from(summary))))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            toggle(root);
            cx.notify();
        }))
        .on_key_down(cx.listener(move |root, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "enter" && !event.keystroke.modifiers.modified() {
                toggle(root);
                cx.stop_propagation();
                cx.notify();
            }
        }))
}

/// 発言の下に出す時刻と、ターンの使用量。
pub(super) struct MessageMeta {
    pub(super) label: String,
    pub(super) detail: Option<String>,
}

/// ユーザーの発言はターンの開始時刻、ターン最後の返答は完了時刻とトークン・費用を出す。
fn message_meta(
    session: &Session, turn: u32, item_index: usize, mine: bool, cx: &mut Context<crate::root::RootView>,
) -> Option<MessageMeta> {
    use hisyocode_core::usage::{format_tokens, format_usage_usd};
    let turn = session.turns.iter().find(|candidate| candidate.index == turn)?;
    let last_reply = !mine && turn.items.iter()
        .rposition(|item| matches!(item, TurnItem::AssistantMessage { .. })) == Some(item_index);
    if !mine && !last_reply {
        return None;
    }
    let at = if mine { turn.started_at } else { turn.completed_at };
    let mut parts = Vec::new();
    if let Some(at) = at {
        let day = hisyocode_core::sys::local_date(at);
        let clock = &hisyocode_core::sys::local_clock(at)[..5];
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        parts.push(if day == hisyocode_core::sys::local_date(now) {
            clock.to_owned()
        } else {
            format!("{}/{} {clock}", &day[5..7], &day[8..10])
        });
    }
    let mut detail = None;
    if last_reply {
        if let Some(usage) = turn.usage.as_ref().filter(|usage| usage.input != 0 || usage.output != 0) {
            parts.push(format!("入力 {}", format_tokens(usage.input)));
            parts.push(format!("出力 {}", format_tokens(usage.output)));
            let mut lines = vec![token_usage_text(usage)];
            if let Some(cost) = crate::usage_pricing::turn_cost(session, turn, cx) {
                parts.push(format_usage_usd(cost));
                lines.push(format!("費用 {}", format_usage_usd(cost)));
            }
            if let Some((start, end)) = turn.started_at.zip(turn.completed_at) {
                lines.push(format!("所要時間 {}", tool_view::elapsed_text(start, end)));
            }
            detail = Some(lines.join("\n"));
        }
    }
    (!parts.is_empty()).then(|| MessageMeta { label: parts.join(" · "), detail })
}

fn message_footer(
    message_text: Option<std::sync::Arc<str>>,
    cited: Option<std::sync::Arc<str>>,
    turn: u32,
    item_index: usize,
    editable: bool,
    interrupted: bool,
    meta: Option<MessageMeta>,
    theme: crate::theme::Theme,
    cx: &mut Context<crate::root::RootView>,
) -> gpui::Div {
    let group = format!("transcript-message-{turn}-{item_index}");
    let has_actions = editable || cited.is_some() || message_text.is_some();
    let spawn_id = SharedString::from(format!("new-thread-from-{turn}-{item_index}"));
    let button = |label, id: SharedString, glyph| crate::ui::reveal_on_hover(
        crate::ui::icon_button(id, glyph, label, crate::ui::ButtonVariant::Ghost, false, true, theme),
        group.clone(), theme,
    );
    let actions = div().flex().items_center().justify_end().gap(crate::theme::SP_1)
        .when(editable, |row| row.child(button("ここから編集", format!("edit-from-{turn}-{item_index}").into(), crate::ui::Icon::Pencil)
            .debug_selector(|| "transcript-edit-from".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.edit_from_turn(turn).err();
                cx.notify();
            }))))
        .when_some(cited.clone(), |row, cited| row.child(button("返信", format!("reply-{turn}-{item_index}").into(), crate::ui::Icon::Reply)
            .debug_selector(|| "transcript-reply".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.composer.set_reply(&hisyocode_core::scan::decode_message_entities(&cited));
                root.focus = crate::root::Focus::Composer;
                cx.notify();
            }))))
        .when_some(cited, |row, cited| row.child(button("引用", format!("cite-{turn}-{item_index}").into(), crate::ui::Icon::Quote)
            .debug_selector(|| "transcript-cite".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.composer.cite(&hisyocode_core::scan::decode_message_entities(&cited));
                root.focus = crate::root::Focus::Composer;
                cx.notify();
            }))))
        .when_some(message_text, |row, text| {
            let copied = text.clone();
            row.child(button("コピー", format!("copy-message-{turn}-{item_index}").into(), crate::ui::Icon::Copy)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                        hisyocode_core::scan::decode_message_entities(&copied).into_owned(),
                    ));
                    root.fill.note("コピーしました");
                    cx.notify();
                })))
                .child(button("サイドセッションに渡す", format!("side-from-{turn}-{item_index}").into(), crate::ui::Icon::MessageCircle)
                    .debug_selector(|| "transcript-pass-to-side".into())
                    .on_click({
                        let text = text.clone();
                        cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.pass_to_side_session(&text);
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })
                    }))
                .child(button("新しいスレッド", spawn_id, crate::ui::Icon::Plus)
                    .debug_selector(|| "transcript-new-thread".into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.new_thread_from_transcript(&text, cx).err();
                        cx.notify();
                    })))
        });
    div().flex().w_full().min_w(px(0.)).items_center().justify_end().gap_2()
        .when(has_actions, |row| row.h(crate::theme::CONTROL_SM_H))
        .when_some(meta, |row, meta| row.child(div().flex_shrink_0().invisible()
            .group_hover(group.clone(), |style| style.visible())
            .child(div().id(SharedString::from(format!("message-meta-{turn}-{item_index}")))
                .whitespace_nowrap()
                .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2]))
                .debug_selector(|| "transcript-message-meta".into())
                .when_some(meta.detail, |label, detail| label.tooltip(crate::theme::tooltip(detail)))
                .child(meta.label))))
        .when(interrupted, |row| row.child(div().text_size(crate::theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[2])).child("中断")
            .debug_selector(|| "transcript-message-interrupted".into())))
        .when(has_actions, |row| row.child(
            div()
                .child(crate::ui::surface_motion(
                    SharedString::from(group), actions,
                    crate::theme::MOTION_FAST, px(0.),
                )),
        ))
}

pub(super) fn mark_hit(block: gpui::Div, hit: bool, theme: crate::theme::Theme) -> gpui::Div {
    if hit {
        div()
            .debug_selector(|| "find-current-hit".into())
            .border_1()
            .border_color(rgb(theme.ring))
            .rounded(crate::theme::R_MD)
            .p(crate::theme::SP_1)
            .w_full()
            .min_w(px(0.))
            .child(block)
    } else {
        block
    }
}

pub(super) fn wrapped_line(text: String) -> gpui::Div {
    stacked_text(&text, crate::theme::Theme::current(), None)
}

fn highlight_line(
    line: &str,
    theme: crate::theme::Theme,
    find_query: Option<&str>,
) -> gpui::Div {
    div().w_full().min_w_0().whitespace_normal().child(
        gpui::StyledText::new(if line.is_empty() { " ".to_owned() } else { line.to_owned() })
            .with_highlights(text_highlights(line, theme, find_query)),
    )
}

pub(crate) fn prose_line(line: &str, theme: crate::theme::Theme, find_query: Option<&str>) -> gpui::Div {
    div().w_full().min_w_0().whitespace_normal()
        .child(crate::transcript::prose::Prose::new(line, text_highlights(line, theme, find_query)))
}

pub(crate) fn text_highlights(
    line: &str, theme: crate::theme::Theme, query: Option<&str>,
) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
    use hisyocode_core::search::{match_spans, Query};

    let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) else {
        return Vec::new();
    };
    let highlight = gpui::HighlightStyle {
        background_color: Some(crate::theme::Theme::tint(theme.warn).into()),
        ..Default::default()
    };
    match_spans(line, &Query::parse(query)).into_iter()
        .map(|(start, end)| (start..end, highlight)).collect()
}

pub(crate) fn stacked_text(text: &str, theme: crate::theme::Theme, find_query: Option<&str>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w(px(0.))
        .children(text.split('\n').map(|line| prose_line(line, theme, find_query)))
}

pub(super) fn code_block(
    id: String,
    lang: Option<String>,
    text: &str,
    theme: crate::theme::Theme,
    find_query: Option<&str>,
) -> gpui::Div {
    let mut block = div()
        .flex().flex_col().w_full().min_w_0()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.log))
        .text_size(crate::theme::TEXT_XS)
        .font_family(crate::theme::font_mono());
    if let Some(lang) = lang.filter(|name| !name.is_empty()) {
        block = block.child(div().px_3().pt_2().text_color(rgb(theme.fg[2])).child(lang));
    }
    block.child(div().w_full().min_w_0().debug_selector(|| "transcript-code".into()).child(
        crate::ui::HorizontalScroll::new(SharedString::from(id), theme).content(
            div().debug_selector(|| "transcript-code-text".into()).flex().flex_col().px_3().py_2()
                .children(text.split('\n').map(|line| {
                    highlight_line(line, theme, find_query).whitespace_nowrap().w_auto()
                })),
        ),
    ))
}

/// 会話の本文に出すか。計画は計画カード側だけに出す（本文と二重にしない）。
pub fn shows_in_detail(item: &TurnItem) -> bool {
    match item {
        TurnItem::Reasoning { text } => !text.trim().is_empty(),
        TurnItem::OutputImages { tool, .. } => !tool,
        TurnItem::Plan { .. } | TurnItem::Subagent { .. } | TurnItem::ProviderSubagent(_)
        | TurnItem::Attachment { .. } | TurnItem::HookContext(_) => false,
        TurnItem::Hook(run) => run.continuation().is_some(),
        _ => true,
    }
}

pub fn item_text(item: &TurnItem) -> Option<String> {

    match item {
        TurnItem::UserMessage { text }
        | TurnItem::AssistantMessage { text }
        | TurnItem::Notice { text }
        | TurnItem::Reasoning { text } => Some(text.clone()),
        TurnItem::Command {
            command,
            exit_code,
            output,
            end,
            ..
        } => Some(command_text(command, *exit_code, output, *end)),
        TurnItem::FileChange {
            path,
            additions,
            deletions,
        } => Some(file_change_text(path, *additions, *deletions)),
        TurnItem::Plan { steps } => Some(plan_text(steps)),
        TurnItem::Error { class, message } => Some(error_text(class, message)),
        TurnItem::ApprovalReview(review) => Some(format!("{}\n{}", review.action_text(), review.reason.as_deref().unwrap_or(""))),
        TurnItem::McpCall { server, tool } => Some(format!("{server} / {tool}")),
        TurnItem::OtherTool { name } => Some(name.clone()),
        TurnItem::Subagent { .. } | TurnItem::ProviderSubagent(_) | TurnItem::Attachment { .. }
        | TurnItem::HookContext(_) | TurnItem::OutputImages { .. } | TurnItem::OutputPreviews { .. } => None,
        TurnItem::Hook(run) => run.continuation().map(|reason| {
            if reason.is_empty() {
                "Stop フックの指示で続けました".to_owned()
            } else {
                format!("Stop フックの指示で続けました\n{reason}")
            }
        }),
    }
}

fn command_text(command: &str, exit_code: Option<i32>, output: &Option<String>, end: hisyocode_core::session::CommandEnd) -> String {
    let status = hisyocode_core::session::tool_view::command_status(exit_code, end);
    hisyocode_core::session::tool_view::full_text(command, &status, output)
}

pub(crate) fn file_change_text(path: &Path, additions: Option<u32>, deletions: Option<u32>) -> String {
    let mut text = path.display().to_string();
    if let Some(additions) = additions {
        text.push_str(&format!(" +{additions}"));
    }
    if let Some(deletions) = deletions {
        text.push_str(&format!(" -{deletions}"));
    }
    text
}

pub(crate) fn display_math(text: &str, theme: crate::theme::Theme) -> gpui::Div {
    if text.is_empty() {
        return div();
    }
    div()
        .flex()
        .justify_center()
        .w_full()
        .child(math_view(&hisyocode_core::text::math::parse_tex(text), theme))
}

fn math_view(expr: &hisyocode_core::text::math::MathExpr, theme: crate::theme::Theme) -> gpui::Div {
    math_nodes(expr, theme)
        .font_family(crate::theme::font_mono())
        .text_color(rgb(theme.fg[0]))
}

fn math_nodes(expr: &hisyocode_core::text::math::MathExpr, theme: crate::theme::Theme) -> gpui::Div {
    use hisyocode_core::text::math::MathExpr;
    let color = rgb(theme.fg[0]);
    let leaf = |s: &str, italic: bool| {
        let mut el = div().text_color(color).child(SharedString::from(s.to_string()));
        if italic {
            el = el.italic();
        }
        el
    };
    match expr {
        MathExpr::Row(items) => {
            let mut children = Vec::new();
            for (i, item) in items.iter().enumerate() {
                if i > 0
                    && matches!(items[i - 1], MathExpr::Function(_))
                    && matches!(
                        item,
                        MathExpr::Ident(_)
                            | MathExpr::Number(_)
                            | MathExpr::Frac { .. }
                            | MathExpr::Sqrt { .. }
                            | MathExpr::SubSup { .. }
                    )
                {
                    children.push(leaf(" ", false));
                }
                children.push(math_nodes(item, theme));
            }
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .children(children)
        }
        MathExpr::Ident(s) => leaf(s, true),
        MathExpr::Number(s)
        | MathExpr::Operator(s)
        | MathExpr::Function(s)
        | MathExpr::Roman(s)
        | MathExpr::Space(s) => leaf(s, false),
        MathExpr::SubSup { base, sub, sup } => {
            let mut row = div().flex();
            row = match (sub.is_some(), sup.is_some()) {
                (true, false) => row.items_end(),
                (false, true) => row.items_start(),
                _ => row.items_center(),
            };
            row = row.child(math_nodes(base, theme));
            if sub.is_some() || sup.is_some() {
                let mut scripts = div().flex().flex_col();
                if let Some(sup) = sup {
                    scripts = scripts.child(
                        math_nodes(sup, theme).text_size(crate::theme::TEXT_MICRO),
                    );
                }
                if let Some(sub) = sub {
                    scripts = scripts.child(
                        math_nodes(sub, theme).text_size(crate::theme::TEXT_MICRO),
                    );
                }
                row = row.child(scripts);
            }
            row
        }
        MathExpr::Frac { num, den } => div()
            .flex()
            .flex_col()
            .items_center()
            .child(
                math_nodes(num, theme)
                    .border_b_1()
                    .border_color(rgb(theme.fg[0])),
            )
            .child(math_nodes(den, theme)),
        MathExpr::Sqrt { index, body } => {
            let mut row = div().flex().items_center();
            if let Some(index) = index {
                row = row.child(math_nodes(index, theme).text_size(crate::theme::TEXT_MICRO));
            }
            row.child(SharedString::from("√")).child(
                math_nodes(body, theme)
                    .border_t_1()
                    .border_color(rgb(theme.fg[0])),
            )
        }
    }
}

pub(crate) fn markdown_visible_text(text: &str) -> String {
    use hisyocode_core::text::markdown::Block;
    let mut out = String::new();
    for block in hisyocode_core::text::markdown::parse(text) {
        if !out.is_empty() {
            out.push('\n');
        }
        match block {
            Block::Heading { text, .. } | Block::Paragraph(text) => {
                out.push_str(&hisyocode_core::text::markdown::plain_with_math(&text));
            }
            Block::List(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push('・');
                    out.push_str(&hisyocode_core::text::markdown::plain_with_math(item));
                }
            }
            Block::OrderedList(items) => {
                for (i, (number, item)) in items.into_iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str(&number);
                    out.push(' ');
                    out.push_str(&hisyocode_core::text::markdown::plain_with_math(&item));
                }
            }
            Block::Code { text, .. } => out.push_str(&text),
            Block::Math { text, .. } => out.push_str(&hisyocode_core::text::math::plain(&text)),
        }
    }
    out
}

fn plan_text(steps: &[PlanStep]) -> String {
    hisyocode_core::session::plan_card::format(steps)
}

fn error_text(class: &ErrorClass, message: &str) -> String {
    let label = error_class_label(class);
    if message.is_empty() {
        label.to_string()
    } else if label.is_empty() {
        message.to_string()
    } else {
        format!("{label} {message}")
    }
}

fn error_class_label(class: &ErrorClass) -> &'static str {
    match class {
        ErrorClass::UsageLimit => "usage_limit",
        ErrorClass::Provider => "",
        ErrorClass::Transport => "transport",
        ErrorClass::Permission => "permission",
        ErrorClass::Unknown => "unknown",
    }
}
