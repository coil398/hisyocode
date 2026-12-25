use super::*;

pub(super) fn call_project_memory(
    supervisor: &Supervisor,
    home: &Path,
    name: &str,
    args: Value,
    caller: Option<&str>,
) -> Result<Value, String> {
    let (thread, _) = lookup_caller(supervisor, caller)?
        .ok_or(PROJECT_MEMORY_CALLER)?;
    let (provider, _, _) = supervisor.start_meta_current(&thread).map_err(|error| error.to_string())?.ok_or(PROJECT_MEMORY_CALLER)?;
    let source = ThreadKey::for_runtime(provider.as_str(), &thread.0);
    let project = agent_projects::project_of(home, &source)?.ok_or(PROJECT_MEMORY_CALLER)?;
    agent_projects::load(home, &project)?.ok_or(PROJECT_MEMORY_CALLER)?;

    let result = match name {
        "project_memory_read" => {
            #[derive(Deserialize)]
            struct ReadMemory {
                pub(super) ids: Option<Vec<UuidString>>,
            }
            let ReadMemory { ids } = parse(args)?;
            let memory = memory::load(home, &project)?;
            let row = |note: &memory::Note| {
                let mut row = json!({
                    "id": note.id,
                    "title": note.title,
                    "thread_id": note.source.as_ref().and_then(|key| key.0.split_once('/').map(|(_, id)| id)),
                    "updated_at": note.updated_at,
                });
                if ids.is_some() {
                    row["body"] = json!(note.body);
                }
                row
            };
            let notes = if let Some(ids) = &ids {
                ids.iter()
                    .map(|id| {
                        memory.notes.iter().find(|note| &note.id == id)
                            .map(&row).ok_or("記憶が見つかりません")
                    })
                    .collect::<Result<Vec<_>, _>>()?
            } else {
                memory.notes.iter().map(row).collect()
            };
            hisyocode_core::dlog::kv("mcp.project_memory_read", &[
                ("project", &project.to_string()), ("thread", &thread.0), ("count", &notes.len().to_string()),
            ]);
            json!({"notes": notes})
        }
        "project_memory_save" => {
            #[derive(Deserialize)]
            struct SaveMemory {
                id: Option<UuidString>,
                title: String,
                body: String,
            }
            let SaveMemory { id, title, body } = parse(args)?;
            let id = memory::save(home, &project, id, title, body, Some(source))?;
            hisyocode_core::dlog::kv("mcp.project_memory_save", &[
                ("project", &project.to_string()), ("thread", &thread.0), ("note", &id.to_string()),
            ]);
            json!({"id": id})
        }
        "project_memory_delete" => {
            #[derive(Deserialize)]
            struct DeleteMemory {
                id: UuidString,
            }
            let DeleteMemory { id } = parse(args)?;
            memory::delete(home, &project, &id)?;
            hisyocode_core::dlog::kv("mcp.project_memory_delete", &[
                ("project", &project.to_string()), ("thread", &thread.0), ("note", &id.to_string()),
            ]);
            json!({"id": id})
        }
        _ => unreachable!(),
    };
    Ok(result)
}

pub(super) fn call_project_task(
    supervisor: &Supervisor,
    home: &Path,
    scope: Scope,
    name: &str,
    args: Value,
    caller: Option<&str>,
) -> Result<Value, String> {
    let (coordinator, _) = lookup_caller(supervisor, caller)?
        .ok_or(PROJECT_COORDINATOR_CALLER)?;
    let (provider, params, _) = supervisor
        .start_meta_current(&coordinator).map_err(|error| error.to_string())?
        .ok_or(PROJECT_COORDINATOR_CALLER)?;
    let key = ThreadKey::for_runtime(provider.as_str(), coordinator.as_str());
    let members = agent_projects::members(home)?;
    let project_id = members.get(&key)
        .filter(|member| member.coordinator)
        .and_then(|member| member.project.as_ref())
        .ok_or(PROJECT_COORDINATOR_CALLER)?;
    let project = agent_projects::load(home, project_id)?.ok_or(PROJECT_COORDINATOR_CALLER)?;

    let task = match name {
        "project_status" => {
            let providers = supervisor.providers().into_iter()
                .filter(|provider| matches!(provider.availability, Availability::Ready { .. }))
                .map(|provider| provider.id)
                .collect::<Vec<_>>();
            let location = project.local_folders().next().map_or(&params.location, |folder| &folder.location);
            let limits = LimitCache::load(home);
            let now = hisyocode_core::storage::now_ms();
            let limited = providers.iter().filter_map(|target| {
                let default;
                let allowed = match project.accounts.get(target.as_str()).filter(|names| !names.is_empty()) {
                    Some(names) => names.as_slice(),
                    None => {
                        let account = if target == &provider {
                            params.account_profile.clone()
                        } else {
                            hisyocode_core::providers::account_profiles::launch_choice(home, target.as_str(), location)
                        };
                        default = [account.unwrap_or_default()];
                        &default
                    }
                };
                accounts::choose(allowed, &limits.local, location, target, None, now)
                    .filter(|selection| selection.all_limited)
                    .map(|selection| json!({"provider":target,"resets_at_ms":selection.resets_at_ms}))
            }).collect::<Vec<_>>();
            let folders = project.local_folders().map(|folder| {
                json!({"path":folder.path,"location":folder.location})
            }).collect::<Vec<_>>();
            let live = supervisor.list();
            let rows = tasks::load(home, project_id)?.tasks.iter().map(|task| {
                project_task_row(supervisor, home, &live, task)
            }).collect::<Vec<_>>();
            hisyocode_core::dlog::kv("mcp.project_status", &[
                ("project", &project_id.to_string()),
                ("thread", coordinator.as_str()),
                ("count", &rows.len().to_string()),
            ]);
            return Ok(json!({
                "name":project.name,"goal":project.goal,"folders":folders,
                "confirm_tasks":project.confirm_tasks,"providers":providers,"tasks":rows,"limited":limited,
                "roles":project.roles
            }));
        }
        "project_task_start" => {
            #[derive(Deserialize)]
            struct Start {
                pub(super) title: String,
                pub(super) prompt: String,
                pub(super) role: Option<String>,
                pub(super) provider: Option<String>,
                pub(super) model: Option<String>,
                pub(super) effort: Option<String>,
                pub(super) account: Option<String>,
                pub(super) folder: Option<PathBuf>,
                pub(super) location: Option<Location>,
                pub(super) permission_mode: Option<LaunchPermission>,
                #[serde(default)]
                pub(super) worktree: bool,
            }
            let start: Start = parse(args)?;
            let role = start.role.as_deref().map(|name| {
                project.roles.iter().find(|role| role.name == name).ok_or_else(|| {
                    format!("担当が見つかりません。使える担当: {}", project.roles.iter()
                        .map(|role| role.name.as_str()).collect::<Vec<_>>().join("、"))
                })
            }).transpose()?;
            let target_provider = start.provider.clone().unwrap_or_else(|| {
                role.map_or_else(|| provider.0.clone(), |role| role.provider.0.clone())
            });
            let use_role_settings = role.is_some_and(|role| role.provider.as_str() == target_provider);
            let model = start.model.clone().or_else(|| {
                use_role_settings.then(|| role.and_then(|role| role.model.clone())).flatten()
            });
            let effort = start.effort.clone().or_else(|| {
                use_role_settings.then(|| role.and_then(|role| role.effort.clone())).flatten()
            });
            let allowed = project.accounts.get(&target_provider).filter(|names| !names.is_empty());
            if let (Some(names), Some(account)) = (allowed, start.account.as_ref()) {
                if !names.contains(account) {
                    return Err(format!(
                        "使えるアカウント: {}（空文字は既定のアカウント）",
                        json!(names)
                    ));
                }
            }
            let auto_account = allowed.is_some() && start.account.is_none();
            let folder = start.folder
                .or_else(|| project.local_folders().next().map(|folder| PathBuf::from(&folder.path)))
                .unwrap_or(params.cwd);
            let location = start.location.unwrap_or_else(|| {
                project.local_folders().find(|entry| Path::new(&entry.path) == folder)
                    .map_or(params.location, |entry| entry.location.clone())
            });
            let additional_folders = project.local_folders()
                .filter(|entry| entry.location == location
                    && !hisyocode_core::project::workspaces::same_folder(
                        &entry.path, &folder.to_string_lossy(), &location,
                    ))
                .map(|entry| entry.path.clone())
                .collect();
            let launch_args = Launch {
                workspace: None,
                folder: Some(folder),
                location: Some(location),
                parent_thread_id: (target_provider == provider.0).then_some(coordinator.0.clone()),
                provider: target_provider,
                account: start.account,
                model,
                effort,
                permission_mode: start.permission_mode,
                prompt: start.prompt,
                title: None,
                from: None,
                additional_folders,
            };
            let mode = caller_permission(supervisor, home, lookup_caller(supervisor, caller)?)?;
            let mut launch = resolve_launch(supervisor, home, scope, &launch_args, mode.as_ref(), false)?;
            launch.auto_account = auto_account;
            launch.worktree = start.worktree;
            let request = tasks::TaskRequest { title: start.title, prompt: launch_args.prompt, launch };
            if project.confirm_tasks {
                tasks::propose(home, project_id, request)?
            } else {
                tasks::start(supervisor, home, project_id, tasks::StartTask::New(request)).map_err(|error| error.to_string())?
            }
        }
        "project_task_send" => {
            #[derive(Deserialize)]
            struct Send {
                id: UuidString,
                prompt: String,
            }
            let Send { id, prompt } = parse(args)?;
            let mode = caller_permission(supervisor, home, lookup_caller(supervisor, caller)?)?;
            let (thread, reopened) = tasks::reopen_for_send(supervisor, home, project_id, &id)?;
            if let Err(error) = send_to_thread(supervisor, home, scope, &thread, &prompt, None, mode.as_ref()) {
                hisyocode_core::dlog::kv("mcp.project_task_send_failed", &[
                    ("project", &project_id.to_string()), ("task", &id.to_string()),
                    ("thread", thread.as_str()), ("reopened", &reopened.to_string()),
                ]);
                if reopened {
                    tasks::close(home, project_id, &id).map_err(|rollback| {
                        format!("{error}（仕事の記録を戻せませんでした: {rollback}）")
                    })?;
                }
                return Err(error);
            }
            hisyocode_core::dlog::kv("mcp.project_task_send", &[
                ("project", &project_id.to_string()), ("task", &id.to_string()),
                ("thread", thread.as_str()), ("reopened", &reopened.to_string()),
            ]);
            return Ok(json!({"id":id,"state":tasks::TaskState::Open,"thread_id":thread}));
        }
        "project_task_close" => {
            #[derive(Deserialize)]
            struct Close {
                id: UuidString,
            }
            let Close { id } = parse(args)?;
            tasks::close(home, project_id, &id)?
        }
        _ => unreachable!(),
    };
    hisyocode_core::dlog::kv("mcp.project_task", &[
        ("tool", name), ("project", &project_id.to_string()),
        ("task", &task.id.to_string()), ("state", &format!("{:?}", task.state)),
    ]);
    let mut result = json!({"id":task.id,"state":task.state});
    if let Some(thread) = task.thread {
        result["thread_id"] = json!(thread);
    }
    Ok(result)
}

fn project_task_row(
    supervisor: &Supervisor,
    home: &Path,
    live: &[ThreadInfo],
    task: &tasks::Task,
) -> Value {
    if task.state == tasks::TaskState::Closed {
        return json!({"id":task.id,"title":task.title,"state":task.state,"thread_id":task.thread});
    }
    let mut state = None;
    let mut waiting_approval = false;
    let mut waiting_question = false;
    let mut last_reply = None;
    if let Some(thread) = &task.thread {
        let info = live.iter().find(|info| &info.thread_id == thread);
        let status = info.map_or(SessionStatus::Exited { code: None }, display_status);
        state = Some(state_with_error(status, hisyocode_core::events::last_turn_error(home, thread.as_str()).is_some()));
        for request in supervisor.pending_requests(thread) {
            if matches!(request.kind, ApprovalKind::UserInput { .. }) {
                waiting_question = true;
            } else {
                waiting_approval = true;
            }
        }
        if info.is_some() || event_replay::load_meta(home, thread.as_str()).is_some() {
            match ThreadPages::open(supervisor, home, thread, info, None).and_then(|mut pages| pages.read(None, 10)) {
                Ok((history, _)) => {
                    last_reply = history.turns.iter().rev().flat_map(|turn| turn.items.iter().rev())
                        .find_map(|item| match item {
                            TurnItem::AssistantMessage { text } if !text.trim().is_empty() => {
                                Some(text.trim_start().chars().take(240).collect::<String>())
                            }
                            _ => None,
                        });
                }
                Err(error) => hisyocode_core::dlog::err(
                    "mcp.project_status_reply",
                    &format!("task={} thread={} {error}", task.id, thread.as_str()),
                ),
            }
        }
    }
    json!({
        "id":task.id,"title":task.title,"state":task.state,"provider":task.launch.provider,
        "account":task.launch.account,"thread_id":task.thread,"thread_state":state,
        "waiting_approval":waiting_approval,"waiting_question":waiting_question,"last_reply":last_reply
    })
}
