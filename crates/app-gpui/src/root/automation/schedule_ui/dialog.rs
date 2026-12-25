use super::*;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum ScheduleField {
    Name,
    Time,
    Date,
    Model,
    Prompt,
    Conversation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Timing {
    Interval,
    Daily,
    Weekly,
    Once,
}

impl Timing {
    pub(super) const ALL: [(Self, &'static str); 4] = [
        (Self::Interval, "分間隔"),
        (Self::Daily, "毎日"),
        (Self::Weekly, "曜日指定"),
        (Self::Once, "1 回限り"),
    ];
}

pub(super) struct Editor {
    pub(super) id: Option<String>,
    pub(super) name: String,
    pub(super) time: String,
    pub(super) date: String,
    pub(super) timing: Timing,
    pub(super) weekdays: Vec<Weekday>,
    pub(super) ai: bool,
    pub(super) action_id: String,
    pub(super) prompt: String,
    pub(super) provider: ProviderId,
    pub(super) model: String,
    pub(super) permission: PermissionMode,
    pub(super) target_thread: Option<ThreadKey>,
    pub(super) conversation: String,
    pub(super) choosing_thread: bool,
    pub(super) worktree: bool,
    pub(super) catch_up: bool,
}

impl Editor {
    pub(super) fn new(job: Option<&Job>, provider: ProviderId, now: u64, permission: PermissionMode) -> Self {
        let mut editor = Self {
            id: job.map(|job| job.id.clone()),
            name: String::new(),
            time: "30".into(),
            date: hisyocode_core::sys::local_date(now),
            timing: Timing::Interval,
            weekdays: Vec::new(),
            ai: true,
            action_id: String::new(),
            prompt: String::new(),
            permission: schedule_permission(provider.as_str(), permission),
            provider,
            model: String::new(),
            target_thread: None,
            conversation: String::new(),
            choosing_thread: false,
            worktree: false,
            catch_up: false,
        };
        if let Some(job) = job {
            editor.name = job.name.clone().unwrap_or_default();
            editor.catch_up = job.catch_up;
            match job.spec() {
                ScheduleSpec::EveryMinutes { every_mins } => editor.time = every_mins.to_string(),
                ScheduleSpec::Daily { hour, minute } => {
                    editor.timing = Timing::Daily;
                    editor.time = format!("{hour:02}:{minute:02}");
                }
                ScheduleSpec::Weekly {
                    weekdays,
                    hour,
                    minute,
                } => {
                    editor.timing = Timing::Weekly;
                    editor.time = format!("{hour:02}:{minute:02}");
                    editor.weekdays = weekdays;
                }
                ScheduleSpec::Once { at_ms } => {
                    editor.timing = Timing::Once;
                    editor.date = hisyocode_core::sys::local_date(at_ms);
                    editor.time = hisyocode_core::sys::local_clock(at_ms)[..5].into();
                }
            }
            match job.task() {
                TaskKind::Action { action_id } => {
                    editor.ai = false;
                    editor.action_id = action_id;
                }
                TaskKind::Ai {
                    prompt,
                    provider,
                    model,
                    permission,
                    target_thread,
                    worktree,
                } => {
                    editor.prompt = prompt;
                    editor.provider = provider;
                    editor.model = model.unwrap_or_default();
                    editor.permission = schedule_permission(editor.provider.as_str(), permission);
                    editor.target_thread = target_thread;
                    editor.worktree = worktree;
                }
            }
        }
        editor
    }

    pub(super) fn field(&self, field: ScheduleField) -> &String {
        match field {
            ScheduleField::Name => &self.name,
            ScheduleField::Time => &self.time,
            ScheduleField::Date => &self.date,
            ScheduleField::Model => &self.model,
            ScheduleField::Prompt => &self.prompt,
            ScheduleField::Conversation => &self.conversation,
        }
    }

    pub(super) fn set_text(&mut self, field: ScheduleField, value: String) {
        *match field {
            ScheduleField::Name => &mut self.name,
            ScheduleField::Time => &mut self.time,
            ScheduleField::Date => &mut self.date,
            ScheduleField::Model => &mut self.model,
            ScheduleField::Prompt => &mut self.prompt,
            ScheduleField::Conversation => &mut self.conversation,
        } = value;
    }

    pub(super) fn draft(&self, previous: Option<&Job>) -> Result<JobDraft, String> {
        let time_error = "実行日時を確認してください";
        let spec = if self.timing == Timing::Interval {
            ScheduleSpec::EveryMinutes {
                every_mins: self.time.trim().parse().map_err(|_| time_error)?,
            }
        } else {
            let (hour, minute) = self.time.trim().split_once(':').ok_or(time_error)?;
            let hour = hour.parse().map_err(|_| time_error)?;
            let minute = minute.parse().map_err(|_| time_error)?;
            match self.timing {
                Timing::Daily => ScheduleSpec::Daily { hour, minute },
                Timing::Weekly => ScheduleSpec::Weekly {
                    weekdays: Weekday::ALL
                        .into_iter()
                        .filter(|day| self.weekdays.contains(day))
                        .collect(),
                    hour,
                    minute,
                },
                Timing::Once => {
                    // Keep the stored instant when editing other fields, including after a time zone change.
                    let at_ms = match previous.map(Job::spec) {
                        Some(ScheduleSpec::Once { at_ms })
                            if self.date == hisyocode_core::sys::local_date(at_ms)
                                && self.time == hisyocode_core::sys::local_clock(at_ms)[..5] =>
                        {
                            at_ms
                        }
                        _ => schedule::parse_local_datetime(self.date.trim(), hour, minute)
                            .ok_or(time_error)?,
                    };
                    ScheduleSpec::Once { at_ms }
                }
                Timing::Interval => unreachable!(),
            }
        };
        let task = if self.ai {
            if self.prompt.trim().is_empty() {
                return Err("依頼文を入力してください".into());
            }
            if self.provider.0.is_empty() {
                return Err("プロバイダーを選んでください".into());
            }
            if self.choosing_thread {
                return Err("送り先の会話を選んでください".into());
            }
            TaskKind::Ai {
                prompt: self.prompt.trim().into(),
                provider: self.provider.clone(),
                model: optional_text(&self.model),
                permission: self.permission.clone(),
                target_thread: self.target_thread.clone(),
                worktree: self.worktree,
            }
        } else {
            if self.action_id.is_empty() {
                return Err("アクションを選んでください".into());
            }
            TaskKind::Action {
                action_id: self.action_id.clone(),
            }
        };
        Ok(JobDraft {
            name: optional_text(&self.name),
            spec,
            task,
            catch_up: self.catch_up,
        })
    }
}

fn optional_text(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

pub(super) type ScheduleAction = Rc<dyn Fn(&mut RootView) -> Result<(), String>>;

pub(super) enum ScheduleControl {
    Field(ScheduleField),
    Button(gpui::ElementId, ScheduleAction),
}

#[derive(Default)]
pub(in crate::root) struct ScheduleUi {
    pub dialog: Option<ScheduleDialog>,
    pub(super) error: Option<String>,
    pub field: Option<ScheduleField>,
    pub(super) focused_button: Option<gpui::ElementId>,
    pub(super) controls: RefCell<Vec<ScheduleControl>>,
    pub(super) observed_due: std::collections::BTreeMap<PathBuf, std::collections::BTreeMap<String, u64>>,
    pub(super) pending_history: Option<(String, Option<ThreadKey>, Instant)>,
}

pub(in crate::root) struct ScheduleDialog {
    pub(super) project: ProjectDirectory,
    pub(super) root: PathBuf,
    pub(super) jobs: Vec<Job>,
    pub(super) history: Vec<RunRecord>,
    pub(super) actions: Vec<project_actions::ProjectAction>,
    pub(super) editor: Option<Editor>,
    pub(super) return_focus: Focus,
}

impl RootView {
    pub(in crate::root) fn open_schedule_dialog(&mut self) -> Result<(), String> {
        let project = self.action_project()?;
        let root = project_actions::config_root(&project)?;
        let return_focus = if self.settings.open {
            Focus::Settings
        } else if self.palette.open {
            Focus::Composer
        } else {
            self.focus
        };
        let home = self.schedule_home();
        self.schedule_ui.dialog = Some(ScheduleDialog {
            jobs: schedule::load_checked(&home, &root)?.jobs,
            history: schedule::history(&home, &root)?.runs,
            actions: project_actions::load(&root).actions,
            project,
            root,
            editor: None,
            return_focus,
        });
        self.schedule_ui.error = None;
        self.schedule_ui.field = None;
        self.schedule_ui.focused_button = None;
        self.palette.close();
        self.focus = Focus::Settings;
        Ok(())
    }

    pub(in crate::root) fn close_schedule_dialog(&mut self) {
        self.schedule_ui.pending_history = None;
        self.schedule_ui.focused_button = None;
        if let Some(dialog) = self.schedule_ui.dialog.take() {
            self.focus = dialog.return_focus;
        }
        self.schedule_ui.field = None;
        self.schedule_ui.error = None;
    }

    pub(super) fn reload_schedule_dialog(&mut self) -> Result<(), String> {
        let home = self.schedule_home();
        if let Some(dialog) = &mut self.schedule_ui.dialog {
            dialog.jobs = schedule::load_checked(&home, &dialog.root)?.jobs;
            dialog.history = schedule::history(&home, &dialog.root)?.runs;
        }
        Ok(())
    }

    pub(in crate::root) fn schedule_text(&self, field: ScheduleField) -> &str {
        self.schedule_ui
            .dialog
            .as_ref()
            .and_then(|dialog| dialog.editor.as_ref())
            .map_or("", |editor| editor.field(field))
    }

    pub(in crate::root) fn set_schedule_text(&mut self, field: ScheduleField, value: String) {
        if let Some(editor) = self.schedule_editor_mut() {
            editor.set_text(field, value);
        }
    }

    pub(super) fn schedule_editor_mut(&mut self) -> Option<&mut Editor> {
        self.schedule_ui.dialog.as_mut()?.editor.as_mut()
    }

    pub(super) fn edit_schedule(&mut self, id: Option<&str>) {
        let permission = self
            .frame_data()
            .default_permission
            .clone()
            .unwrap_or(PermissionMode::Supervised);
        let provider = self
            .list
            .selected_session()
            .map_or("codex", |session| {
                session_list::runtime_name(&self.active_switch_session(session).agent)
            })
            .to_owned();
        let job = self.schedule_ui.dialog.as_ref().and_then(|dialog| {
            id.and_then(|id| dialog.jobs.iter().find(|job| job.id == id)).cloned()
        });
        let mut editor = Editor::new(
            job.as_ref(),
            ProviderId(provider),
            hisyocode_core::sys::now_ms(),
            permission,
        );
        if let Some(TaskKind::Ai { provider, model, permission, target_thread: Some(anchor), .. }) =
            job.as_ref().map(Job::task)
        {
            let anchor = self.provider_switch.store.resolve_anchor(&anchor);
            let active_key = self.active_switch_key(&anchor);
            let actual = self.pending_provider_switch_for(&anchor).map(|pending| ProviderId(pending.provider.clone()))
                .or_else(|| self.list.index_of(active_key).map(|index| {
                let session = &self.list.sessions[index];
                ProviderId(session_list::runtime_name(&self.active_switch_session(session).agent).to_owned())
            }));
            if let Some(actual) = actual {
                let (model, permission) = schedule_options(Some(&provider), &actual, model, permission);
                editor.provider = actual;
                editor.model = model.unwrap_or_default();
                editor.permission = permission;
            }
        }
        let Some(dialog) = &mut self.schedule_ui.dialog else {
            return;
        };
        dialog.editor = Some(editor);
        self.focus_schedule_field(ScheduleField::Name);
    }

    pub(super) fn save_schedule(&mut self, now: u64) -> Result<(), String> {
        let dialog = self.schedule_ui.dialog.as_ref().ok_or("予定がありません")?;
        let editor = dialog.editor.as_ref().ok_or("予定がありません")?;
        let id = editor.id.as_deref();
        let previous = dialog.jobs.iter().find(|job| Some(job.id.as_str()) == id);
        let draft = editor.draft(previous)?;
        let project = dialog.project.clone();
        let home = self.schedule_home();
        schedule::register_project(
            &home,
            schedule::RegisteredProject {
                cwd: project.cwd.clone(),
                location: project.location.clone(),
            },
        )?;
        schedule::put(&home, &dialog.root, id, draft, now)?;
        self.cancel_schedule_editor();
        self.reload_schedule_dialog()?;
        if self.pending_confirm.is_none() && project_actions::permission(&home, &project)?.is_none()
        {
            self.ask_action_permission(project, None);
        }
        Ok(())
    }

    pub(super) fn cancel_schedule_editor(&mut self) {
        if let Some(dialog) = &mut self.schedule_ui.dialog {
            dialog.editor = None;
        }
        self.schedule_ui.field = None;
        self.schedule_ui.focused_button = None;
        self.schedule_ui.controls.get_mut().clear();
    }

    pub(super) fn schedule_thread_sendable(&self, key: &ThreadKey) -> bool {
        self.local_thread_accepts_send(key)
            && !threads::is_deleted(self.sidebar.store.threads.get(key))
    }

    pub(super) fn choose_schedule_thread(&mut self, key: ThreadKey) -> Result<(), String> {
        let key = self.provider_switch.store.resolve_anchor(&key);
        let active_key = self.active_switch_key(&key);
        if !self.schedule_thread_sendable(&key) || !self.schedule_thread_sendable(active_key) {
            return Err("送り先の会話を開けませんでした".into());
        }
        let session = self
            .list
            .index_of(active_key)
            .map(|index| &self.list.sessions[index])
            .ok_or("送り先の会話を開けませんでした")?;
        let provider = self.pending_provider_switch_for(&key).map(|pending| pending.provider.clone())
            .unwrap_or_else(|| session_list::runtime_name(&self.active_switch_session(session).agent).to_owned());
        if let Some(editor) = self.schedule_editor_mut() {
            if editor.provider.0 != provider {
                let previous = editor.provider.clone();
                let (model, permission) = schedule_options(Some(&previous), &ProviderId(provider.clone()),
                    (!editor.model.is_empty()).then(|| editor.model.clone()), editor.permission.clone());
                editor.provider = ProviderId(provider);
                editor.model = model.unwrap_or_default();
                editor.permission = permission;
            }
            editor.permission = schedule_permission(editor.provider.as_str(), editor.permission.clone());
            editor.target_thread = Some(key);
            editor.choosing_thread = false;
            editor.worktree = false;
        }
        self.schedule_ui.field = None;
        Ok(())
    }

    pub(in crate::root) fn focus_schedule_field(&mut self, field: ScheduleField) {
        self.schedule_ui.field = Some(field);
        self.schedule_ui.focused_button = None;
    }

    pub(in crate::root) fn step_schedule_field(&mut self, backwards: bool) -> bool {
        let controls = self.schedule_ui.controls.get_mut();
        if controls.is_empty() {
            return false;
        }
        let selected = controls.iter().position(|control| match control {
            ScheduleControl::Field(field) => self.schedule_ui.field == Some(*field),
            ScheduleControl::Button(id, _) => self.schedule_ui.focused_button.as_ref() == Some(id),
        });
        let index = selected.map_or_else(
            || if backwards { controls.len() - 1 } else { 0 },
            |index| (index + if backwards { controls.len() - 1 } else { 1 }) % controls.len(),
        );
        match &controls[index] {
            ScheduleControl::Field(field) => {
                self.schedule_ui.field = Some(*field);
                self.schedule_ui.focused_button = None;
            }
            ScheduleControl::Button(id, _) => {
                self.schedule_ui.field = None;
                self.schedule_ui.focused_button = Some(id.clone());
            }
        }
        true
    }

    pub(in crate::root) fn activate_schedule_button(&mut self) -> bool {
        let Some(id) = &self.schedule_ui.focused_button else { return false };
        let action = self.schedule_ui.controls.get_mut().iter().find_map(|control| match control {
            ScheduleControl::Button(button, action) if button == id => Some(action.clone()),
            _ => None,
        });
        if let Some(action) = action {
            self.schedule_ui.error = action(self).err();
            true
        } else {
            false
        }
    }

    pub(in crate::root) fn open_schedule_history_thread(
        &mut self,
        id: &str,
        key: Option<&ThreadKey>,
    ) -> Result<(), String> {
        self.schedule_ui.pending_history = None;
        if !self.try_schedule_history_thread(id, key)? {
            self.schedule_ui.pending_history = Some((
                id.to_owned(),
                key.cloned(),
                Instant::now() + Duration::from_secs(15),
            ));
        }
        Ok(())
    }

    fn try_schedule_history_thread(
        &mut self,
        id: &str,
        key: Option<&ThreadKey>,
    ) -> Result<bool, String> {
        let key = key.cloned().or_else(|| {
            self.list
                .sessions
                .iter()
                .find(|session| session.id.0 == id)
                .map(ThreadKey::of)
        });
        let anchor = key
            .as_ref()
            .map(|key| self.provider_switch.store.resolve_anchor(key));
        for candidate in key.iter().chain(anchor.iter()) {
            if threads::is_deleted(self.sidebar.store.threads.get(candidate)) {
                return Err("会話を開けませんでした".into());
            }
        }
        let key = if let Some(anchor) = anchor
            .as_ref()
            .filter(|anchor| self.list.index_of(anchor).is_some())
        {
            anchor.clone()
        } else {
            let lookup_id = anchor.as_ref()
                .and_then(|key| key.0.split_once('/').map(|(_, id)| id))
                .unwrap_or(id).to_owned();
            let supervisor = self.live.supervisor_handle();
            let home = self.schedule_home();
            let waiting_for_list = self.initial_list_pending();
            if waiting_for_list && self.desktop_services {
                return Ok(false);
            }
            let load = move || {
                let saved = hisyocode_core::events::log_path(&home, &lookup_id).is_ok_and(|path| path.is_file())
                    || hisyocode_core::event_replay::load_meta(&home, &lookup_id).is_some();
                let session = saved.then(|| session_list::load_thread(&home, &lookup_id, supervisor.as_ref()))
                    .flatten()
                    .filter(|session| anchor.as_ref().is_none_or(|key| *key == ThreadKey::of(session)))
                    .or_else(|| {
                        let id = ThreadId(lookup_id);
                        let (provider, params, _) = supervisor.as_ref()?.start_meta(&id)?;
                        let meta = Self::fresh_thread_meta(&id, &provider, &params);
                        let events = supervisor.as_ref()?.events_since(&id, 0).ok();
                        let mut session = hisyocode_core::event_replay::session_from_events(
                            &id.0, Some(&meta), events.as_ref().map_or(&[], |window| window.events.as_slice()),
                        );
                        session.id.0 = id.0;
                        Some(session)
                    });
                (session, anchor)
            };
            let apply = |root: &mut Self, session: Session, anchor: Option<ThreadKey>| -> Result<ThreadKey, String> {
                let found = ThreadKey::of(&session);
                if threads::is_deleted(root.sidebar.store.threads.get(&found))
                    || anchor.as_ref().is_some_and(|anchor| *anchor != found)
                {
                    return Err("会話を開けませんでした".into());
                }
                root.list.upsert_provisional(&found, session);
                Ok(found)
            };
            if self.desktop_services {
                self.manual_command("schedule.history", move || {
                    let (session, anchor) = load();
                    Ok((session.ok_or("会話を開けませんでした")?, anchor))
                }, move |root, (session, anchor)| {
                    let key = apply(root, session, anchor)?;
                    root.try_schedule_history_thread("", Some(&key)).map(drop)
                })?;
                return Ok(true);
            }
            let (session, anchor) = load();
            match session {
                Some(session) => apply(self, session, anchor)?,
                None if waiting_for_list => return Ok(false),
                None => return Err("会話を開けませんでした".into()),
            }
        };
        if !self.apply_deep_link(&DeepLink::Thread(key))? {
            return Ok(false);
        }
        self.close_schedule_dialog();
        self.focus_composer();
        Ok(true)
    }

    pub(in crate::root) fn resolve_schedule_history_thread(&mut self, cx: &mut Context<Self>) {
        let Some((id, key, deadline)) = self.schedule_ui.pending_history.take() else {
            return;
        };
        match self.try_schedule_history_thread(&id, key.as_ref()) {
            Ok(true) => {}
            Ok(false) if Instant::now() < deadline => {
                self.schedule_ui.pending_history = Some((id, key, deadline));
                return;
            }
            Ok(false) => self.schedule_ui.error = Some("会話を開けませんでした".into()),
            Err(error) => self.schedule_ui.error = Some(error),
        }
        cx.notify();
    }
}

pub(super) fn date_time(at: u64) -> String {
    format!(
        "{} {}",
        hisyocode_core::sys::local_date(at),
        &hisyocode_core::sys::local_clock(at)[..5]
    )
}

pub(super) fn schedule_row() -> Div {
    div().flex().items_center().flex_wrap().gap_2()
}
