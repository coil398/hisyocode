use super::*;

pub(super) fn pump(inner: Arc<Mutex<Inner>>, thread_id: ThreadId, provider: ProviderId, rx: Receiver<AgentEvent>, _writer_lease: Option<Arc<super::super::session_lease::ThreadWriterLease>>) {
    loop {
        match rx.recv() {
            Ok(event) => {
                let exited = matches!(event, AgentEvent::Exited { .. });
                let images = match &event {
                    AgentEvent::Item { kind: super::super::ItemKind::UserMessage, text, .. } =>
                        take_sending_images(&inner, &thread_id, text),
                    _ => Vec::new(),
                };
                deliver(&inner, &thread_id, &provider, event);
                for path in images {
                    deliver(&inner, &thread_id, &provider, AgentEvent::Attachment { path });
                }
                if exited {
                    break;
                }
            }
            Err(_) => {
                let exited = lock_of(&inner)
                    .sessions
                    .iter()
                    .find(|session| &session.thread_id == &thread_id)
                    .map(|session| session.status.is_exited())
                    .unwrap_or(true);
                if !exited {
                    deliver(
                        &inner,
                        &thread_id,
                        &provider,
                        AgentEvent::Exited { code: None },
                    );
                }
                break;
            }
        }
    }
}

/// What a sent prompt and the message the provider reports for it have in common.
pub(super) fn sending_key(text: &str) -> String {
    super::super::bound(&super::super::shown_prompt_text(text), super::super::ITEM_TEXT_MAX_BYTES).trim().to_owned()
}

/// The images of the prompt with this text that are not in the log yet.
pub(super) fn take_sending_images(inner: &Mutex<Inner>, thread_id: &ThreadId, text: &str) -> Vec<PathBuf> {
    let key = sending_key(text);
    let mut guard = lock_of(inner);
    let Some(session) = guard.sessions.iter_mut().find(|session| &session.thread_id == thread_id) else { return Vec::new() };
    session.sending_images.iter().position(|(sent, _)| *sent == key)
        .map(|index| session.sending_images.remove(index).1).unwrap_or_default()
}

pub(super) fn deliver(inner: &Mutex<Inner>, thread_id: &ThreadId, provider: &ProviderId, event: AgentEvent) {
    deliver_at(inner, thread_id, provider, event, now_ms());
}

pub(super) fn deliver_at(inner: &Mutex<Inner>, thread_id: &ThreadId, provider: &ProviderId, event: AgentEvent, at_ms: Timestamp) {
    let Some((stamped, subscribers, journal_seq)) = accept(inner, thread_id, provider, event, at_ms) else {
        return;
    };
    for callback in subscribers {
        let _ = panic::catch_unwind(AssertUnwindSafe(|| callback(&stamped)));
    }
    if let Some(seq) = journal_seq {
        if let Some(journal) = &mut lock_of(inner).event_journal {
            journal.publish(seq);
        }
    }
}

pub(super) fn accept(
    inner: &Mutex<Inner>,
    thread_id: &ThreadId,
    provider: &ProviderId,
    mut event: AgentEvent,
    at_ms: Timestamp,
) -> Option<(ThreadEvent, Vec<EventSubscriber>, Option<u64>)> {
    if let AgentEvent::Item { kind: super::super::ItemKind::UserMessage, text, .. } = &mut event {
        let user_text = agent_projects::strip_prompt(text);
        if user_text.len() != text.len() {
            *text = user_text.to_owned();
        }
    }
    let mut guard = lock_of(inner);
    let rate = match &event {
        AgentEvent::RateLimits { snapshot } => Some(snapshot.clone()),
        _ => None,
    };
    let capture = guard.event_journal.is_some();
    let (stamped, account, limit) = {
        let session = guard
            .sessions
            .iter_mut()
            .find(|session| &session.thread_id == thread_id)?;
        if let AgentEvent::Title { title } = &event {
            if session.local_title.as_ref().is_some_and(|local| local != title) {
                return None;
            }
        }
        session.seq += 1;
        let stamped = ThreadEvent {
            thread_id: thread_id.clone(),
            seq: session.seq,
            at_ms,
            event: event.clone(),
        };
        apply(session, &event);
        if session.ring.len() >= EVENT_RING {
            session.ring.pop_front();
        }
        session.ring.push_back(stamped.clone());
        let account = rate.as_ref().and_then(|_| session.params.account_profile.clone());
        let limit = if capture { session.limit_event(&stamped) } else { None };
        (stamped, account, limit)
    };
    let journal_seq = guard.event_journal.as_mut().map(|journal| journal.push(&stamped, limit));
    if let Some(snapshot) = rate {
        let state = UsageState::Known { snapshot, at_ms };
        match guard.usage.iter_mut().find(|(id, profile, _)| id == provider && *profile == account) {
            Some((_, _, current)) => {
                if !matches!(current, UsageState::Known { at_ms: previous, .. } if *previous > at_ms)
                    && !(provider.as_str() == "codex" && state.older_codex_week_than(current)) {
                    *current = state;
                }
            }
            None => guard.usage.push((provider.clone(), account, state)),
        }
    }
    let subscribers = guard
        .subscribers
        .iter()
        .map(|(_, callback)| Arc::clone(callback))
        .collect();
    Some((stamped, subscribers, journal_seq))
}

pub(super) fn apply(session: &mut SessionRec, event: &AgentEvent) {
    match event {
        AgentEvent::AvailableCommands { commands } => {
            session.available_commands = Some(commands.clone());
        }
        AgentEvent::Started {
            native_session_id, ..
        } => {
            session.native_session_id = Some(native_session_id.clone());
            session.available_commands = None;
            session.pending.clear();
        }
        AgentEvent::Title { title } if !title.trim().is_empty() => {
            session.prompt_title = Some(title.clone());
        }
        AgentEvent::TurnReverted { native_session_id: Some(id), .. } => {
            session.native_session_id = Some(id.clone());
        }
        AgentEvent::Status { status } if !session.status.is_exited() => {
            session.status = SessionStatus::from_run(*status);
        }
        AgentEvent::TurnStarted { .. } | AgentEvent::CacheCompactionStarted if !session.status.is_exited() => {
            session.status = SessionStatus::Running;
        }
        AgentEvent::Approval { request } => {
            session.pending.insert(request.id.clone(), request.clone());
        }
        AgentEvent::ApprovalResolved { approval_id, .. } => {
            session.pending.remove(approval_id);
        }
        AgentEvent::TurnCompleted { outcome, .. } => {
            session.last_outcome = Some(outcome.clone());
            session.pending.clear();
            if !session.status.is_exited() {
                session.status = SessionStatus::Idle;
            }
        }
        AgentEvent::Exited { code } => {
            session.status = SessionStatus::Exited { code: *code };
            session.pending.clear();
        }
        _ => {}
    }
}
