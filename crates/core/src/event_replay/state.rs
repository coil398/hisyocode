use super::*;

#[derive(Clone, Copy)]
pub(super) struct PendingHook {
    pub(super) turn: usize,
    pub(super) slot: usize,
    pub(super) started_at: Option<Timestamp>,
}

#[derive(Clone)]
pub(super) struct ReplayState {
    pub(super) session: Session,
    pub(super) native: Option<String>,
    pub(super) native_from_event: bool,
    pub(super) native_seed_used: bool,
    pub(super) title_from_event: bool,
    pub(super) prompt_title: Option<String>,
    pub(super) model_from_event: bool,
    pub(super) pending: BTreeMap<String, ApprovalRequest>,
    pub(super) approval_items: BTreeMap<String, String>,
    pub(super) turn_index: BTreeMap<String, usize>,
    pub(super) items: BTreeMap<String, (usize, usize)>,
    pub(super) hook_runs: BTreeMap<String, std::collections::VecDeque<PendingHook>>,
    pub(super) hook_preamble: Option<(String, usize)>,
    pub(super) cache_compacting: bool,
    pub(super) stream_prefixes: BTreeMap<(usize, usize), Vec<usize>>,
    pub(super) last_started: Option<String>,
    pub(super) process_started_seq: Option<u64>,
    pub(super) revert_index: BTreeMap<String, usize>,
    pub(super) legacy_claude_turn: Option<usize>,
    pub(super) subagent_items: BTreeMap<String, (usize, usize)>,
    pub(super) pending_details: Vec<(TurnItem, Option<Record>, Timestamp)>,
    pub(super) pending_attachments: Vec<(TurnItem, Option<Record>, Timestamp)>,
    pub(super) fatal_status: Option<(usize, TurnStatus)>,
    pub(super) reconnecting: bool,
    pub(super) index: usize,
}

impl ReplayState {
    pub(super) fn new(thread_id: &str, meta: Option<&ThreadMeta>) -> Self {
        Self {
            session: Session {
                id: SessionId(thread_id.to_owned()),
                agent: meta.map(|m| agent_kind(&m.agent)).unwrap_or(AgentKind::Other("unknown".into())),
                title: meta.and_then(|m| m.title.clone()),
                title_from_provider: false,
                cwd: meta.and_then(|m| m.cwd.as_ref().map(PathBuf::from)),
                location: meta.and_then(|m| m.location.clone()).or_else(|| {
                    let (distro, _) = location::unc_linux(meta?.cwd.as_deref()?)?;
                    Some(Location::Wsl { distro })
                }),
                git: None,
                parent: meta.and_then(|m| m.parent.clone()).map(SessionId),
                model: ModelSelection {
                    model: meta.and_then(|m| m.model.clone()),
                    effort: None,
                    service_tier: None,
                    provider: None,
                },
                turns: Vec::new(),
                pending_approvals: Vec::new(),
                usage: TokenUsage::default(),
                context: None,
                goal: None,
                context_updated_at: None,
                compacting_since: None,
                started_at: None,
                updated_at: None,
            },
            native: meta.and_then(|m| m.native_session_id.clone()),
            native_from_event: false,
            native_seed_used: false,
            title_from_event: false,
            prompt_title: None,
            model_from_event: false,
            pending: BTreeMap::new(),
            approval_items: BTreeMap::new(),
            turn_index: BTreeMap::new(),
            items: BTreeMap::new(),
            hook_runs: BTreeMap::new(),
            hook_preamble: None,
            cache_compacting: false,
            stream_prefixes: BTreeMap::new(),
            last_started: None,
            process_started_seq: None,
            revert_index: BTreeMap::new(),
            legacy_claude_turn: None,
            subagent_items: BTreeMap::new(),
            pending_details: Vec::new(),
            pending_attachments: Vec::new(),
            fatal_status: None,
            reconnecting: false,
            index: 0,
        }
    }

    pub(super) fn into_session(mut self) -> Session {
        self.session.title_from_provider = self.provider_named();
        if let Some(native) = self.native {
            self.session.id.0 = native;
        }
        self.session.pending_approvals = self.pending.into_values().collect();
        self.session
    }

    pub(super) fn rebase_meta(&mut self, seed: Self) {
        self.session.agent = seed.session.agent;
        self.session.cwd = seed.session.cwd;
        self.session.location = seed.session.location;
        self.session.parent = seed.session.parent;
        if !self.native_from_event {
            self.native = seed.native;
        }
        if !self.title_from_event {
            self.session.title = seed.session.title.or_else(|| self.prompt_title.clone());
        }
        if !self.model_from_event {
            self.session.model.model = seed.session.model.model;
        }
    }

    /// 集計は会話の本文を使わない。Codex では本文がターンの区切りや使用量に影響しないので捨てられる。
    /// 終わっていない Hook は完了時に元の項目を書き換えるので、そのターンだけ残す。
    pub(super) fn forget_items(&mut self) {
        let open: std::collections::BTreeSet<usize> = self.hook_runs.values().flatten().map(|run| run.turn).collect();
        for (pos, turn) in self.session.turns.iter_mut().enumerate() {
            if turn.items.is_empty() || open.contains(&pos) {
                continue;
            }
            turn.items = Vec::new();
            turn.item_times.clear();
            turn.user_message_sends.clear();
            turn.user_message_texts.clear();
            turn.tool_updates.clear();
            turn.event_ids = TurnEventIds { turn: turn.event_ids.turn, ..Default::default() };
        }
        self.items.retain(|_, (pos, _)| open.contains(pos));
        self.stream_prefixes.retain(|(pos, _), _| open.contains(pos));
        self.subagent_items.retain(|_, (pos, _)| open.contains(pos));
    }

    fn provider_named(&self) -> bool {
        self.title_from_event && (self.session.title_from_provider || self.session.title != self.prompt_title)
    }

    pub(super) fn header(&self) -> Session {
        let session = &self.session;
        Session {
            id: self.native.as_ref().map_or_else(|| session.id.clone(), |id| SessionId(id.clone())),
            agent: session.agent.clone(),
            title: session.title.clone(),
            title_from_provider: self.provider_named(),
            cwd: session.cwd.clone(),
            location: session.location.clone(),
            git: session.git.clone(),
            parent: session.parent.clone(),
            model: session.model.clone(),
            turns: Vec::new(),
            pending_approvals: self.pending.values().cloned().collect(),
            usage: session.usage.clone(),
            context: session.context.clone(),
            goal: session.goal.clone(),
            context_updated_at: session.context_updated_at,
            compacting_since: session.compacting_since,
            started_at: session.started_at,
            updated_at: session.updated_at,
        }
    }

    fn hook_target(&self, turn_id: &str, event: &str) -> Option<usize> {
        let claude = self.session.agent == AgentKind::Claude;
        self.turn_index.get(turn_id).copied().or_else(|| {
            self.hook_preamble.as_ref().filter(|(id, _)| !claude || id == turn_id).map(|(_, pos)| *pos)
        })
            .or_else(|| {
                if claude && !turn_id.is_empty() {
                    return None;
                }
                let pos = self.session.turns.len().checked_sub(1)?;
                match event {
                    "SessionStart" | "Setup" => None,
                    "UserPromptSubmit" if !turn_id.is_empty() || !self.session.turns[pos].status.is_active() => None,
                    _ => Some(pos),
                }
            })
    }

    pub(super) fn content_target(&self, event: &AgentEvent) -> [Option<usize>; 2] {
        let last = || self.session.turns.len().checked_sub(1);
        let pos = match event {
            AgentEvent::Item { turn_id, item_id, phase, kind: ItemKind::Hook { event, .. }, .. } => {
                let running = (*phase != ItemPhase::Started)
                    .then(|| self.hook_runs.get(item_id)?.front().map(|run| run.turn))
                    .flatten();
                running.or_else(|| self.hook_target(turn_id, event))
            }
            AgentEvent::Item { turn_id, kind: ItemKind::HookContext { event }, .. } =>
                self.hook_target(turn_id, event),
            AgentEvent::AutoCompactionStarted { .. } | AgentEvent::AutoCompacted { .. } | AgentEvent::QuestionsAnswered { .. } | AgentEvent::CacheCompactionStarted => last(),
            AgentEvent::Item { turn_id, .. } | AgentEvent::Delta { turn_id, .. }
            | AgentEvent::ApprovalReview { turn_id, .. } | AgentEvent::OutputImages { turn_id, .. }
            | AgentEvent::OutputPreviews { turn_id, .. } => {
                let id = output_turn_id(turn_id, self.native.as_deref(), self.last_started.as_deref());
                self.turn_index.get(id).copied().or_else(|| {
                    unmapped_output_turn(&self.session.turns, self.hook_preamble.as_ref(), id,
                        self.session.agent == AgentKind::Claude)
                })
            }
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Failed { .. } } => {
                self.legacy_claude_turn.or_else(|| self.turn_index.get(turn_id).copied())
            }
            AgentEvent::Subagent { id, started, .. } => {
                self.subagent_items.get(id).map(|&(pos, _)| pos).filter(|&pos| pos < self.session.turns.len())
                    .or_else(|| if *started { last() } else { None })
            }
            AgentEvent::Approval { .. } | AgentEvent::GuardianWarning { .. }
            | AgentEvent::Error { .. } | AgentEvent::Attachment { .. } => last(),
            AgentEvent::ApprovalResolved { approval_id, decision } => {
                let command = if matches!(decision, Some(ApprovalDecision::Decline)) {
                    self.approval_items.get(approval_id).and_then(|id| self.items.get(id)).map(|&(pos, _)| pos)
                } else {
                    None
                };
                return [last(), command];
            }
            _ => None,
        };
        [pos, None]
    }

    pub(super) fn apply(&mut self, ev: &ThreadEvent, mut usage_stamps: Option<&mut Vec<Option<UsageStamp>>>,
        journal: Option<(Record, &mut BodyIndex)>,
    ) {
        let (source, mut body_index) = journal.map_or((None, None), |(source, body)| (Some(source), Some(body)));
        macro_rules! record {
            ($pos:expr, $change:expr) => {
                if let (Some(source), Some(journal)) = (source, body_index.as_deref_mut()) {
                    journal.record($pos, source, $change);
                }
            };
        }
        let index = self.index;
        self.index += 1;
        let hook_target = match &ev.event {
            AgentEvent::Item { turn_id, kind: ItemKind::Hook { event, .. } | ItemKind::HookContext { event }, .. } =>
                self.hook_target(turn_id, event),
            _ => None,
        };
        let Self {
            session, native, pending, approval_items, turn_index, items, stream_prefixes,
            last_started, process_started_seq, revert_index, legacy_claude_turn, subagent_items, pending_details,
            pending_attachments, fatal_status, reconnecting, native_from_event, native_seed_used,
            title_from_event, prompt_title, model_from_event, hook_runs, hook_preamble, cache_compacting, ..
        } = self;
        let Session {
            agent, cwd: session_cwd, title, title_from_provider, model: ModelSelection { model, .. }, started_at, updated_at, context,
            context_updated_at, compacting_since, turns, usage: total_usage, goal, ..
        } = session;
        let is_claude = *agent == AgentKind::Claude;
        started_at.get_or_insert(ev.at_ms);

        let prev_turns = turns.len();
        *updated_at = Some(ev.at_ms);
        if *reconnecting && matches!(ev.event,
            AgentEvent::Started { .. } | AgentEvent::TurnStarted { .. } | AgentEvent::TurnCompleted { .. }
            | AgentEvent::Item { .. } | AgentEvent::Delta { .. } | AgentEvent::Error { .. }
            | AgentEvent::Exited { .. } | AgentEvent::Status { status: crate::agent::RunStatus::Idle }
        ) {
            *reconnecting = false;
        }
        if let Some((pos, status)) = fatal_status.take() {
            if matches!(ev.event, AgentEvent::Exited { .. }) {
                turns[pos].status = status;
            }
        }
        match &ev.event {
            AgentEvent::GoalUpdated { goal: updated } => *goal = Some(updated.clone()),
            AgentEvent::GoalCleared => *goal = None,
            AgentEvent::Started {
                native_session_id,
                model: ev_model,
            } => {
                // 再開したプロセスに、以前の承認やターン内 ID を引き継がない。
                *process_started_seq = Some(ev.seq);
                *compacting_since = None;
                pending.clear();
                approval_items.clear();
                close_open_turns(turns, None);
                turn_index.clear();
                items.retain(|id, _| is_claude && claude_provider_item(id));
                stream_prefixes.clear();
                *last_started = None;
                *legacy_claude_turn = None;
                if !native_session_id.is_empty() {
                    if *native_from_event && native.as_deref() != Some(native_session_id.as_str()) {
                        *goal = None;
                    }
                    *native = Some(native_session_id.clone());
                    *native_from_event = true;
                }
                if !ev_model.is_empty() {
                    *model = Some(ev_model.clone());
                    *model_from_event = true;
                }
            }
            AgentEvent::Title { title: next } => {
                let suitable = if *agent == AgentKind::OpenCode {
                    crate::providers::provider_titles::opencode_title(next)
                } else {
                    crate::providers::provider_titles::usable(next)
                };
                if let Some(next) = suitable {
                    *title = Some(next.to_owned());
                    *title_from_event = true;
                    *title_from_provider = prompt_title.is_some();
                }
            }
            AgentEvent::TurnStarted { turn_id } => {
                if is_claude && turn_index.contains_key(turn_id) {
                    return;
                }
                *last_started = Some(turn_id.clone());
                // A provider can report startup hooks before it announces the turn.
                let pos = hook_preamble.take()
                    .filter(|(id, pos)| !is_claude || (id.is_empty() || id == turn_id) && *pos + 1 == turns.len())
                    .map_or(turns.len(), |(_, pos)| pos);
                if is_claude {
                    close_open_turns(&mut turns[..pos], None);
                    *legacy_claude_turn = None;
                    if let Some(native) = native.as_deref() {
                        turn_index.remove(native);
                    }
                }
                turn_index.insert(turn_id.clone(), pos);
                revert_index.insert(turn_id.clone(), pos);
                if pos < turns.len() {
                    turns[pos].status = TurnStatus::Running;
                } else {
                    turns.push(new_turn(pos, ev, TurnStatus::Running));
                }
            }
            AgentEvent::TurnCompleted { turn_id, outcome } => {
                *cache_compacting = false;
                *compacting_since = None;
                pending.clear();
                let pos = if let Some(pos) = legacy_claude_turn.take() {
                    // Old Claude logs use the session ID for output and the result UUID for completion.
                    *native_seed_used |= !*native_from_event;
                    if let Some(native) = native.as_deref() {
                        turn_index.remove(native);
                    }
                    items.retain(|id, _| claude_provider_item(id));
                    pos
                } else { *turn_index.entry(turn_id.clone()).or_insert_with(|| {
                    turns.push(new_turn(turns.len(), ev, TurnStatus::Running));
                    turns.len() - 1
                }) };
                revert_index.insert(turn_id.clone(), pos);
                if is_claude {
                    *last_started = None;
                }
                let turn = &mut turns[pos];
                turn.completed_at = Some(ev.at_ms);
                turn.status = match outcome {
                    TurnOutcome::Completed => TurnStatus::Completed,
                    TurnOutcome::Interrupted => TurnStatus::Interrupted,
                    TurnOutcome::Failed { message } => {
                        let class = crate::scan::classify_error(message);
                        if !turn.items.iter().any(|item| matches!(item, TurnItem::Error { message: previous, .. } if previous == message)) {
                            push_event_item(turn, ev, pushed_item(ev).unwrap());
                            record!(pos, Change::Push);
                        }
                        TurnStatus::Failed(class)
                    }
                };
            }
            AgentEvent::TurnReverted { before_turn_id, native_session_id } => {
                if let Some(id) = native_session_id {
                    *native = Some(id.clone());
                    *native_from_event = true;
                }
                if let Some(&pos) = revert_index.get(before_turn_id.as_str()) {
                    for turn in &turns[pos..] {
                        replace_usage(total_usage, turn.usage.as_ref(), None);
                    }
                    turns.truncate(pos);
                    *hook_preamble = hook_preamble.take().filter(|(_, index)| *index < pos);
                    if let Some(stamps) = &mut usage_stamps {
                        stamps.truncate(pos);
                    }
                    revert_index.retain(|_, index| *index < pos);
                    turn_index.retain(|_, index| *index < pos);
                    items.retain(|_, (index, _)| *index < pos);
                    hook_runs.retain(|_, runs| {
                        runs.retain(|run| run.turn < pos);
                        !runs.is_empty()
                    });
                    stream_prefixes.retain(|(index, _), _| *index < pos);
                    pending.clear();
                    pending_attachments.clear();
                    approval_items.clear();
                    *legacy_claude_turn = None;
                    *last_started = None;
                    *context = None;
                    *context_updated_at = None;
                }
            }
            AgentEvent::Item {
                turn_id, item_id, phase, kind: ItemKind::Hook { .. }, ..
            } => {
                let previous = hook_runs.get_mut(item_id).and_then(|runs| match phase {
                    ItemPhase::Started => None,
                    ItemPhase::Updated => runs.front().copied(),
                    ItemPhase::Completed => runs.pop_front(),
                });
                if let Some(PendingHook { turn, slot, started_at }) = previous {
                    update_hook(&mut turns[turn].items[slot], ev, started_at);
                    turns[turn].record_item_time(slot, ev.at_ms);
                    record!(turn, Change::Hook { slot, started_at });
                } else {
                    let pos = hook_target.unwrap_or_else(|| {
                        let pos = turns.len();
                        turns.push(new_turn(pos, ev, TurnStatus::Completed));
                        *hook_preamble = Some((turn_id.clone(), pos));
                        pos
                    });
                    // The normal pending-attachment splice runs after this item.
                    let slot = turns[pos].items.len() + if turns.len() > prev_turns {
                        pending_attachments.len()
                    } else { 0 };
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                    if *phase != ItemPhase::Completed {
                        hook_runs.entry(item_id.clone()).or_default().push_back(PendingHook {
                            turn: pos,
                            slot,
                            started_at: (*phase == ItemPhase::Started).then_some(ev.at_ms),
                        });
                    }
                }
                if hook_runs.get(item_id).is_some_and(|runs| runs.is_empty()) {
                    hook_runs.remove(item_id);
                }
            }
            AgentEvent::Item { turn_id, kind: ItemKind::HookContext { .. }, .. } => {
                let pos = hook_target.unwrap_or_else(|| {
                    let pos = turns.len();
                    turns.push(new_turn(pos, ev, TurnStatus::Completed));
                    *hook_preamble = Some((turn_id.clone(), pos));
                    pos
                });
                let item = pushed_item(ev).unwrap();
                if !turns[pos].items.contains(&item) {
                    push_event_item(&mut turns[pos], ev, item);
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::Item { kind: ItemKind::Other { name }, .. } if name == "hookPrompt" => {}
            AgentEvent::Item {
                turn_id,
                item_id,
                phase,
                kind,
                text,
                exit_code,
                outcome,
            } => {
                if *cache_compacting && (matches!(kind, ItemKind::UserMessage) && text == "/compact"
                    || matches!(kind, ItemKind::Other { name } if name == "contextCompaction"))
                {
                    return;
                }
                *native_seed_used |= !*native_from_event && last_started.is_some();
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let key = if matches!(kind, ItemKind::Reasoning) {
                    reasoning_item_key(item_id)
                } else {
                    Cow::Borrowed(item_id.as_str())
                };
                if is_claude && replayed_claude_item(items, turns, turn_index, &key, turn_id) {
                    return;
                }
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                if prompt_title.is_none() && matches!(kind, ItemKind::UserMessage)
                    && crate::scan::injected_user_turn(text).is_none()
                {
                    *prompt_title = crate::session::titles::from_prompt(text);
                    if title.is_none() {
                        title.clone_from(prompt_title);
                    }
                }
                if is_claude {
                    let pending = match kind {
                        ItemKind::AgentMessage => Some("legacy-claude-text"),
                        ItemKind::Reasoning => Some("legacy-claude-thought"),
                        _ => None,
                    };
                    if let Some(slot) = pending.and_then(|id| items.remove(id)).filter(|(turn, _)| *turn == pos) {
                        items.insert(key.to_string(), slot);
                    }
                }
                for (part, text) in item_parts(kind, text).enumerate() {
                    let indexed;
                    let key = if part == 0 {
                        key.as_ref()
                    } else {
                        indexed = format!("{item_id}/file/{part}");
                        &indexed
                    };
                    let turn = &mut turns[pos];
                    if items.get(key).is_some_and(|(item_turn, slot)| {
                        *item_turn == pos
                            && turn.items.get(*slot).is_some_and(|entry| if is_claude_note(item_id) {
                                // An empty block after a note starts the next note of the same message.
                                text.trim().is_empty() && matches!(entry, TurnItem::AssistantMessage { .. })
                            } else {
                                conflicts_with_text_kind(kind, entry)
                            })
                    }) {
                        items.remove(key);
                    }
                    let previous = items.get(key).filter(|(turn, _)| *turn == pos);
                    let prefix = previous
                        .filter(|_| matches!(kind, ItemKind::Reasoning | ItemKind::AgentMessage | ItemKind::UserMessage))
                        .and_then(|slot| stream_prefixes.get(slot))
                        .map(Vec::as_slice);
                    let text = strip_stream_prefix(turn, text, prefix);
                    let slot = item_slot(turn, items, key, pos);
                    apply_item_content(turn, slot, shown_kind(kind, item_id, text), text, (*phase, *exit_code, *outcome), (index, ev.at_ms));
                    record_work_item_id(turn, slot, ev.seq, part);
                    if matches!(kind, ItemKind::UserMessage) {
                        if let Some(id) = key.strip_prefix(crate::agent::SEND_ITEM_PREFIX) {
                            turn.user_message_sends.insert(slot, id.to_owned());
                        }
                    }
                    if source.is_some() {
                        record!(pos, Change::Item { slot, part, prefix: prefix.map(Box::from) });
                    }
                    if part == 0
                        && is_claude
                        && *phase == ItemPhase::Completed
                        && matches!(kind, ItemKind::Other { name } if name == "tool_result")
                        && outcome.is_none()
                        && exit_code.is_none_or(|code| code == 0)
                    {
                        let completed = turn.items.get(slot).and_then(|item| match item {
                            TurnItem::Command { command, context, end, .. }
                                if matches!(end, CommandEnd::Finished | CommandEnd::Succeeded) =>
                            {
                                Some((command.clone(), context.cwd.clone()))
                            }
                            _ => None,
                        });
                        let Some((command, command_cwd)) = completed else {
                            continue;
                        };
                        let images = crate::subagents::external::output_images(
                            &command,
                            command_cwd.as_deref().or(session_cwd.as_deref()),
                            &crate::sys::home_dir(),
                        );
                        let key = format!("open-images:{item_id}");
                        let duplicate = items.get(&key)
                            .filter(|(owner, _)| *owner == pos)
                            .and_then(|(_, image_slot)| turn.items.get(*image_slot))
                            .is_some_and(|item| matches!(item,
                                TurnItem::OutputImages { images: prior, tool: true } if prior == &images
                            ));
                        if !images.is_empty() && !duplicate {
                            items.insert(key, (pos, turn.items.len()));
                            push_event_item(turn, ev, TurnItem::OutputImages { images: images.clone(), tool: true });
                            record!(pos, Change::OpenImages(images.into_boxed_slice()));
                        }
                    }
                }
            }
            AgentEvent::OutputPreviews { turn_id, item_id, previews } => {
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                let key = format!("preview:{item_id}");
                let turn = &mut turns[pos];
                let previews: Vec<_> = previews.iter().take(crate::session::conversation_preview::MAX_PREVIEWS)
                    .filter(|preview| preview.valid()).cloned().collect();
                let duplicate = items.get(&key).filter(|&&(p, _)| p == pos)
                    .and_then(|&(_, slot)| turn.items.get(slot))
                    .is_some_and(|item| matches!(item, TurnItem::OutputPreviews { previews: prior } if *prior == previews));
                if !previews.is_empty() && !duplicate {
                    items.insert(key, (pos, turn.items.len()));
                    push_event_item(turn, ev, TurnItem::OutputPreviews { previews });
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::OutputImages { turn_id, item_id, images, tool } => {
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                let key = format!("image:{item_id}");
                let turn = &mut turns[pos];
                // Tool updates can repeat their current content. Message chunks append in stream order.
                let duplicate = *tool && items.get(&key).and_then(|&(p, slot)| (p == pos).then_some(slot))
                    .and_then(|slot| turn.items.get(slot))
                    .is_some_and(|item| matches!(item, TurnItem::OutputImages { images: prior, .. } if prior == images));
                if !duplicate {
                    if *tool {
                        items.insert(key, (pos, turn.items.len()));
                    }
                    push_event_item(turn, ev, TurnItem::OutputImages { images: images.clone(), tool: *tool });
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::Subagent { id, started, .. } => {
                let previous = subagent_items.get(id).copied();
                let updated = previous.is_some_and(|(pos, slot)| {
                    turns.get_mut(pos).is_some_and(|turn| {
                        let updated = turn.items.get_mut(slot).is_some_and(|item| update_subagent(item, ev));
                        if updated { turn.record_item_time(slot, ev.at_ms); }
                        updated
                    })
                });
                if updated {
                    let (pos, slot) = previous.unwrap();
                    record!(pos, Change::Subagent(slot));
                } else if *started {
                    let item = pushed_item(ev).unwrap();
                    if let Some(pos) = turns.len().checked_sub(1) {
                        subagent_items.insert(id.clone(), (pos, turns[pos].items.len()));
                        push_event_item(&mut turns[pos], ev, item);
                        record!(pos, Change::Push);
                    } else {
                        pending_details.push((item, source, ev.at_ms));
                    }
                }
            }
            AgentEvent::Attachment { .. } => {
                let item = pushed_item(ev).unwrap();
                if let Some(pos) = turns.len().checked_sub(1).filter(|&pos| turns[pos].status.is_active()) {
                    push_event_item(&mut turns[pos], ev, item);
                    record!(pos, Change::Push);
                } else {
                    pending_attachments.push((item, source, ev.at_ms));
                }
            }
            AgentEvent::Delta {
                turn_id,
                item_id,
                stream,
                text,
            } => {
                *native_seed_used |= !*native_from_event && last_started.is_some();
                let turn_id = output_turn_id(turn_id, native.as_deref(), last_started.as_deref());
                let item_id = if is_claude && item_id.len() == 36
                    && item_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                {
                    match stream {
                        DeltaStream::Message => "legacy-claude-text",
                        DeltaStream::UserMessage => item_id,
                        DeltaStream::Reasoning => "legacy-claude-thought",
                        // Old Claude JSON-input chunks repeated the tool arguments as output.
                        DeltaStream::CommandOutput => return,
                    }
                } else { item_id.as_str() };
                let key = if *stream == DeltaStream::Reasoning {
                    reasoning_item_key(item_id)
                } else {
                    Cow::Borrowed(item_id)
                };
                let key = key.as_ref();
                let stream = &shown_stream(*stream, item_id);
                if is_claude && replayed_claude_item(items, turns, turn_index, key, turn_id) {
                    return;
                }
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                if is_claude && last_started.is_none() {
                    *legacy_claude_turn = Some(pos);
                }
                let turn = &mut turns[pos];
                let previous = items.get(key).copied()
                    .filter(|&(owner, slot)| owner == pos && slot < turn.items.len());
                if let Some(slot) = previous {
                    if !is_claude_note(item_id) && !delta_matches_item(&turn.items[slot.1], *stream)
                        && !(*stream == DeltaStream::CommandOutput && crate::session::tool_view::is_tool(&turn.items[slot.1]))
                    {
                        items.remove(key);
                    } else if matches!(stream, DeltaStream::Message | DeltaStream::Reasoning | DeltaStream::UserMessage)
                        && turn.items[slot.1 + 1..].iter().any(|entry| separates_stream(agent, *stream, entry))
                    {
                        let mut prefix = stream_prefixes.remove(&slot).unwrap_or_default();
                        prefix.push(slot.1);
                        let next = (pos, turn.items.len());
                        stream_prefixes.insert(next, prefix);
                        items.remove(key);
                    }
                }
                let slot = item_slot(turn, items, key, pos);
                apply_delta_content(turn, slot, *stream, text, index, ev.at_ms);
                record_work_item_id(turn, slot, ev.seq, 0);
                record!(pos, Change::Delta(slot));
            }
            AgentEvent::ApprovalReview { turn_id, review } => {
                let pos = ensure_output_turn(turns, turn_index, hook_preamble, turn_id, ev, is_claude);
                let turn = &mut turns[pos];
                let slot = item_slot(turn, items, &format!("approval-review/{}", review.id), pos);
                if let Some(item) = turn.items.get(slot) {
                    if matches!(item, TurnItem::ApprovalReview(previous)
                        if previous.decision != crate::session::ApprovalReviewDecision::InProgress
                            && review.decision == crate::session::ApprovalReviewDecision::InProgress)
                    {
                        return;
                    }
                }
                apply_approval_review(turn, slot, review, ev.at_ms);
                record!(pos, Change::ApprovalReview(slot));
            }
            AgentEvent::GuardianWarning { .. } => {
                if let Some(pos) = turns.len().checked_sub(1) {
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                }
            }
            AgentEvent::Approval { request } => {
                pending.insert(request.id.clone(), map_approval(request, ev.at_ms));
                if let Some(item_id) = request.item_id.as_ref().filter(|id| !id.is_empty()) {
                    approval_items.insert(request.id.clone(), item_id.clone());
                }
                if let Some(pos) = turns.len().checked_sub(1) {
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                    if !matches!(turns[pos].status, TurnStatus::Completed | TurnStatus::Failed(_)) {
                        turns[pos].status = TurnStatus::WaitingApproval;
                    }
                }
            }
            AgentEvent::ApprovalResolved { approval_id, decision } => {
                pending.remove(approval_id);
                if matches!(decision, Some(ApprovalDecision::Decline)) {
                    if let Some(item_id) = approval_items.get(approval_id) {
                        if let Some((turn_pos, item_pos)) = items.get(item_id).copied() {
                            mark_command_rejected(&mut turns[turn_pos].items[item_pos]);
                            record!(turn_pos, Change::Reject(item_pos));
                        }
                    }
                }
                if let Some(pos) = turns.len().checked_sub(1) {
                    push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                    record!(pos, Change::Push);
                    if pending.is_empty() && matches!(turns[pos].status, TurnStatus::WaitingApproval) {
                        turns[pos].status = TurnStatus::Running;
                    }
                }
            }
            // A resume replays the previous snapshot before TurnStarted.
            AgentEvent::Usage { .. } if *agent == AgentKind::Codex && process_started_seq.is_some() && last_started.is_none() => {}
            AgentEvent::Usage { usage } if *agent == AgentKind::Codex && last_started.is_some() => {
                if let Some(turn) = turns.last_mut() {
                    let usage = usage.clone().codex_uncached();
                    // Rate limit notifications can repeat the same last request.
                    if turn.reported_usage.last().is_none_or(|last| last.usage != usage) {
                        total_usage.add(&usage);
                        turn.usage.get_or_insert_default().add(&usage);
                        turn.reported_usage.push(crate::session::ReportedUsage {
                            request: None, model: model.clone().unwrap_or_default(), usage,
                            cost_usd: None, service_tier: None,
                        });
                        if let Some(stamps) = &mut usage_stamps {
                            stamps.resize_with(turns.len(), || None);
                            let stamp = stamps[turns.len() - 1].get_or_insert_with(|| UsageStamp {
                                at_ms: ev.at_ms, model: model.clone(), event_index: index, requests: Vec::new(),
                            });
                            stamp.event_index = index;
                            stamp.requests.push((ev.at_ms, index));
                        }
                    }
                }
            }
            AgentEvent::ReportedUsage { records } if *agent == AgentKind::Codex => {
                // The paired report identifies the model for this request.
                if let (Some(last), [record]) = (turns.last_mut().and_then(|turn| turn.reported_usage.last_mut()), records.as_slice()) {
                    if last_started.is_some() && last.usage == record.usage.clone().codex_uncached() {
                        last.model.clone_from(&record.model);
                        last.service_tier.clone_from(&record.service_tier);
                        if let Some(Some(stamp)) = usage_stamps.as_mut().and_then(|stamps| stamps.last_mut()) {
                            stamp.event_index = index;
                        }
                    }
                }
            }
            AgentEvent::Usage { usage: next } => {
                // Legacy Codex logs without turn boundaries carry a single replaceable snapshot.
                let usage = if *agent == AgentKind::Codex { next.clone().codex_uncached() } else { next.clone() };
                if let Some(turn) = turns.last_mut() {
                    replace_usage(total_usage, turn.usage.as_ref(), Some(&usage));
                    turn.usage = Some(usage);
                    if let Some(stamps) = &mut usage_stamps {
                        stamps.resize_with(turns.len(), || None);
                        stamps[turns.len() - 1] = Some(UsageStamp { at_ms: ev.at_ms, model: model.clone(), event_index: index, requests: Vec::new() });
                    }
                }
            }
            AgentEvent::ReportedUsage { records } => {
                let pos = ensure_turn(turns, turn_index, "", ev);
                turns[pos].reported_usage = records.clone();
                if let Some(stamps) = &mut usage_stamps {
                    stamps.resize_with(turns.len(), || None);
                    stamps[pos] = Some(UsageStamp { at_ms: ev.at_ms, model: model.clone(), event_index: index, requests: Vec::new() });
                }
            }
            AgentEvent::ContextWindow { context: next } => {
                *context_updated_at = Some(ev.at_ms);
                *context = Some(next.clone());
            }
            AgentEvent::ContextCompacted { context: compacted } => {
                if context_updated_at.is_none_or(|at| at < ev.at_ms) {
                    *context_updated_at = Some(ev.at_ms);
                    *context = compacted.clone();
                }
            }
            // 送信前の圧縮は、そのターンが終わるまでを圧縮中とする。
            AgentEvent::Compacting { active } if !*cache_compacting => {
                *compacting_since = active.then_some(ev.at_ms);
            }
            AgentEvent::AutoCompactionStarted { .. } | AgentEvent::AutoCompacted { .. } | AgentEvent::QuestionsAnswered { .. } | AgentEvent::CacheCompactionStarted => {
                let kind = if matches!(ev.event, AgentEvent::CacheCompactionStarted) {
                    *cache_compacting = true;
                    *compacting_since = Some(ev.at_ms);
                    "cache-compact"
                } else if matches!(ev.event, AgentEvent::QuestionsAnswered { .. }) {
                    "questions-answered"
                } else {
                    "auto-compact"
                };
                let pos = turns.len().checked_sub(1).unwrap_or_else(|| {
                    let id = format!("{kind}-{}", ev.seq);
                    let pos = ensure_turn(turns, turn_index, &id, ev);
                    turns[pos].status = TurnStatus::Completed;
                    pos
                });
                push_event_item(&mut turns[pos], ev, pushed_item(ev).unwrap());
                record!(pos, Change::Push);
            }
            // Codex emits retry progress as nonfatal errors, including in saved event logs.
            AgentEvent::Error { message, fatal: false }
                if *agent == AgentKind::Codex && message.starts_with("Reconnecting... ") =>
            {
                *reconnecting = true;
            }
            AgentEvent::Error { message, fatal } => {
                let pos = turns.len().checked_sub(1);
                if let Some(turn) = turns.last_mut() {
                    let class = crate::scan::classify_error(message);
                    if !*cache_compacting || !turn.items.iter().any(|item|
                        matches!(item, TurnItem::Error { message: previous, .. } if previous == message)
                    ) {
                        push_event_item(turn, ev, pushed_item(ev).unwrap());
                        record!(pos.unwrap(), Change::Push);
                    }
                    if *fatal {
                        *fatal_status = pos.map(|pos| (pos, std::mem::replace(&mut turn.status, TurnStatus::Failed(class))));
                    }
                }
            }
            AgentEvent::Exited { .. } => {
                *cache_compacting = false;
                *compacting_since = None;
                *hook_preamble = None;
                for PendingHook { turn, slot, .. } in std::mem::take(hook_runs).into_values().flatten() {
                    update_hook(&mut turns[turn].items[slot], ev, None);
                    turns[turn].record_item_time(slot, ev.at_ms);
                    record!(turn, Change::Hook { slot, started_at: None });
                }
                pending.clear();
                close_open_turns(turns, Some(ev.at_ms));
            }
            AgentEvent::Status { status: crate::agent::RunStatus::Idle } => {
                *cache_compacting = false;
                *compacting_since = None;
            }
            _ => {}
        }
        if !pending_details.is_empty() {
            if let Some(turn) = turns.first_mut() {
                for (item, origin, at) in pending_details.drain(..) {
                    if let TurnItem::ProviderSubagent(report) = &item {
                        subagent_items.insert(report.id.clone(), (0, turn.items.len()));
                    }
                    let slot = turn.items.len();
                    turn.items.push(item);
                    turn.record_item_time(slot, at);
                    if let Some((source, journal)) = origin.zip(body_index.as_deref_mut()) {
                        journal.record(0, source, Change::Push);
                    }
                }
            }
        }
        if !pending_attachments.is_empty() && turns.len() > prev_turns {
            let pos = turns.len() - 1;
            turns[pos].event_ids.shift_work_items(pending_attachments.len());
            let count = pending_attachments.len();
            turns[pos].shift_item_times(0, count);
            let attachments: Vec<_> = pending_attachments.drain(..).enumerate().collect();
            for (slot, (_, _, at)) in &attachments { turns[pos].record_item_time(*slot, *at); }
            turns[pos].items.splice(0..0, attachments.into_iter().map(|(slot, (item, origin, _))| {
                if let Some((source, journal)) = origin.zip(body_index.as_deref_mut()) {
                    journal.record(pos, source, Change::PrependAttachment(slot));
                }
                item
            }));
        }
    }
}

fn replace_usage(total: &mut TokenUsage, before: Option<&TokenUsage>, after: Option<&TokenUsage>) {
    if let Some(before) = before {
        total.input -= before.input;
        total.cached_input -= before.cached_input;
        total.cache_write -= before.cache_write;
        total.output -= before.output;
        total.reasoning -= before.reasoning;
    }
    if let Some(after) = after {
        total.add(after);
    }
}

fn ensure_output_turn(
    turns: &mut Vec<Turn>, turn_index: &mut BTreeMap<String, usize>,
    hook_preamble: &mut Option<(String, usize)>, id: &str, event: &ThreadEvent, claude: bool,
) -> usize {
    if let Some(&pos) = turn_index.get(id) {
        return pos;
    }
    if let Some(pos) = unmapped_output_turn(turns, hook_preamble.as_ref(), id, claude) {
        if !id.is_empty() {
            // Notification turns have no TurnStarted, so their first output claims the preamble.
            *hook_preamble = None;
            turn_index.insert(id.to_owned(), pos);
            turns[pos].status = TurnStatus::Running;
        }
        return pos;
    }
    ensure_turn(turns, turn_index, id, event)
}

fn unmapped_output_turn(
    turns: &[Turn], hook_preamble: Option<&(String, usize)>, id: &str, claude: bool,
) -> Option<usize> {
    let last = turns.len().checked_sub(1)?;
    (id.is_empty() || claude && hook_preamble.is_some_and(|(hook_id, pos)| hook_id.is_empty() && *pos == last))
        .then_some(last)
}

fn ensure_turn(
    turns: &mut Vec<Turn>,
    turn_index: &mut BTreeMap<String, usize>,
    turn_id: &str,
    event: &ThreadEvent,
) -> usize {
    if let Some(pos) = turn_index.get(turn_id).copied() {
        return pos;
    }
    if turn_id.is_empty() {
        if let Some(pos) = turns.len().checked_sub(1) {
            return pos;
        }
    }
    let pos = turns.len();
    if !turn_id.is_empty() {
        turn_index.insert(turn_id.to_string(), pos);
    }
    turns.push(new_turn(pos, event, TurnStatus::Running));
    pos
}

pub(super) fn new_turn(index: usize, event: &ThreadEvent, status: TurnStatus) -> Turn {
    Turn {
        index: index as u32,
        status,
        started_at: Some(event.at_ms),
        completed_at: None,
        items: Vec::new(),
        usage: None,
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: TurnEventIds { turn: Some(event.seq), ..Default::default() },
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    }
}
