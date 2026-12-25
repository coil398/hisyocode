use super::*;

pub(super) fn approve(
    backend: &mut impl Backend,
    session: &Session,
    live: Option<&ThreadInfo>,
    body: &Value,
) -> Result<Value, String> {
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .ok_or("invalid request")?;
    let supervisor = backend.supervisor();
    let request = approvals(session, supervisor, live)
        .into_iter()
        .find(|request| request.id == id)
        .ok_or("承認が見つかりません")?;
    if let (Some(info), Some(supervisor)) = (live.filter(|row| !row.status.is_exited()), supervisor)
    {
        if request.kind == "input" {
            let answers = decode(body.get("answers").cloned().ok_or("回答を入力してください")?)?;
            supervisor
                .answer_input(&info.thread_id, id, &answers)
                .map_err(|error| error.to_string())?;
            return Ok(ok());
        }
    }
    if !request.buttons {
        return Err("承認できません".into());
    }
    let allow = body
        .get("allow")
        .and_then(Value::as_bool)
        .ok_or("invalid request")?;
    if let (Some(info), Some(supervisor)) = (live.filter(|row| !row.status.is_exited()), supervisor)
    {
        use hisyocode_core::agent::ApprovalDecision;
        let decision = if allow {
            ApprovalDecision::Accept
        } else {
            ApprovalDecision::Decline
        };
        supervisor
            .approve(&info.thread_id, id, decision)
            .map_err(|error| error.to_string())?;
    } else {
        backend.decide(hisyocode_core::permit::DecideReq {
            runtime: provider(session),
            session_id: session.id.0.clone(),
            call_id: id.into(),
            action: if allow { "allow" } else { "deny" }.into(),
            cwd: session
                .cwd
                .as_ref()
                .map_or_else(String::new, |path| path.display().to_string()),
        })?;
    }
    Ok(ok())
}

pub(super) fn matches_target(item: &Queued, key: &str, thread_id: Option<&ThreadId>) -> bool {
    item.key == key || thread_id.is_some_and(|id| item.thread_id.as_ref() == Some(&id.0))
}

pub(super) struct DeliveryError {
    pub(super) item: Box<Queued>,
    pub(super) message: String,
}

pub(super) fn begin_snapshot(
    used: &[PathBuf],
    cwd: &Path,
    location: &Location,
    id: &SessionId,
    index: u32,
) -> Option<TurnSnapshot> {
    let repo = snapshot_repo(cwd, location)?;
    if used.contains(&repo) {
        return None;
    }
    let started = Instant::now();
    let baseline = checkpoint::save_safety(&repo, id);
    log_snapshot(id, index, "start", baseline.is_ok(), started);
    Some(TurnSnapshot {
        repo,
        index,
        baseline: baseline.ok()?,
    })
}

/// Anything that can wait for the agent, git, or the event log runs inside `Job::Later`.
pub(super) fn delivery(
    used_repos: Vec<PathBuf>,
    backend: &mut impl Backend,
    session: &Session,
    live: Option<&ThreadInfo>,
    item: &Queued,
    steer: bool,
    during_turn: bool,
) -> Job {
    let prompt = |thread: String| AgentPromptBody {
        thread_id: thread,
        parts: item.parts.clone(),
        options: item.options.clone(),
    };
    let snapshot = {
        let (cwd, location, id) = (session.cwd.clone(), session.location.clone().unwrap_or_default(), session.id.clone());
        let index = session.turns.last().map_or(0, |turn| turn.index.saturating_add(1));
        move || begin_snapshot(&used_repos, cwd.as_deref()?, &location, &id, index)
    };
    if let (Some(info), Some(supervisor)) = (
        live.filter(|info| !info.status.is_exited()),
        backend.supervisor(),
    ) {
        let (supervisor, prompt) = (supervisor.handle(), prompt(info.thread_id.0.clone()));
        return Job::Later(Box::new(move || {
            let snapshot = if during_turn { None } else { snapshot() };
            (snapshot, deliver_prompt(&supervisor, prompt, steer))
        }));
    }
    if steer {
        return Job::Done(Err("今すぐ送れません".into()));
    }
    let Some(cwd) = session.cwd.clone() else {
        return Job::Done(Err("作業フォルダが見つかりません".into()));
    };
    if let (Some(supervisor), Some(home)) = (backend.supervisor(), backend.phone_home()) {
        if let Some(meta) = hisyocode_core::event_replay::load_meta(&home, &session.id.0) {
            let store = match backend.load_threads() {
                Ok(store) => store,
                Err(error) => return Job::Done(Err(error.into())),
            };
            let mode = store
                .threads
                .get(&ThreadKey::of(session))
                .and_then(|meta| meta.permission_mode.clone())
                .unwrap_or(hisyocode_core::session::PermissionMode::Supervised);
            let can_resume = resume_capabilities(backend, session).is_some();
            let (supervisor, thread) = (supervisor.handle(), ThreadId(session.id.0.clone()));
            let prompt = prompt(thread.0.clone());
            let model = item.options.model.clone().or_else(|| session.model.model.clone());
            let location = session.location.clone().unwrap_or_default();
            return Job::Later(Box::new(move || {
                let resume = || {
                    let native_id = hisyocode_core::event_replay::native_session_id(&home, &thread.0)
                        .ok_or("会話を再開できません")?;
                    let seq = hisyocode_core::events::load(&home, &thread.0)
                        .map_err(|_| "会話を読めません")?
                        .last()
                        .map_or(0, |event| event.seq);
                    let params = hisyocode_core::agent::StartParams {
                        project: None,
                        side_session: meta.side_session,
                        account_profile: meta.account_profile,
                        cwd,
                        additional_folders: Vec::new(),
                        model,
                        permission_mode: mode,
                        initial_prompt: None,
                        resume_native_id: Some(native_id),
                        service_tier: prompt.options.service_tier,
                        fork_from_native_id: None,
                        effort: prompt.options.effort.clone(),
                        location,
                    };
                    supervisor
                        .resume_owned(&hisyocode_core::agent::ProviderId(meta.agent), params, thread, seq)
                        .map_err(|error| error.to_string())?;
                    deliver_prompt(&supervisor, prompt, false)
                };
                let snapshot = if can_resume { snapshot() } else { None };
                (snapshot, resume())
            }));
        }
    }
    if item
        .parts
        .iter()
        .any(|part| matches!(part, AgentPromptPart::Image { .. }))
    {
        return Job::Done(Err("このスレッドに写真を送れません".into()));
    }
    Job::Done(backend
        .send(hisyocode_core::send::SendReq {
            runtime: provider(session),
            session_id: session.id.0.clone(),
            cwd: cwd.display().to_string(),
            text: queue_row(item).text,
            client_id: item.id.clone(),
            ..Default::default()
        })
        .map(drop))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SendNow {
    Steer,
    /// 作業中に送った文をアダプタが預かり、止めずに同じターンへ取り込む。
    Plain,
    Wait,
    Interrupted,
}

pub(super) fn prepare_send_now(backend: &impl Backend, info: Option<&ThreadInfo>, force_interrupt: bool) -> Result<SendNow, String> {
    let info = info.ok_or("今すぐ送れません")?;
    let supervisor = backend.supervisor().ok_or("今すぐ送れません")?;
    let caps = supervisor
        .provider_capabilities(&info.provider)
        .ok_or("今すぐ送れません")?;
    if !force_interrupt && caps.steer {
        return Ok(SendNow::Steer);
    }
    if !force_interrupt && caps.mid_turn_prompt {
        return Ok(SendNow::Plain);
    }
    if !caps.interrupt {
        return Err("今すぐ送れません".into());
    }
    if !force_interrupt {
        return Ok(SendNow::Wait);
    }
    supervisor
        .interrupt(&info.thread_id)
        .map_err(|error| error.to_string())?;
    Ok(SendNow::Interrupted)
}
