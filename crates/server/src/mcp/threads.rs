use super::*;
use hisyocode_core::agent::{PromptPart, TurnOptions};

#[derive(Deserialize)]
pub(super) struct Launch {
    pub(super) workspace: Option<u64>,
    pub(super) folder: Option<PathBuf>,
    pub(super) location: Option<Location>,
    pub(super) provider: String,
    #[serde(default)]
    pub(super) account: Option<String>,
    #[serde(default)]
    pub(super) parent_thread_id: Option<String>,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) permission_mode: Option<LaunchPermission>,
    pub(super) prompt: String,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) from: Option<String>,
    #[serde(default)]
    pub(super) additional_folders: Vec<String>,
}

#[derive(Clone, Copy, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LaunchPermission {
    Supervised,
    AutoEdits,
    AutoReview,
    Auto,
    FullAccess,
}

impl From<LaunchPermission> for PermissionMode {
    fn from(permission: LaunchPermission) -> Self {
        match permission {
            LaunchPermission::Supervised => Self::Supervised,
            LaunchPermission::AutoEdits => Self::AutoEdits,
            LaunchPermission::AutoReview => Self::AutoReview,
            LaunchPermission::Auto => Self::Auto,
            LaunchPermission::FullAccess => Self::FullAccess,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct SetThreadPermission {
    pub(super) thread_id: String,
    pub(super) permission_mode: LaunchPermission,
}

#[derive(Deserialize)]
pub(super) struct Read {
    pub(super) thread_id: String,
    pub(super) offset: Option<usize>,
    pub(super) limit: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct WorkSplitDraft {
    pub(super) thread_id: String,
    pub(super) request: String,
    #[serde(flatten)]
    pub(super) proposal: hisyocode_core::project::work_split::Proposal,
}

#[derive(Deserialize)]
pub(super) struct SendPrompt {
    pub(super) thread_id: String,
    pub(super) prompt: String,
    #[serde(default)]
    pub(super) from: Option<String>,
}

/// 送り主の名前があれば、受け手に分かるよう本文の先頭に付ける。
pub(super) fn with_sender(prompt: String, from: Option<&str>) -> String {
    match from.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => format!("[{name} からの依頼]\n{prompt}"),
        None => prompt,
    }
}

#[derive(Deserialize)]
pub(super) struct Wait {
    pub(super) thread_id: String,
    pub(super) after_seq: Option<u64>,
    pub(super) timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct Thread {
    pub(super) thread_id: String,
}

pub(super) fn display_status(info: &ThreadInfo) -> SessionStatus {
    if info.pending_approvals_count > 0 {
        SessionStatus::WaitingApproval
    } else {
        info.status
    }
}

fn external_owner(home: &Path, thread_id: &str, meta: &event_replay::ThreadMeta) -> bool {
    let native_id = meta.native_session_id.clone().unwrap_or_else(|| thread_id.to_owned());
    hisyocode_core::agent::history_writer_active(
        home,
        thread_id,
        &meta.agent,
        &meta.location.clone().unwrap_or_default(),
        &native_id,
    )
}

pub(super) struct ResolvedThreadState {
    pub(super) status: SessionStatus,
    pub(super) last_error: Option<String>,
    pub(super) pending_approvals: Option<Vec<hisyocode_core::agent::ApprovalRequest>>,
}

pub(super) fn resolved_thread_state(
    home: &Path,
    thread_id: &str,
    info: Option<&ThreadInfo>,
    meta: Option<&event_replay::ThreadMeta>,
) -> ResolvedThreadState {
    let loaded_meta;
    let meta = match meta {
        Some(meta) => Some(meta),
        None => {
            loaded_meta = event_replay::load_meta(home, thread_id);
            loaded_meta.as_ref()
        }
    };
    if let Some(info) = info.filter(|info| !info.status.is_exited()) {
        return ResolvedThreadState {
            status: display_status(info),
            last_error: last_error(home, Some(info), thread_id),
            pending_approvals: None,
        };
    }
    if meta.is_some_and(|meta| external_owner(home, thread_id, meta)) {
        return match hisyocode_core::events::active_thread_state(home, thread_id) {
            Some(state) => ResolvedThreadState {
                status: state.status,
                last_error: state.last_error,
                pending_approvals: Some(state.pending_approvals),
            },
            None => ResolvedThreadState {
                status: SessionStatus::Idle,
                last_error: None,
                pending_approvals: Some(Vec::new()),
            },
        };
    }
    let exited_info = info.filter(|info| info.status.is_exited());
    ResolvedThreadState {
        status: info.map_or(SessionStatus::Exited { code: None }, display_status),
        last_error: exited_info.map_or_else(|| last_error(home, info, thread_id), |_| {
            hisyocode_core::events::last_turn_error(home, thread_id)
        }),
        pending_approvals: None,
    }
}

pub(super) fn live_thread(supervisor: &Supervisor, id: &ThreadId) -> Option<ThreadInfo> {
    supervisor
        .list()
        .into_iter()
        .find(|info| info.thread_id == *id)
}

/// 最後のターンの失敗。動作中は実行元の結果を使い、まだ1ターンも終えていなければ履歴から調べる。
pub(super) fn last_error(home: &Path, info: Option<&ThreadInfo>, id: &str) -> Option<String> {
    match info.and_then(|info| info.last_outcome.as_ref()) {
        Some(TurnOutcome::Failed { message }) => Some(message.clone()),
        Some(TurnOutcome::Completed | TurnOutcome::Interrupted) => None,
        None => hisyocode_core::events::last_turn_error(home, id),
    }
}

pub(super) struct ThreadSettings {
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) account: Option<String>,
    pub(super) account_name: Option<String>,
}

fn model_and_effort(
    supervisor: &Supervisor, home: &Path, meta: &ThreadMeta, model: Option<String>, effort: Option<String>,
) -> (Option<String>, Option<String>) {
    // モデルを選び直したときは、起動時のモデルや思考量を混ぜない。
    if meta.agent == "codex" && model.is_some() {
        return (model, effort);
    }
    let effort = effort.or_else(|| {
        supervisor.start_meta(&ThreadId(meta.thread_id.clone())).and_then(|(_, params, _)| params.effort)
    });
    (event_replay::current_model(home, meta), effort)
}

fn thread_settings(
    supervisor: &Supervisor, home: &Path, meta: &ThreadMeta, saved: Option<&hisyocode_core::threads::ThreadMeta>,
) -> ThreadSettings {
    use hisyocode_core::providers::account_profiles::{self, AccountHome};
    let location = meta.location.clone().unwrap_or_default();
    let account_name = account_profiles::supported(&meta.agent).then(|| {
        let labels = AccountHome::for_location(home, &location)
            .map(|accounts| accounts.labels(&meta.agent)).unwrap_or_default();
        account_profiles::display_name(&labels, meta.account_profile.as_deref())
    });
    let (model, effort) = model_and_effort(supervisor, home, meta,
        saved.and_then(|s| s.model_override.clone()), saved.and_then(|s| s.effort.clone()));
    ThreadSettings {
        model, effort,
        account: meta.account_profile.clone(),
        account_name,
    }
}

pub(super) fn list(supervisor: &Supervisor, home: &Path, args: List, caller: Option<&str>) -> Result<Value, String> {
    use hisyocode_core::agent_projects;
    let projects = agent_projects::list(home)?;
    let members = agent_projects::members(home)?;
    let project_of = |key: &ThreadKey| {
        let id = members.get(key)?.project.as_ref()?;
        projects.iter().find(|project| &project.id == id)
    };
    // 作業フォルダではなく所属の記録で決める。プロジェクト外のフォルダで動くスレッドも含む。
    let only = match args.project.as_deref() {
        Some("all") => None,
        Some(name) => Some(projects.iter().find(|project| project.id.to_string() == name)
            .or_else(|| projects.iter().find(|project| project.name == name))
            .ok_or_else(|| format!("プロジェクト「{name}」が見つかりません"))?),
        None => lookup_caller(supervisor, caller)?
            .and_then(|(thread, _)| live_thread(supervisor, &thread))
            .and_then(|info| project_of(&ThreadKey::of_agent(&info))),
    };
    let override_workspace =
        args.workspace_folder
            .as_ref()
            .map(|folder| hisyocode_core::project::workspaces::Workspace {
                id: 1,
                folder: folder.clone(),
                location: args.workspace_location.clone().unwrap_or_default(),
                ..Default::default()
            });
    let workspaces = if let Some(workspace) = override_workspace {
        Workspaces {
            workspaces: vec![workspace],
            ..Default::default()
        }
    } else {
        Workspaces::load(home)?
    };
    let store = hisyocode_core::threads::MetaStore::load(home).map_err(str::to_owned)?;
    let mut live = supervisor.list();
    live.sort_by_key(|info| std::cmp::Reverse(info.started_at_ms));
    let mut jobs = Vec::new();
    let limit = args.limit.unwrap_or(50).clamp(1, 200);
    let mut append = |meta: ThreadMeta, info: Option<&ThreadInfo>| {
        let mut key = event_replay::session_from_events(&meta.thread_id, Some(&meta), &[]);
        let thread_key = ThreadKey::with_id(&key, &meta.thread_id);
        let saved = store.threads.get(&thread_key);
        if hisyocode_core::threads::is_deleted(saved) {
            return false;
        }
        let project = project_of(&thread_key);
        if only.is_some_and(|only| project.is_none_or(|project| project.id != only.id)) {
            return false;
        }
        let archived = hisyocode_core::threads::is_archived(saved);
        let pinned = saved.is_some_and(|meta| meta.pin.is_some());
        let workspace = workspaces
            .membership(
                &thread_key,
                key.cwd.as_deref(),
                &key.location.clone().unwrap_or_default(),
                None,
            )
            .map(|ws| ws.id);
        if (!archived || args.include_archived)
            && (args.workspace_folder.is_none() || workspace.is_some())
            && args.workspace.is_none_or(|id| Some(id) == workspace)
        {
            let resolved = resolved_thread_state(home, &meta.thread_id, info, Some(&meta));
            let status = resolved.status;
            let last_error = resolved.last_error;
            let state = state_with_error(status, last_error.is_some());
            if args.state.is_none_or(|s| s == state) {
                jobs.push(move || {
                    let title = event_replay::presented_title(home, &meta.thread_id, &mut key, saved)
                        .or(meta.title.clone());
                    let settings = thread_settings(supervisor, home, &meta, saved);
                    json!({
                        "thread_id":meta.thread_id,"provider":meta.agent,"title":title,"folder":meta.cwd,
                        "model":settings.model,"effort":settings.effort,"speed":saved.and_then(|meta| meta.service_tier),
                        "account":settings.account,"account_name":settings.account_name,
                        "location":meta.location,"workspace":workspace,"state":state,"status":status,
                        "project":project.map(|project| &project.id),"project_name":project.map(|project| &project.name),
                        "last_error":last_error,"pinned":pinned,"archived":archived
                    })
                });
            }
        }
        jobs.len() >= limit
    };
    let mut stopped: Vec<_> = event_replay::list_thread_ids(home)
        .into_iter()
        .filter(|id| !live.iter().any(|info| &info.thread_id.0 == id))
        .map(|id| {
            let updated = hisyocode_core::events::log_path(home, &id).ok()
                .and_then(|path| path.metadata().ok()?.modified().ok());
            (std::cmp::Reverse(updated), id)
        })
        .collect();
    stopped.sort();
    for (meta, info) in live
        .iter()
        .filter_map(|info| live_meta(supervisor, info).map(|meta| (meta, Some(info))))
        .chain(stopped.into_iter().filter_map(|(_, id)| {
            event_replay::load_meta(home, &id).map(|meta| (meta, None))
        }))
    {
        if append(meta, info) {
            break;
        }
    }
    // 対象と並び順を確定してから、WSL などへの照会を最大 4 件ずつ進める。
    let workers = jobs.len().min(4);
    let mut rows = vec![Value::Null; jobs.len()];
    let pending = std::sync::Mutex::new(jobs.into_iter().zip(&mut rows));
    std::thread::scope(|scope| {
        let read = || loop {
            let Some((mut load, row)) = pending.lock().unwrap().next() else { break };
            *row = load();
        };
        for _ in 1..workers {
            scope.spawn(read);
        }
        read();
    });
    Ok(json!({"threads":rows}))
}

pub(super) fn read(
    supervisor: &Supervisor, home: &Path, args: Read, sidebar: Option<&crate::phone::phone_sidebar::PhoneSidebar>,
) -> Result<Value, String> {
    // 1ターンが大きいこともあるので、少しずつ読んで上限で止める。
    const CHUNK: usize = 10;
    let id = ThreadId(args.thread_id);
    let info = live_thread(supervisor, &id);
    let mut pages = ThreadPages::open(supervisor, home, &id, info.as_ref(), sidebar)?;
    let limit = args.limit.unwrap_or(20).clamp(1, 200);
    let (mut session, total) = pages.read(args.offset.map(|offset| offset.saturating_add(limit.min(CHUNK))), limit.min(CHUNK))?;
    ensure_visible(home, &session)?;
    let mut turns = std::collections::VecDeque::new();
    let mut bytes = 0;
    let (mut offset, mut end) = args.offset.map_or((total, total), |offset| (offset.min(total), offset.min(total)));
    let mut page = std::mem::take(&mut session.turns);
    loop {
        let mut full = page.is_empty();
        if args.offset.is_some() {
            page.retain(|turn| turn.index as usize >= end);
        } else {
            page.reverse();
        }
        for turn in page {
            let (turn, size) = read_turn(turn);
            if turns.len() == limit || (!turns.is_empty() && bytes + size > PAGE_BYTES) {
                full = true;
                break;
            }
            bytes += size;
            if args.offset.is_some() {
                turns.push_back(turn);
                end += 1;
            } else {
                turns.push_front(turn);
                offset -= 1;
            }
        }
        if full || turns.len() == limit || if args.offset.is_some() { end == total } else { offset == 0 } {
            break;
        }
        let count = (limit - turns.len()).min(CHUNK);
        page = pages.read(Some(if args.offset.is_some() { end + count } else { offset }), count)?.0.turns;
    }
    let key = ThreadKey::with_id(&session, &id.0);
    let store = hisyocode_core::threads::MetaStore::load(home).map_err(str::to_owned)?;
    let saved = store.threads.get(&key);
    let pinned = saved.is_some_and(|meta| meta.pin.is_some());
    let archived = hisyocode_core::threads::is_archived(saved);
    let title = event_replay::presented_title(home, &id.0, &mut session, saved)
        .or(session.title.clone());
    let thread_meta = event_replay::load_meta(home, &id.0);
    let resolved = resolved_thread_state(home, &id.0, info.as_ref(), thread_meta.as_ref());
    let status = resolved.status;
    let last_error = resolved.last_error;
    let settings = info.as_ref().and_then(|info| live_meta(supervisor, info))
        .or(thread_meta.clone())
        .map(|meta| thread_settings(supervisor, home, &meta, saved));
    if let Some(model) = settings.as_ref().and_then(|settings| settings.model.clone()) {
        session.model.model = Some(model);
    }
    Ok(json!({
        "thread_id":id,"title":title,"folder":session.cwd,"model":session.model,
        "speed":saved.and_then(|meta| meta.service_tier),
        "effort":settings.as_ref().and_then(|settings| settings.effort.as_ref()),
        "account":settings.as_ref().and_then(|settings| settings.account.as_ref()),
        "account_name":settings.as_ref().and_then(|settings| settings.account_name.as_ref()),
        "pinned":pinned,"archived":archived,
        "status":status,"state":state_with_error(status, last_error.is_some()),"last_error":last_error,
        "pending_approvals":resolved.pending_approvals.unwrap_or_else(|| supervisor.pending_requests(&id)),
        "turns":turns,"offset":offset,"total":total,"next_offset":(end < total).then_some(end)
    }))
}

pub(super) fn state_with_error(status: SessionStatus, has_error: bool) -> State {
    if has_error && matches!(status, SessionStatus::Idle | SessionStatus::Exited { .. }) {
        State::Action
    } else {
        State::from_status(status)
    }
}

/// 会話を読むための形にしたターンと、その大きさ。画面用の付随情報は載せない。
fn read_turn(mut turn: Turn) -> (Value, usize) {
    use hisyocode_core::agent::HookStatus;

    turn.item_times.clear();
    turn.tool_updates.clear();
    turn.event_ids = Default::default();
    turn.reported_usage.clear();
    turn.items.retain(|item| match item {
        TurnItem::Hook(hook) => !matches!(hook.status, HookStatus::Running | HookStatus::Succeeded),
        TurnItem::HookContext(_) => false,
        _ => true,
    });
    for item in &mut turn.items {
        if let TurnItem::Command { output: Some(output), .. } = item {
            shorten_output(output);
        }
    }
    let mut sizes: Vec<_> = turn.items.iter().map(|item| json!(item).to_string().len()).collect();
    let mut size: usize = sizes.iter().sum();
    let count = turn.items.len();
    let request = turn.items.iter().position(|item| matches!(item, TurnItem::UserMessage { .. }));
    // 1ターンだけで上限を超えるときは、古い道具の記録、古い発言の順に省く。
    for messages in [false, true] {
        for (index, item) in turn.items.iter().enumerate() {
            let message = matches!(item, TurnItem::UserMessage { .. } | TurnItem::AssistantMessage { .. });
            if size > PAGE_BYTES && message == messages && Some(index) != request && index + 1 != count {
                size -= std::mem::take(&mut sizes[index]);
            }
        }
    }
    let mut kept = sizes.iter().map(|size| *size > 0);
    turn.items.retain(|_| kept.next().unwrap());
    let omitted = count - turn.items.len();
    let mut value = json!(turn);
    if omitted > 0 {
        value["omitted_items"] = json!(omitted);
    }
    (value, size)
}

fn shorten_output(output: &mut String) {
    let head = output.floor_char_boundary(OUTPUT_EDGE);
    let tail = output.ceil_char_boundary(output.len().saturating_sub(OUTPUT_EDGE));
    if tail > head {
        output.replace_range(head..tail, &format!("\n…（{} バイトを省略）…\n", tail - head));
    }
}

/// 毎回確認のスレッドと、呼び出し元と同じかそれより確認の多い承認方法は使える。
pub(super) fn permitted(scope: Scope, mode: &PermissionMode, caller_mode: Option<&PermissionMode>) -> bool {
    scope == Scope::Full || *mode == PermissionMode::Supervised || caller_mode.is_some_and(|caller| caller >= mode)
}

fn mode_name(mode: &PermissionMode) -> &'static str {
    hisyocode_core::settings_catalog::provider_permission_text(None, mode).0
}

fn check_permission_scope(scope: Scope, mode: &PermissionMode, caller_mode: Option<&PermissionMode>) -> Result<(), String> {
    if permitted(scope, mode, caller_mode) {
        return Ok(());
    }
    Err(match caller_mode {
        Some(caller) => format!("この承認方法（{}）は、このスレッド（{}）より広いため使えません", mode_name(mode), mode_name(caller)),
        None => "この承認方法には「すべて許可」権限が必要です".into(),
    })
}

pub(super) fn set_thread_permission(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    args: SetThreadPermission,
    caller_mode: Option<&PermissionMode>,
) -> Result<Value, String> {
    let thread_id = ThreadId(args.thread_id.clone());
    let key = work_split_parent(supervisor, home, args.thread_id.clone())?;
    let info = live_thread(supervisor, &thread_id);
    let live = info.as_ref().is_some_and(|info| !info.status.is_exited());
    let provider = if live {
        supervisor.start_meta(&thread_id).map(|(provider, _, _)| provider.0)
    } else {
        event_replay::load_meta(home, &thread_id.0).map(|meta| meta.agent)
    }
    .ok_or("プロバイダーが見つかりません")?;
    let permission_mode = args.permission_mode;
    let mode = PermissionMode::from(permission_mode);
    check_permission_scope(scope, &mode, caller_mode)?;
    let allowed = hisyocode_core::providers::mode_filter::allowed(hisyocode_core::providers::mode_filter::declared_for(&provider).as_deref());
    if !allowed.contains(&mode) {
        return Err("このスレッドでは選べない承認方法です".into());
    }
    let now = hisyocode_core::sys::now_ms();
    hisyocode_core::threads::MetaStore::edit_saved(home, |store| {
        let meta = store.threads.entry(key.clone()).or_default();
        let changed = meta.permission_mode.as_ref() != Some(&mode);
        if changed {
            meta.permission_mode = Some(mode.clone());
            meta.changed_at = now;
        }
        ((), changed)
    })
    .map_err(str::to_owned)?;
    if live {
        supervisor.set_permission_mode(&thread_id, &mode).map_err(|error| error.to_string())?;
    }
    hisyocode_core::dlog::kv("mcp.thread_set_permission", &[
        ("thread", &thread_id.0), ("mode", &format!("{mode:?}")), ("live", if live { "true" } else { "false" }),
    ]);
    Ok(json!({"thread_id":thread_id,"permission_mode":permission_mode,"applied_live":live}))
}

pub(super) fn launch(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    args: Launch,
    caller: Option<&str>,
) -> Result<Value, String> {
    let caller = lookup_caller(supervisor, caller)?;
    let parent = caller.as_ref().and_then(|(thread, _)| {
        live_thread(supervisor, thread).and_then(|info| live_meta(supervisor, &info))
            .or_else(|| event_replay::load_meta(home, thread.as_str()))
    });
    let launcher = parent.as_ref().map(|meta| ThreadKey::for_runtime(&meta.agent, &meta.thread_id));
    let project = launcher.as_ref()
        .and_then(|key| hisyocode_core::agent_projects::launch_for_thread(home, key));
    let has_caller_thread = caller.is_some();
    let options = caller_options(supervisor, home, caller)?;
    let mut spec = resolve_launch(supervisor, home, scope, &args, options.permission_mode.as_ref(), !has_caller_thread)?;
    if let Some(meta) = parent.filter(|meta| meta.agent == "codex" && spec.provider.0 == meta.agent && spec.model.is_none()) {
        let (model, effort) = model_and_effort(supervisor, home, &meta, options.model, options.effort);
        spec.model = model;
        spec.effort = spec.effort.or(effort);
        hisyocode_core::dlog::kv("mcp.launch_inherit", &[
            ("caller", &meta.thread_id), ("model", spec.model.as_deref().unwrap_or("default")),
            ("effort", spec.effort.as_deref().unwrap_or("default")),
        ]);
    }
    let prompt = with_sender(args.prompt, args.from.as_deref());
    let id = hisyocode_core::agent::launch::start_thread(
        supervisor,
        home,
        &spec.provider,
        StartParams {
            project,
            side_session: false,
            account_profile: spec.account.clone(),
            cwd: spec.folder,
            location: spec.location.clone(),
            additional_folders: spec.additional_folders,
            model: spec.model,
            effort: spec.effort,
            permission_mode: spec.permission,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
        },
        prompt,
        args.title.as_deref(),
        None,
        launcher,
    ).map_err(|error| error.to_string())?;
    hisyocode_core::providers::account_profiles::remember_launch(
        home, spec.provider.as_str(), &spec.location, spec.account.as_deref(),
    );
    Ok(json!({"thread_id":id,"after_seq":0,"account":spec.account}))
}

pub(super) fn resolve_launch(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    args: &Launch,
    caller_mode: Option<&PermissionMode>,
    inherit_previous: bool,
) -> Result<tasks::TaskLaunch, String> {
    let provider = ProviderId(args.provider.clone());
    let allowed_permissions = hisyocode_core::providers::mode_filter::allowed(
        hisyocode_core::providers::mode_filter::declared_for(&provider.0).as_deref(),
    );
    let chosen_permission = args.permission_mode.map(PermissionMode::from).or_else(|| caller_mode.cloned())
        .map(|mode| if allowed_permissions.contains(&mode) { mode } else { PermissionMode::Supervised });
    if let Some(mode) = &chosen_permission {
        check_permission_scope(scope, mode, caller_mode)?;
    }
    let (cwd, location, additional_folders) = match (args.workspace, args.folder.as_ref()) {
        (Some(id), folder) => {
            let workspaces = Workspaces::load(home)?;
            let ws = workspaces.get(id).ok_or("ワークスペースが見つかりません")?;
            if ws.remote.is_some() {
                return Err("そのワークスペースがある PC の MCP に接続が必要".into());
            }
            (
                folder.cloned().unwrap_or_else(|| PathBuf::from(&ws.folder)),
                args.location.clone().unwrap_or_else(|| ws.location.clone()),
                ws.additional_folders.clone(),
            )
        }
        (None, Some(cwd)) => (
            cwd.clone(),
            args.location.clone().unwrap_or_default(),
            args.additional_folders.clone(),
        ),
        (None, None) => return Err("workspace か folder のどちらかを指定してください".into()),
    };
    if cwd.as_os_str().is_empty() || args.prompt.trim().is_empty() {
        return Err("フォルダとメッセージを入力".into());
    }
    let additional_folders = if hisyocode_core::project::workspaces::supports_additional_folders(&provider.0)
    {
        additional_folders
    } else {
        Vec::new()
    };
    let account_profile = if let Some(name) = args.account.as_ref() {
        (!name.trim().is_empty()).then(|| name.clone())
    } else if let Some(parent_thread_id) = args.parent_thread_id.as_deref() {
        let meta = event_replay::load_meta(home, parent_thread_id)
            .ok_or("親スレッドが見つかりません")?;
        if meta.agent != provider.0 {
            return Err("親スレッドとプロバイダーが違います".into());
        }
        meta.account_profile
    } else {
        hisyocode_core::providers::account_profiles::launch_choice(home, &provider.0, &location)
    };
    // 指定も呼び出し元もなければ、同じ対象で前回動いたスレッドの承認方法を引き継ぐ。権限の範囲は超えない。
    let permission = chosen_permission.unwrap_or_else(|| {
        inherit_previous.then(|| hisyocode_core::agent::launch::previous_permission(
            supervisor, home, &provider.0, &cwd, &location, account_profile.as_deref(),
        )).flatten()
            .filter(|mode| allowed_permissions.contains(mode))
            .filter(|mode| scope == Scope::Full || *mode == PermissionMode::Supervised)
            .unwrap_or(PermissionMode::Supervised)
    });
    if permission == PermissionMode::Supervised {
        require_approvals(supervisor, &provider)?;
    }
    Ok(tasks::TaskLaunch {
        provider, account: account_profile, auto_account: false, model: args.model.clone(), effort: args.effort.clone(),
        permission, location, folder: cwd, additional_folders, worktree: false,
    })
}

pub(super) fn send_to_thread(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    thread_id: &ThreadId,
    prompt: &str,
    from: Option<&str>,
    from_thread: bool,
    caller_mode: Option<&PermissionMode>,
) -> Result<u64, String> {
    if prompt.trim().is_empty() {
        return Err("メッセージを入力".into());
    }
    let prompt = with_sender(prompt.to_owned(), from);
    let info = live_thread(supervisor, thread_id);
    let meta = supervisor.start_meta_current(thread_id).map_err(|error| error.to_string())?;
    let saved = thread_header(supervisor, home, thread_id, info.as_ref()).ok_or(NOT_FOUND)?;
    let mut options = visible_thread_options(home, &saved, Some(thread_id))?;
    let saved_mode = options.permission_mode.take();
    let (provider, target_mode, live_mode) = if supervisor.status_current(thread_id).map_err(|error| error.to_string())?.is_none_or(|status| status.is_exited()) {
        let provider = event_replay::load_meta(home, thread_id.as_str())
            .map(|meta| ProviderId(meta.agent))
            .or_else(|| meta.as_ref().map(|(provider, _, _)| provider.clone()))
            .ok_or("プロバイダーが見つかりません")?;
        let permission = saved_mode.unwrap_or(PermissionMode::Supervised);
        // Threads send to each other freely. The limits are for connected apps.
        if !from_thread {
            check_send_permission(scope, &permission)?;
            if permission == PermissionMode::Supervised { require_approvals(supervisor, &provider)?; }
        }
        hisyocode_core::dlog::kv("mcp.send_resume", &[
            ("thread", thread_id.as_str()),
            ("scope", scope.as_str()),
            ("mode", &format!("{permission:?}")),
        ]);
        let (params, seq) = event_replay::owned_start_params(
            home,
            thread_id,
            &saved,
            permission.clone(),
            &options,
            true,
        )?;
        supervisor
            .resume_owned(&provider, params, thread_id.clone(), seq)
            .map_err(|e| e.to_string())?;
        (provider, permission.clone(), permission)
    } else {
        let (provider, params, _) = meta.ok_or(NOT_FOUND)?;
        let target_mode = saved_mode.unwrap_or_else(|| params.permission_mode.clone());
        if !from_thread {
            check_send_permission(scope, &target_mode)?;
            if target_mode == PermissionMode::Supervised { require_approvals(supervisor, &provider)?; }
        }
        (provider, target_mode, params.permission_mode)
    };
    let after = supervisor.last_event_seq(thread_id).map_err(|error| error.to_string())?.unwrap_or(0);
    if live_mode != target_mode {
        supervisor.set_permission_mode(thread_id, &target_mode).map_err(|error| error.to_string())?;
        hisyocode_core::dlog::kv("mcp.send_restore", &[
            ("thread", &thread_id.0),
            ("scope", scope.as_str()),
            ("previous_mode", &format!("{live_mode:?}")),
            ("mode", &format!("{target_mode:?}")),
        ]);
    } else if scope == Scope::Supervised && matches!(provider.as_str(), "claude" | "codex")
        && target_mode == PermissionMode::Supervised && caller_mode != Some(&target_mode)
    {
        options.permission_mode = Some(PermissionMode::Supervised);
    }
    if options != TurnOptions::default() {
        supervisor.send_prompt_with_options(
            thread_id,
            &[PromptPart::Text(prompt)],
            &options,
        )
    } else {
        supervisor.send(thread_id, &prompt)
    }
    .map_err(|error| error.to_string())?;
    Ok(after)
}

fn require_approvals(supervisor: &Supervisor, provider: &ProviderId) -> Result<(), String> {
    if supervisor
        .provider_capabilities(provider)
        .is_some_and(|caps| caps.approvals)
    {
        Ok(())
    } else {
        Err("このプロバイダーは承認付きの実行に未対応".into())
    }
}

pub(super) fn lookup_caller(supervisor: &Supervisor, caller: Option<&str>) -> Result<Option<(ThreadId, PermissionMode)>, String> {
    caller.map_or(Ok(None), |key| supervisor.thread_for_mcp_caller(key))
        .map_err(|error| error.to_string())
}

pub(super) fn caller_permission(
    supervisor: &Supervisor, home: &Path, caller: Option<(ThreadId, PermissionMode)>,
) -> Result<Option<PermissionMode>, String> {
    Ok(caller_options(supervisor, home, caller)?.permission_mode)
}

fn caller_options(
    supervisor: &Supervisor, home: &Path, caller: Option<(ThreadId, PermissionMode)>,
) -> Result<TurnOptions, String> {
    let Some((id, running_mode)) = caller else { return Ok(TurnOptions::default()) };
    let mut options = match thread_header(supervisor, home, &id, live_thread(supervisor, &id).as_ref()) {
        Some(session) => visible_thread_options(home, &session, Some(&id))?,
        None => TurnOptions::default(),
    };
    options.permission_mode = match options.permission_mode {
        Some(PermissionMode::FullAccess) if running_mode != PermissionMode::FullAccess => None,
        saved => saved.or(Some(running_mode)),
    };
    Ok(options)
}

pub(super) fn visible_thread_permission(
    home: &Path, session: &Session, owned_thread: Option<&ThreadId>,
) -> Result<Option<PermissionMode>, String> {
    Ok(visible_thread_options(home, session, owned_thread)?.permission_mode)
}

fn visible_thread_options(
    home: &Path, session: &Session, owned_thread: Option<&ThreadId>,
) -> Result<TurnOptions, String> {
    let store = hisyocode_core::threads::MetaStore::load(home).map_err(str::to_owned)?;
    let native = store.threads.get(&ThreadKey::of(session));
    let owned = owned_thread.and_then(|thread| {
        // The desktop stores the selection under its owned ID, not Claude's resume ID.
        store.threads.get(&ThreadKey::with_id(session, &thread.0))
    });
    if hisyocode_core::threads::is_deleted(owned) || hisyocode_core::threads::is_deleted(native) {
        return Err(NOT_FOUND.into());
    }
    let codex = owned.filter(|_| session.agent == hisyocode_core::session::AgentKind::Codex);
    Ok(TurnOptions {
        permission_mode: owned.and_then(|meta| meta.permission_mode.clone())
            .or_else(|| native.and_then(|meta| meta.permission_mode.clone())),
        model: codex.and_then(|meta| meta.model_override.clone()),
        effort: codex.and_then(|meta| meta.effort.clone()),
        service_tier: codex.and_then(|meta| meta.service_tier),
        ..Default::default()
    })
}

fn ensure_visible(home: &Path, session: &Session) -> Result<(), String> {
    visible_thread_permission(home, session, None).map(|_| ())
}

/// What a connected app, rather than a thread, may send to.
pub(super) fn check_send_permission(scope: Scope, target: &PermissionMode) -> Result<(), String> {
    if permitted(scope, target, None) {
        return Ok(());
    }
    Err(format!("「操作（承認は手動）」権限では「{}」のスレッドにしか送れません（送り先は「{}」）",
        mode_name(&PermissionMode::Supervised), mode_name(target)))
}

pub(super) fn wait(
    supervisor: &Supervisor,
    home: &Path,
    args: Wait,
    active: impl Fn() -> bool,
) -> Result<Value, String> {
    let id = ThreadId(args.thread_id);
    let (sender, receiver) = mpsc::sync_channel(1);
    let target = id.clone();
    let subscription = supervisor.subscribe(Arc::new(move |event| {
        if event.thread_id == target {
            let _ = sender.try_send(());
        }
    }));
    let deadline =
        Instant::now() + Duration::from_millis(args.timeout_ms.unwrap_or(20_000).min(30_000));
    let after = args.after_seq.unwrap_or(0);
    let mut history = event_replay::History::new(home, &id.0);
    let mut external_events = std::collections::VecDeque::new();
    let mut external_observed = false;
    let mut external_max_seq = 0;
    let mut cursor_collision = false;
    let mut external_overflow = false;
    let result = (|| loop {
        if !active() {
            return Err("接続が終了".into());
        }
        let expired = Instant::now() >= deadline;
        let info = live_thread(supervisor, &id);
        let external_candidate = info.as_ref().is_none_or(|info| info.status.is_exited());
        let meta = external_candidate.then(|| event_replay::load_meta(home, &id.0)).flatten();
        let external_owner = meta.as_ref().is_some_and(|meta| external_owner(home, &id.0, meta));
        if external_candidate && (external_owner || external_observed) {
            thread_header(supervisor, home, &id, None).ok_or(NOT_FOUND)?;
            external_observed |= external_owner;
            history.refresh_observing(|event| {
                let starts_generation = matches!(event.event, AgentEvent::Started { .. });
                if starts_generation && external_max_seq >= event.seq {
                    external_events.clear();
                    cursor_collision |= args.after_seq.is_some_and(|after| after <= external_max_seq);
                    external_overflow = false;
                    external_max_seq = event.seq;
                } else {
                    external_max_seq = external_max_seq.max(event.seq);
                }
                if args.after_seq.is_some() && event.seq <= after { return; }
                if args.after_seq.is_none() && matches!(event.event, AgentEvent::TurnStarted { .. }) {
                    external_events.clear();
                    external_overflow = false;
                }
                external_events.push_back(event.clone());
                if external_events.len() > hisyocode_core::agent::EVENT_RING {
                    external_events.pop_front();
                    external_overflow = true;
                }
            })?;
            let (session, _) = history.summary_raw();
            let external_question = session.pending_approvals.iter().any(|request|
                matches!(request.kind, hisyocode_core::session::ApprovalKind::UserInput));
            let mut status = if external_owner {
                if !session.pending_approvals.is_empty() {
                    SessionStatus::WaitingApproval
                } else {
                    match session.turns.last().map(|turn| &turn.status) {
                        Some(hisyocode_core::session::TurnStatus::Running) => SessionStatus::Running,
                        Some(hisyocode_core::session::TurnStatus::WaitingApproval) => SessionStatus::WaitingApproval,
                        _ => SessionStatus::Idle,
                    }
                }
            } else {
                info.as_ref().map_or(SessionStatus::Exited { code: None }, display_status)
            };
            let events = external_events.make_contiguous();
            let completed = events.iter().rev().find_map(|event| match &event.event {
                AgentEvent::TurnStarted { .. } => Some(false),
                AgentEvent::TurnCompleted { .. } => Some(event.seq > after),
                _ => None,
            }).unwrap_or(false);
            if !external_owner && completed { status = SessionStatus::Idle; }
            let reason = if status.is_exited() { Some(if completed { "turn_end" } else { "exited" }) }
                else if status == SessionStatus::WaitingApproval {
                    Some(if external_question { "question" } else { "approval" })
                } else if status == SessionStatus::Idle && completed { Some("turn_end") }
                else if expired { Some("timeout") }
                else { None };
            if let Some(reason) = reason {
                let last_error = hisyocode_core::events::last_turn_error(home, &id.0);
                let (page, next_seq, truncated) = wait_page(events, args.after_seq);
                let has_more = events.iter().any(|event| event.seq > next_seq);
                return Ok(json!({"reason":reason,"status":status,"events":page,"last_error":last_error,
                    "next_seq":next_seq,"has_more":has_more,
                    "truncated":cursor_collision || external_overflow || truncated}));
            }
            let _ = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(200)));
            continue;
        }
        let Some(info) = info else {
            thread_header(supervisor, home, &id, None).ok_or(NOT_FOUND)?;
            return Ok(
                json!({"reason":"exited","events":[],"next_seq":args.after_seq.unwrap_or(0)}),
            );
        };
        let window = supervisor
            .events_since(&id, after)
            .map_err(|e| e.to_string())?;
        let events = &window.events;
        let reason = if info.status.is_exited() {
            Some("exited")
        } else if info.pending_approvals_count > 0 {
            let pending = supervisor.pending_requests(&id);
            Some(
                if pending
                    .iter()
                    .any(|req| matches!(req.kind, ApprovalKind::UserInput { .. }))
                {
                    "question"
                } else {
                    "approval"
                },
            )
        } else if info.status == SessionStatus::Idle
            && (args.after_seq.is_none()
                || events
                    .iter()
                    .any(|event| matches!(event.event, AgentEvent::TurnCompleted { .. })))
        {
            Some("turn_end")
        } else if expired {
            Some("timeout")
        } else {
            None
        };
        if let Some(reason) = reason {
            let last_error = events.iter().rev().find_map(|event| match &event.event {
                AgentEvent::TurnCompleted { outcome, .. } => Some(outcome),
                _ => None,
            }).and_then(|outcome| match outcome {
                TurnOutcome::Failed { message } => Some(message.clone()),
                TurnOutcome::Completed | TurnOutcome::Interrupted => None,
            });
            let (page, next_seq, truncated) = wait_page(events, args.after_seq);
            return Ok(
                json!({"reason":reason, "status":display_status(&info), "events":page,
                "last_error":last_error, "next_seq":next_seq,
                "has_more":events.last().is_some_and(|event| event.seq > next_seq),
                "truncated":window.truncated || truncated}),
            );
        }
        let _ = receiver.recv_timeout(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(200)),
        );
    })();
    supervisor.unsubscribe(subscription);
    result
}

/// 返すイベントと、次に渡す `after_seq`、省いた分があるか。`after` がなければ直近のターンの新しい側を返す。
fn wait_page(events: &[ThreadEvent], after: Option<u64>) -> (Vec<&ThreadEvent>, u64, bool) {
    const COUNT: usize = 200;
    let shown = |event: &&ThreadEvent| !matches!(event.event,
        AgentEvent::AvailableCommands { .. } | AgentEvent::Delta { .. } | AgentEvent::ContextWindow { .. }
            | AgentEvent::RateLimits { .. } | AgentEvent::Usage { .. } | AgentEvent::ReportedUsage { .. });
    let mut bytes = 0;
    let mut fits = |count: usize, event: &ThreadEvent| {
        bytes += json!(event).to_string().len();
        count == 0 || (count < COUNT && bytes <= PAGE_BYTES)
    };
    let newest = events.last().map_or(after.unwrap_or(0), |event| event.seq);
    let mut page = Vec::new();
    if after.is_none() {
        let start = events.iter().rposition(|event| matches!(event.event, AgentEvent::TurnStarted { .. })).unwrap_or(0);
        for event in events[start..].iter().rev().filter(shown) {
            if !fits(page.len(), event) {
                page.reverse();
                return (page, newest, true);
            }
            page.push(event);
        }
        page.reverse();
        return (page, newest, false);
    }
    for event in events.iter().filter(shown) {
        if !fits(page.len(), event) {
            let next = page.last().map_or(newest, |event: &&ThreadEvent| event.seq);
            return (page, next, false);
        }
        page.push(event);
    }
    (page, newest, false)
}
