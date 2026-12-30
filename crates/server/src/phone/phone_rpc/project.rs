use super::*;

pub(super) fn remember_permission(home: &Path, provider: &str, mode: PermissionMode) -> Result<(), String> {
    let mut prefs = ui_prefs::load(home);
    if prefs.remember_permission(provider, mode) {
        ui_prefs::save(home, &prefs)?;
    }
    Ok(())
}

pub(crate) fn project_board(
    home: &Path, body: &Value, sidebar: Option<&SidebarSnapshot>, sessions: &[Session],
    supervisor: Option<&Supervisor>,
) -> Result<Value, String> {
    let _span = hisyocode_core::dlog::slow("phone.projectBoard");
    let id: UuidString = decode(body["id"].clone())?;
    let project = agent_projects::load(home, &id)?.ok_or("プロジェクトが見つかりません")?;
    let board = tasks::load(home, &id)?;
    let desktop = sidebar.and_then(|sidebar| sidebar.project_boards.get(&id));
    let sessions = sidebar.map_or(sessions, |sidebar| sidebar.sessions.as_slice());
    let live = std::cell::LazyCell::new(|| supervisor.map_or_else(Vec::new, Supervisor::list));
    let rows = tasks::board_rows(&board, |task| {
        desktop.and_then(|desktop| desktop.tasks.get(&task.id))
            .filter(|(thread, _)| thread == &task.thread)
            .map(|(_, activity)| activity.clone())
            .unwrap_or_else(|| project_task_activity(task, sessions, &live))
    });
    let coordinator = board.coordinator.as_ref().and_then(|saved| {
        desktop.and_then(|desktop| desktop.coordinator.as_ref())
            .filter(|(key, _)| key == saved)
            .map_or(Some(saved), |(_, displayed)| displayed.as_ref())
    });
    Ok(json!({
        "id": id, "name": project.name, "goal": project.goal, "coordinator": coordinator,
        "folder": project.local_folders().next().map(|folder| json!({ "cwd": folder.path, "location": folder.location })),
        "tasks": rows.into_iter().map(|row| {
            let task = row.task;
            let mut value = json!({
                "id": task.id, "title": task.title,
                "agent": hisyocode_core::settings_catalog::provider_label(task.launch.provider.as_str()),
                "status": row.status, "statusLabel": row.status.label(),
                "key": row.key, "updatedAt": row.updated_at,
            });
            if task.state == tasks::TaskState::Proposed {
                value["prompt"] = json!(task.prompt);
            }
            value
        }).collect::<Vec<_>>(),
        "deliveryError": board.delivery_error,
    }))
}

fn project_task_activity(task: &Task, sessions: &[Session], live: &[ThreadInfo]) -> TaskActivity {
    let Some(id) = &task.thread else { return TaskActivity::default() };
    let provider = task.launch.provider.as_str();
    let info = live.iter().find(|info| &info.thread_id == id && info.provider.as_str() == provider);
    let native = info.and_then(|info| info.native_session_id.as_deref());
    let runtime_key = ThreadKey::for_runtime(provider, id.as_str());
    let native_key = native.map(|native| ThreadKey::for_runtime(provider, native));
    let session = sessions.iter().find(|session| {
        let key = ThreadKey::of(session);
        key == runtime_key || native_key.as_ref() == Some(&key)
    });
    let status = match (session, info) {
        (Some(session), info) => current_status(session, info),
        (None, Some(info)) => match info.status {
            SessionStatus::WaitingApproval if info.pending_approvals_count > 0 => "waitingApproval",
            SessionStatus::Running | SessionStatus::WaitingApproval => "running",
            SessionStatus::Exited { code: Some(code) } if code != 0 => "failed",
            _ => "none",
        },
        _ => "none",
    };
    TaskActivity {
        key: session.map(ThreadKey::of).or(Some(runtime_key)),
        status: match status {
            "waitingApproval" | "failed" => Some(ThreadActivity::Attention),
            "running" => Some(ThreadActivity::Running),
            _ => None,
        },
        interrupted: session.is_some_and(|session| crate::last_status(session) == "interrupted"),
        starting: false,
        updated_at: session.and_then(|session| session.updated_at),
    }
}

pub(crate) fn project_task(
    home: &Path, body: Value, supervisor: Option<&Supervisor>, desktop: Option<&PhoneSidebar>,
) -> Result<Value, String> {
    #[derive(Deserialize)]
    struct Change {
        pub(super) project: UuidString,
        #[serde(flatten)]
        pub(super) action: Action,
    }

    #[derive(Deserialize)]
    #[serde(tag = "action", rename_all = "camelCase")]
    enum Action {
        Start { id: UuidString },
        Cancel { id: UuidString },
        Close { id: UuidString },
        Retry,
    }

    let _span = hisyocode_core::dlog::slow("phone.projectTask");
    let Change { project, action } = decode(body)?;
    match action {
        Action::Start { id } => tasks::start(
            supervisor.ok_or("起動できません")?, home, &project, tasks::StartTask::Proposed(id),
        ).map(drop).map_err(|error| error.to_string()),
        Action::Cancel { id } => tasks::cancel(home, &project, &id),
        Action::Close { id } => tasks::close(home, &project, &id).map(drop),
        Action::Retry => {
            agent_projects::load(home, &project)?.ok_or("プロジェクトが見つかりません")?;
            desktop.ok_or("報告の再送を開始できませんでした")?.wake_project_runner()
        }
    }?;
    Ok(ok())
}

pub(super) fn phone_options(backend: &impl Backend, home: &Path, body: &Value) -> Result<Value, String> {
    let supervisor = backend.supervisor().ok_or("起動できません")?;
    let prefs = ui_prefs::load(home);
    let launch = body.get("cwd").and_then(Value::as_str).map(|cwd| {
        (
            Path::new(cwd).file_name().and_then(|name| name.to_str()),
            hisyocode_core::providers::defaults::load(home),
            hisyocode_core::providers::model_catalog::snapshot(None).unwrap_or_default(),
            hisyocode_core::project::project_providers::ProjectProviders::load(home),
            prefs.new_thread.as_ref(),
        )
    });
    let location: Location = decode(body.get("location").cloned().unwrap_or_else(|| json!(Location::Native)))?;
    let accounts = account_profiles::AccountHome::for_location(home, &location).ok();
    Ok(json!(supervisor
        .providers()
        .into_iter()
        .filter(|row| matches!(
            row.availability,
            hisyocode_core::agent::Availability::Ready { .. }
        ))
        .filter(|row| launch.as_ref().is_none_or(|(project, _, _, providers, _)| {
            project.is_none_or(|project| providers.is_enabled(project, &row.id.0))
        }))
        .map(|row| {
            let (permissions, permission_labels) = permission_options(&row.id.0);
            let mut option = json!({
                "id": row.id,
                "images": row.capabilities.images,
                "accounts": accounts.as_ref().and_then(|accounts| accounts.names(&row.id.0).ok()).unwrap_or_default(),
                "permissions": permissions,
                "permissionLabels": permission_labels,
            });
            if let Some(mode) = prefs.picked_permission(&row.id.0) {
                option["lastPermission"] = json!(mode);
            }
            if let Some((_, defaults, models, _, recent)) = &launch {
                option["defaults"] = json!(defaults.provider(&row.id.0, models));
                if let Some(choice) = recent.filter(|choice| {
                    choice.provider.as_ref().is_some_and(|provider| provider == &row.id)
                }) {
                    option["recent"] = json!({ "model": choice.model, "effort": choice.effort });
                }
                if row.id.as_str() == "claude" {
                    option["lastAccount"] = json!(account_profiles::last_claude(home, &location));
                } else {
                    option["defaults"]["account"] = json!(account_profiles::launch_choice(
                        home, &row.id.0, &Location::Native,
                    ));
                }
                option["defaultPermission"] = json!(defaults.permission_mode());
            }
            option
        })
        .collect::<Vec<_>>()))
}

// Auto-generated titles are optional metadata in threads.json.
#[derive(Default, Deserialize)]
pub(super) struct GeneratedTitles {
    #[serde(default)]
    pub(super) threads: BTreeMap<ThreadKey, TitleMetadata>,
}

#[derive(Deserialize)]
pub(super) struct TitleMetadata {
    pub(super) generated_title: Option<GeneratedTitle>,
}

#[derive(Deserialize)]
pub(super) struct GeneratedTitle {
    pub(super) title: Option<String>,
}

impl GeneratedTitles {
    pub(super) fn load(home: &Path) -> Self {
        std::fs::read(hisyocode_core::threads::threads_path(home))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub(super) fn get(&self, key: &ThreadKey) -> Option<&str> {
        self.threads
            .get(key)?
            .generated_title
            .as_ref()?
            .title
            .as_deref()
    }
}
