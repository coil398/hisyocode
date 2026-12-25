use std::path::Path;

use gpui::AnyElement;
use crate::settings::control_button;
use hisyocode_core::{
    agent::ProjectLaunch,
    agent_projects::{self, AgentProject, Member, ProjectFolder, tasks::{self, Board}},
    work_split::UuidString,
};

use super::*;
use crate::{theme, ui};

const GROUP_PREFIX: &str = "agent-project:";
pub(super) const REMOVE_CONFIRM: &str = "agentProject.remove";
pub(super) const PROJECTS_SECTION: &str = "agent-projects";

pub(super) fn is_group(section: &str) -> bool {
    section.starts_with(GROUP_PREFIX)
}

pub(super) fn group_project_id(section: &str) -> Option<UuidString> {
    UuidString::try_from(section.strip_prefix(GROUP_PREFIX)?.to_owned()).ok()
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Projects {
    pub(super) entries: Vec<AgentProject>,
    members: BTreeMap<ThreadKey, Member>,
    boards: BTreeMap<UuidString, Board>,
}

impl Projects {
    pub(super) fn load(home: &Path) -> Result<Self, String> {
        let mut entries = agent_projects::list(home)?;
        entries.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        let boards = entries.iter().map(|project| {
            tasks::load(home, &project.id).map(|board| (project.id.clone(), board))
        }).collect::<Result<_, _>>()?;
        Ok(Self { entries, members: agent_projects::members(home)?, boards })
    }

    pub(super) fn board(&self, id: &UuidString) -> Option<&Board> {
        self.boards.get(id)
    }

    pub(super) fn coordinator_project(&self, key: &ThreadKey) -> Option<&UuidString> {
        self.boards.iter().find_map(|(id, board)| (board.coordinator.as_ref() == Some(key)).then_some(id))
    }

    pub(super) fn get(&self, id: &UuidString) -> Option<&AgentProject> {
        self.entries.iter().find(|project| &project.id == id)
    }

    pub(super) fn group(project: &AgentProject) -> (String, String) {
        (format!("{GROUP_PREFIX}{}", project.id), project.name.clone())
    }

    pub(super) fn assigned_threads(&self) -> impl Iterator<Item = &ThreadKey> {
        let projects: BTreeSet<_> = self.entries.iter().map(|project| &project.id).collect();
        self.members.iter().filter_map(move |(key, member)| {
            member.project.as_ref().filter(|id| projects.contains(*id)).map(|_| key)
        })
    }

    pub(super) fn project_of(&self, key: &ThreadKey) -> Option<&AgentProject> {
        self.get(self.members.get(key)?.project.as_ref()?)
    }
}

pub(super) struct FreshProjectOption {
    pub(super) project: Option<UuidString>,
    pub(super) coordinator: bool,
    pub(super) label: String,
    pub(super) selected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Name,
    Goal,
    Instructions,
}

pub(super) struct ProjectEditor {
    pub(super) field: Field,
    id: Option<UuidString>,
    memory_count: usize,
    confirm_tasks: bool,
    pub(super) confirm_tasks_focused: bool,
    pub(super) assignments_focused: bool,
    name: String,
    goal: String,
    instructions: String,
    folders: Vec<ProjectFolder>,
    pub(super) location: Location,
    error: Option<String>,
}

impl ProjectEditor {
    pub(super) fn text(&self, field: Field) -> &str {
        match field {
            Field::Name => &self.name,
            Field::Goal => &self.goal,
            Field::Instructions => &self.instructions,
        }
    }

    pub(super) fn set_text(&mut self, field: Field, text: String) {
        *match field {
            Field::Name => &mut self.name,
            Field::Goal => &mut self.goal,
            Field::Instructions => &mut self.instructions,
        } = text;
    }
}

impl RootView {
    pub(super) fn apply_agent_projects(&mut self, projects: Result<Projects, String>) {
        match projects {
            Ok(projects) => {
                if self.project_board.as_ref().is_some_and(|dialog| projects.get(&dialog.project).is_none()) {
                    self.project_board = None;
                }
                if self.project_thread_picker.as_ref().is_some_and(|dialog| projects.get(&dialog.project).is_none()) {
                    self.close_project_thread_picker();
                }
                self.agent_projects = Arc::new(projects);
            }
            Err(error) => hisyocode_core::dlog::err("agent_projects.load_ui", &error),
        }
    }

    pub(super) fn reload_agent_projects(&mut self) {
        self.agent_projects_revision += 1;
        self.apply_agent_projects(Projects::load(&self.refresh_home()));
    }

    pub(super) fn edit_agent_project(&mut self, id: Option<UuidString>) {
        self.close_overlays();
        self.reset_agent_project_input();
        let project = id.as_ref().and_then(|id| self.agent_projects.get(id));
        let memory_count = id.as_ref()
            .and_then(|id| agent_projects::memory::load(&self.refresh_home(), id).ok())
            .map_or(0, |memory| memory.notes.len());
        self.project_editor = Some(ProjectEditor {
            field: Field::Name,
            id,
            memory_count,
            confirm_tasks: project.is_some_and(|project| project.confirm_tasks),
            confirm_tasks_focused: false,
            assignments_focused: false,
            name: project.map_or_else(String::new, |project| project.name.clone()),
            goal: project.map_or_else(String::new, |project| project.goal.clone()),
            instructions: project.map_or_else(String::new, |project| project.instructions.clone()),
            folders: project.map_or_else(Vec::new, |project| project.folders.clone()),
            location: Location::Native,
            error: None,
        });
        self.focus = Focus::Composer;
    }

    pub(super) fn set_project_memory_count(&mut self, project: &UuidString, count: usize) {
        if let Some(editor) = self.project_editor.as_mut().filter(|editor| editor.id.as_ref() == Some(project)) {
            editor.memory_count = count;
        }
    }

    fn save_agent_project(&mut self) -> Result<(), String> {
        let Some(editor) = &self.project_editor else { return Ok(()) };
        let mut name = editor.name.trim().to_owned();
        if name.is_empty() {
            name = editor.folders.first().map(|folder| workspaces::folder_name(&folder.path))
                .ok_or_else(|| self.label("名前を入力してください").to_owned())?;
        }
        let home = self.refresh_home();
        let goal = editor.goal.clone();
        let instructions = editor.instructions.clone();
        let folders = editor.folders.clone();
        let confirm_tasks = editor.confirm_tasks;
        let saved = match &editor.id {
            Some(id) => agent_projects::update(&home, id, |project| {
                project.name = name;
                project.goal = goal;
                project.instructions = instructions;
                project.folders = folders;
                project.confirm_tasks = confirm_tasks;
            }),
            None => agent_projects::create(&home, name, goal, instructions, folders),
        }?;
        hisyocode_core::dlog::kv("agent_projects.saved", &[("project", &saved.id.to_string())]);
        self.reload_agent_projects();
        self.close_project_editor();
        Ok(())
    }

    fn submit_project_editor(&mut self) {
        if let Err(error) = self.save_agent_project() {
            hisyocode_core::dlog::err("agent_projects.save_ui", &error);
            if let Some(editor) = &mut self.project_editor { editor.error = Some(error); }
        }
    }

    fn close_project_editor(&mut self) {
        self.project_editor = None;
        self.focus_composer();
    }

    fn request_project_remove(&mut self) {
        self.focus_composer();
        self.pending_confirm = Some(PendingConfirm {
            command: REMOVE_CONFIRM.into(),
            title: self.label("プロジェクトを削除").into(),
            detail: self.label("プロジェクトの指示・記憶・設定を消します。スレッドは残ります。").into(),
            thread_keys: Vec::new(),
        });
    }

    pub(super) fn confirm_project_remove(&mut self) -> Result<(), String> {
        let Some(id) = self.project_editor.as_ref().and_then(|editor| editor.id.clone()) else {
            return Ok(());
        };
        if let Err(error) = agent_projects::remove(&self.refresh_home(), &id) {
            if let Some(editor) = &mut self.project_editor { editor.error = Some(error.clone()); }
            return Err(error);
        }
        hisyocode_core::dlog::kv("agent_projects.removed", &[("project", &id.to_string())]);
        if self.new_thread.project.as_ref() == Some(&id) {
            self.select_fresh_project(None, false);
        }
        self.reload_agent_projects();
        self.close_project_editor();
        Ok(())
    }

    pub(super) fn project_editor_key(&mut self, stroke: &str) -> bool {
        if self.project_editor.is_none() || self.composer_menu.is_some() || self.pending_confirm.is_some() {
            return false;
        }
        match stroke {
            "escape" => self.close_project_editor(),
            "tab" | "shift-tab" => {
                self.keyboard_navigation = true;
                let editor = self.project_editor.as_mut().unwrap();
                if editor.assignments_focused {
                    editor.assignments_focused = false;
                    editor.confirm_tasks_focused = stroke == "tab";
                    editor.field = Field::Instructions;
                    return true;
                }
                match (editor.confirm_tasks_focused, editor.field, stroke) {
                    (true, _, "tab") => {
                        editor.field = Field::Name;
                        editor.confirm_tasks_focused = false;
                        return true;
                    }
                    (true, _, _) => {
                        editor.confirm_tasks_focused = false;
                        editor.assignments_focused = true;
                        return true;
                    }
                    (false, Field::Instructions, "tab") if editor.id.is_some() => {
                        editor.assignments_focused = true;
                        return true;
                    }
                    (false, Field::Name, "shift-tab") if editor.id.is_some() => {
                        editor.confirm_tasks_focused = true;
                        return true;
                    }
                    _ => {}
                }
                editor.field = match (editor.field, stroke) {
                    (Field::Name, "tab") | (Field::Instructions, "shift-tab") => Field::Goal,
                    (Field::Goal, "tab") | (Field::Name, "shift-tab") => Field::Instructions,
                    _ => Field::Name,
                };
            }
            "enter" | "space" if self.project_editor.as_ref().is_some_and(|editor| editor.assignments_focused) => {
                if let Some(id) = self.project_editor.as_ref().and_then(|editor| editor.id.clone()) {
                    self.open_project_assignments(id);
                }
            }
            "enter" | "space" if self.project_editor.as_ref().is_some_and(|editor| editor.confirm_tasks_focused) => {
                let editor = self.project_editor.as_mut().unwrap();
                editor.confirm_tasks = !editor.confirm_tasks;
            }
            "enter" if self.input_target() != Some(InputField::AgentProject(Field::Instructions)) => {
                self.submit_project_editor();
            }
            _ => return false,
        }
        true
    }

    pub(super) fn folder_editor_open(&self) -> bool {
        self.workspace_editor.is_some() || self.project_editor.is_some()
    }

    pub(super) fn select_folder_editor_location(&mut self, remote: Option<String>, location: Location) {
        if let Some(editor) = &mut self.project_editor {
            editor.location = location;
            self.focus_composer();
        } else if let Some(editor) = &mut self.workspace_editor {
            let draft = &mut editor.draft;
            if draft.remote != remote || draft.location != location {
                draft.remote = remote;
                draft.location = location;
                draft.folder.clear();
                draft.additional_folders.clear();
            }
            self.focus_composer();
        } else {
            self.set_fresh_location(remote, location);
        }
    }

    pub(super) fn apply_project_folder(&mut self, location: Location, path: String) {
        if let Some(editor) = &mut self.project_editor {
            if !editor.folders.iter().any(|folder| {
                folder.location == location && hisyocode_core::workspaces::same_folder(&folder.path, &path, &location)
            }) {
                editor.folders.push(ProjectFolder { location, remote: None, path });
            }
            self.focus_composer();
        }
    }

    pub(super) fn fresh_project_launch(&self) -> Option<ProjectLaunch> {
        if self.new_thread.remote.is_some() { return None; }
        let project = self.agent_projects.get(self.new_thread.project.as_ref()?)?;
        Some(ProjectLaunch {
            id: project.id.to_string(), instructions: None,
            coordinator: !self.new_thread.ordinary && self.needs_coordinator(&project.id),
        })
    }

    /// 開ける調整役がいない。起動中と、一覧を読み込む前の調整役は「いる」とみなす。
    fn needs_coordinator(&self, project: &UuidString) -> bool {
        let board = self.agent_projects.board(project);
        !(board.is_some_and(|board| self.board_coordinator(board).is_some()
                || self.initial_list_pending() && board.coordinator.is_some())
            || self.fresh_launches.values().any(|launch| launch.starting_coordinator(project)))
    }

    /// 新しいスレッドで選べるプロジェクト。調整役がいなければ、調整役と普通のスレッドを並べる。
    pub(super) fn fresh_project_options(&self) -> Vec<FreshProjectOption> {
        let chosen = self.fresh_project_launch();
        let mut options = vec![FreshProjectOption {
            project: None, coordinator: false, label: self.label("なし").to_owned(), selected: chosen.is_none(),
        }];
        for project in &self.agent_projects.entries {
            let roles: &[_] = if self.needs_coordinator(&project.id) {
                &[(true, Some("調整役")), (false, Some("普通のスレッド"))]
            } else {
                &[(false, None)]
            };
            options.extend(roles.iter().map(|&(coordinator, role)| FreshProjectOption {
                project: Some(project.id.clone()),
                coordinator,
                label: role.map_or_else(|| project.name.clone(), |role| format!("{}・{}", project.name, self.label(role))),
                selected: chosen.as_ref().is_some_and(|chosen| {
                    chosen.id == project.id.to_string() && chosen.coordinator == coordinator
                }),
            }));
        }
        options
    }

    /// メニューで選んだスレッドが、いま入っているプロジェクト。
    pub(super) fn thread_agent_project(&self, key: &ThreadKey) -> Option<&AgentProject> {
        let active = self.active_switch_key(key);
        self.agent_projects.project_of(active)
            .or_else(|| self.sidebar_session(active).and_then(|session| {
                self.live.thread_info(&session.id.0)
                    .and_then(|info| self.agent_projects.project_of(&ThreadKey::of_agent(info)))
            }))
            .or_else(|| self.agent_projects.project_of(key))
    }

    pub(super) fn can_become_coordinator(&self, key: &ThreadKey) -> bool {
        self.sidebar_session(key).is_some_and(|session| session.parent.is_none())
            && self.thread_agent_project(key).is_some_and(|project| self.coordinated_project(key) != Some(&project.id))
    }

    /// 既存のスレッドをプロジェクトの調整役にして、前に始めたスレッドを一覧でその下に並べる。
    pub(super) fn make_coordinator(&mut self, key: &ThreadKey) -> Result<(), String> {
        let project = self.thread_agent_project(key).ok_or("プロジェクトに入っていません")?.id.clone();
        let anchor = self.thread_anchor(key);
        let active = self.active_switch_key(&anchor).clone();
        let segments: Vec<_> = self.provider_switch.store.chains.get(&anchor)
            .map_or_else(|| vec![anchor.clone()], |chain| chain.segments.iter().map(|segment| segment.key.clone()).collect());
        let live = self.sidebar_session(&active).and_then(|session| self.live.thread_info(&session.id.0)).map(ThreadKey::of_agent);
        let keys = self.thread_project_keys(key);
        let home = self.refresh_home();
        self.sidebar_context = None;
        self.thread_actions_open = false;
        self.thread_submenu = None;
        self.serial_command("project.coordinate", move || {
            use hisyocode_core::{agent::launch, agent_projects::tasks, event_replay};

            let owned = |key: &ThreadKey| {
                let (_, id) = key.0.split_once('/')?;
                event_replay::thread_id_for(&home, id)
            };
            let coordinator = live.or_else(|| {
                let (provider, _) = active.0.split_once('/')?;
                Some(ThreadKey(format!("{provider}/{}", owned(&active)?)))
            }).unwrap_or(active);
            agent_projects::set_projects(&home, &keys, Some(project.clone()))?;
            tasks::set_coordinator(&home, &project, coordinator.clone())?;
            let mut histories: Vec<_> = segments.iter().filter_map(owned).collect();
            histories.extend(coordinator.0.split_once('/').map(|(_, id)| id.to_owned()));
            histories.sort_unstable();
            histories.dedup();
            // 役割はもう保存した。過去のスレッドを集められなくても、調整役にはなっている。
            if let Err(error) = launch::restore_launched(&home, &histories, &coordinator) {
                hisyocode_core::dlog::err("thread.launched_by_restored", &format!("thread={} {error}", coordinator.0));
            }
            Ok(())
        }, |root, result| {
            root.reload_agent_projects();
            root.sidebar.absorb_disk();
            result?;
            root.fill.note("調整役にしました");
            Ok(())
        })
    }

    pub(super) fn thread_project_keys(&self, key: &ThreadKey) -> Vec<ThreadKey> {
        let home = self.refresh_home();
        let anchor = self.thread_anchor(key);
        let active = self.active_switch_key(&anchor);
        let mut keys = vec![anchor.clone(), active.clone()];
        for key in [&anchor, active] {
            if let Some(session) = self.sidebar_session(key) {
                if let Some(info) = self.live.thread_info(&session.id.0) {
                    keys.push(ThreadKey::of_agent(info));
                    if let Some(native) = &info.native_session_id {
                        keys.push(ThreadKey::with_id(session, native));
                    }
                } else if let Some(owned) = hisyocode_core::event_replay::thread_id_for(&home, &session.id.0) {
                    keys.push(ThreadKey::with_id(session, &owned));
                    if let Some(native) = hisyocode_core::event_replay::native_session_id(&home, &owned) {
                        keys.push(ThreadKey::with_id(session, &native));
                    }
                }
            }
        }
        keys.sort();
        keys.dedup();
        keys
    }

    pub(super) fn set_thread_project(&mut self, key: &ThreadKey, project: Option<UuidString>) -> Result<(), String> {
        self.set_threads_project(std::slice::from_ref(key), project)?;
        self.sidebar_context = None;
        self.thread_actions_open = false;
        self.thread_submenu = None;
        Ok(())
    }

    pub(super) fn set_threads_project(&mut self, threads: &[ThreadKey], project: Option<UuidString>) -> Result<(), String> {
        let started = std::time::Instant::now();
        let mut keys: Vec<_> = threads.iter().flat_map(|key| self.thread_project_keys(key)).collect();
        keys.sort_unstable();
        keys.dedup();
        agent_projects::set_projects(&self.refresh_home(), &keys, project.clone())?;
        for key in &keys {
            if let Some(launch) = self.fresh_launches.get_mut(key) { launch.project.clone_from(&project); }
        }
        hisyocode_core::dlog::kv("agent_projects.membership", &[
            ("project", project.as_ref().map_or_else(String::new, ToString::to_string).as_str()),
            ("threads", &threads.len().to_string()),
            ("keys", &keys.len().to_string()),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        self.reload_agent_projects();
        Ok(())
    }

    pub(super) fn render_project_editor(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = self.project_editor.as_ref()?;
        let theme = Theme::current();
        let browsing = self.composer_menu == Some(ComposerMenu::Folder);
        let viewport = window.viewport_size();
        let height = viewport.height * 0.92;
        let title = self.label(if editor.id.is_some() { "プロジェクトを編集" } else { "プロジェクトを追加" });
        let field = |field: Field, label: &'static str, cx: &mut Context<Self>| {
            let input = InputField::AgentProject(field);
            let id = match field {
                Field::Name => "project-name",
                Field::Goal => "project-goal",
                Field::Instructions => "project-instructions",
            };
            div().flex().flex_col().flex_shrink_0().gap_1()
                .child(div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(self.label(label)))
                .child(ui::input_shell(id, self.input_target() == Some(input), true, theme)
                    .debug_selector(move || id.into())
                    .px(theme::SP_2).py(theme::SP_1)
                    .child(input_field(&self.text_input, input, editor.text(field), "", cx)))
        };
        Some(div().id("project-editor").absolute().inset_0().occlude()
            .flex().justify_center().items_center()
            .child(ui::scrim("project-scrim-motion", theme).absolute().inset_0())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                if root.composer_menu.is_some() { root.focus_composer(); }
                else { root.close_project_editor(); }
                cx.notify();
            }))
            .child(ui::surface_motion("project-editor-motion", ui::modal_surface(theme)
                .id("project-editor-panel").debug_selector(|| "project-editor-panel".into()).occlude()
                .flex().flex_col().gap_3().w(theme::DIALOG_W).max_w(viewport.width * 0.94)
                .max_h(height).overflow_y_scroll()
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(div().flex_shrink_0().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                .child(field(Field::Name, "名前", cx))
                .child(field(Field::Goal, "目的", cx))
                .child(field(Field::Instructions, "指示", cx))
                .child(div().flex_shrink_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                    .child(self.label("次の依頼から新しい指示が届きます")))
                .child(div().flex().flex_col().flex_shrink_0().gap_1()
                    .child(div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(self.label("フォルダ")))
                    .children(editor.folders.iter().enumerate().map(|(index, folder)| {
                        let caption = format!("{} · {}", i18n::ui_label_str(self.fill.prefs.language, &crate::live::location_label(&folder.location)), workspaces::folder_name(&folder.path));
                        div().flex().items_center().gap_2()
                            .child(div().id(("project-folder-name", index)).flex_1().min_w_0()
                                .tooltip(theme::tooltip(folder.path.clone())).child(theme::single_line(caption)))
                            .child(ui::icon_close_button(("project-folder-remove", index), self.label("フォルダを外す"), theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if let Some(editor) = &mut root.project_editor { editor.folders.remove(index); }
                                    cx.notify();
                                })))
                    }))
                    .child(div().relative().flex().gap_2()
                        .child(toolbar_button("project-location", &i18n::ui_label_str(self.fill.prefs.language, &crate::live::location_label(&editor.location)), self.label("場所を選ぶ"), theme)
                            .child(ui::icon(Icon::ChevronDown, theme::SP_3, theme.fg[1]))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.toggle_composer_menu(ComposerMenu::Location);
                                cx.notify();
                            })))
                        .child(control_button("project-folder-add", self.label("フォルダを追加"), false, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                let folder = root.project_editor.as_ref().and_then(|editor| editor.folders.iter()
                                    .rev().find(|folder| folder.location == editor.location))
                                    .map_or_else(String::new, |folder| folder.path.clone());
                                root.start_folder_picker(folder);
                                cx.notify();
                            })))
                        .when(self.composer_menu == Some(ComposerMenu::Location), |row| {
                            row.child(self.render_location_picker(gpui::Corner::TopLeft, cx))
                        })))
                .when(editor.id.is_some(), |panel| panel.child(
                    div().flex().items_center().gap_2().flex_shrink_0()
                        .child(div().flex_1().min_w_0()
                            .child(div().text_size(theme::TEXT_SM).child(self.label("仕事を始める前に確認")))
                            .child(div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                                .child(self.label("調整役が分けた仕事を、状況の画面で開始するまで待たせます"))))
                        .child(ui::toggle_switch("project-confirm-tasks", self.label("仕事を始める前に確認"), editor.confirm_tasks, theme)
                            .when(editor.confirm_tasks_focused, |toggle| toggle.border_color(rgb(theme.ring)))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                if let Some(editor) = &mut root.project_editor {
                                    editor.confirm_tasks = !editor.confirm_tasks;
                                }
                                cx.notify();
                            })))))
                .when(browsing, |panel| panel.child(self.render_folder_browser("project-folder-browser", Some(height * 0.55), theme, cx)))
                .when_some(editor.error.as_ref(), |panel, error| panel.child(ui::error_banner_shell(theme).child(error.clone())))
                .child(div().flex().flex_wrap().flex_shrink_0().items_center().gap_2().justify_end()
                    .when_some(editor.id.clone(), |row, id| {
                        let label = self.label("記憶");
                        let caption = if editor.memory_count == 0 { label.to_owned() } else {
                            format!("{label} ({})", editor.memory_count)
                        };
                        let memory_project = id.clone();
                        row.child(control_button("project-memory-open", caption, false, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.open_project_memory(memory_project.clone());
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))
                            .child(control_button("project-assignments-open", self.label("担当とアカウント"), false, theme)
                                .when(editor.assignments_focused && self.keyboard_navigation, |button| button.border_color(rgb(theme.ring)))
                                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                    root.open_project_assignments(id.clone());
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                })))
                    })
                    .when(editor.id.is_some(), |row| row.child(control_button("project-remove", self.label("削除"), false, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.request_project_remove(); cx.notify(); }))))
                    .child(control_button("project-cancel", self.label("キャンセル"), false, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.close_project_editor(); cx.notify(); })))
                    .child(control_button("project-save", self.label("保存"), true, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.submit_project_editor(); cx.notify(); })))),
                theme::MOTION_BASE, theme::MOTION_SHIFT))
            .into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::FakeScript;

    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    fn click(cx: &mut gpui::VisualTestContext, id: &'static str) {
        draw(cx);
        let bounds = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}"));
        cx.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::default());
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    }

    #[gpui::test]
    fn project_sidebar_and_editor_create_update_and_delete(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.path().to_owned());
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        draw(cx);
        assert!(cx.debug_bounds("projects-heading").unwrap().bottom() <= cx.debug_bounds("workspace-heading").unwrap().top());
        click(cx, "project-create");
        click(cx, "project-save");
        view.read_with(cx, |root, _| {
            assert_eq!(root.project_editor.as_ref().unwrap().error.as_deref(), Some(root.label("名前を入力してください")));
        });
        click(cx, "project-name");
        cx.simulate_input("Release");
        click(cx, "project-goal");
        cx.simulate_input("Ship");
        click(cx, "project-instructions");
        cx.simulate_keystrokes("a enter b");
        click(cx, "project-save");
        let [created]: [AgentProject; 1] = agent_projects::list(home.path()).unwrap().try_into().unwrap();
        assert_eq!((&*created.name, &*created.goal, &*created.instructions), ("Release", "Ship", "a\nb"));
        assert!(created.folders.is_empty());
        view.read_with(cx, |root, _| {
            let (group, _) = Projects::group(&created);
            assert!(root.sidebar_sections().iter().any(|(id, name, keys)| id == &group && name == "Release" && keys.is_empty()));
        });
        view.update(cx, |root, cx| {
            root.edit_agent_project(Some(created.id.clone()));
            root.start_folder_picker(String::new());
            root.select_browser_folder(home.path().to_string_lossy().into_owned());
            cx.notify();
        });
        click(cx, "project-save");
        let saved = agent_projects::load(home.path(), &created.id).unwrap().unwrap();
        assert_eq!(saved.folders[0].path, home.path().to_string_lossy());
        view.update(cx, |root, cx| {
            root.edit_agent_project(Some(created.id.clone()));
            cx.notify();
        });
        click(cx, "project-remove");
        cx.simulate_keystrokes("enter");
        assert!(agent_projects::load(home.path(), &created.id).unwrap().is_some());
        click(cx, "confirm-yes");
        assert!(agent_projects::list(home.path()).unwrap().is_empty());
    }

    #[gpui::test]
    fn project_thread_picker_orders_available_threads_and_adds_two(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(
            home.path(), "Release".into(), String::new(), String::new(),
            vec![ProjectFolder { location: Location::Native, remote: None, path: "/work/release".into() }],
        ).unwrap();
        let other = agent_projects::create(home.path(), "Other".into(), String::new(), String::new(), vec![]).unwrap();
        let (group, _) = Projects::group(&project);
        let session = |id, title, folder, at| {
            let mut session = super::super::tests::session(id, title, TurnStatus::Completed);
            session.cwd = Some(PathBuf::from(folder));
            session.updated_at = Some(at);
            session
        };
        let newer = session("newer", "Newer", "/work/release/src", 2000);
        let older = session("older", "Older", "/work/release", 1000);
        let outside = session("outside", "Outside", "/work/release-other", 3000);
        let assigned = session("assigned", "Assigned", "/work/release", 4000);
        let archived = session("archived", "Archived", "/work/release", 5000);
        let deleted = session("deleted", "Deleted", "/work/release", 6000);
        let mut child = session("child", "Child", "/work/release", 7000);
        child.parent = Some(newer.id.clone());
        let (newer_key, outside_key, assigned_key) = (ThreadKey::of(&newer), ThreadKey::of(&outside), ThreadKey::of(&assigned));
        agent_projects::set_project(home.path(), &assigned_key, Some(other.id.clone())).unwrap();
        hisyocode_core::event_replay::append(home.path(), &hisyocode_core::agent::ThreadEvent {
            thread_id: ThreadId("newer".into()),
            seq: 1,
            at_ms: 2000,
            event: hisyocode_core::agent::AgentEvent::Started {
                native_session_id: "native-newer".into(),
                model: "model".into(),
            },
        }).unwrap();
        let archived_key = ThreadKey::of(&archived);
        let deleted_key = ThreadKey::of(&deleted);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![outside, older, assigned, archived, deleted, child, newer]);
            root.refresh.home = Some(home.path().to_owned());
            root.sidebar.store.threads.entry(archived_key).or_default().placement = threads::Placement::Archived { at: 5000 };
            root.sidebar.store.threads.entry(deleted_key).or_default().placement = threads::Placement::Deleted { at: 6000 };
            root.reload_agent_projects();
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        draw(cx);
        let heading = cx.debug_bounds(format!("section-{group}").leak()).unwrap().center();
        cx.simulate_mouse_down(heading, gpui::MouseButton::Right, gpui::Modifiers::default());
        click(cx, "project-add-threads-menu");
        draw(cx);
        let row = |cx: &mut gpui::VisualTestContext, id| cx.debug_bounds(id).unwrap();
        assert!(row(cx, "project-thread-row-codex/newer").top() < row(cx, "project-thread-row-codex/older").top());
        let outside_top = row(cx, "project-thread-row-codex/outside").top();
        assert!(row(cx, "project-thread-row-codex/older").top() < outside_top);
        for id in ["assigned", "archived", "deleted", "child"] {
            assert!(cx.debug_bounds(format!("project-thread-row-codex/{id}").leak()).is_none());
        }
        click(cx, "project-thread-add");
        assert_eq!(agent_projects::project_of(home.path(), &newer_key).unwrap(), None);
        cx.simulate_keystrokes("enter tab space");
        click(cx, "project-thread-query");
        draw(cx);
        view.read_with(cx, |root, _| assert_eq!(root.input_target(), Some(InputField::ProjectThreadQuery)));
        cx.simulate_input("release-other");
        draw(cx);
        view.read_with(cx, |root, _| assert_eq!(root.project_thread_picker.as_ref().unwrap().query, "release-other"));
        assert!(row(cx, "project-thread-row-codex/outside").top() < outside_top);
        cx.simulate_keystrokes("down space tab tab enter");

        for key in [newer_key, outside_key, ThreadKey("codex/native-newer".into())] {
            assert_eq!(agent_projects::project_of(home.path(), &key).unwrap(), Some(project.id.clone()), "{key:?}");
        }
        assert_eq!(agent_projects::project_of(home.path(), &assigned_key).unwrap(), Some(other.id));
        view.read_with(cx, |root, _| {
            assert!(root.project_thread_picker.is_none());
            assert_eq!(
                root.sidebar.visible_toast().unwrap().message,
                i18n::project_threads_added(root.fill.prefs.language, 2),
            );
        });
    }

    #[gpui::test]
    fn project_thread_menu_moves_the_switched_row_and_its_child(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home.path(), "Release".into(), String::new(), String::new(), vec![]).unwrap();
        let (group, _) = Projects::group(&project);
        hisyocode_core::event_replay::append(home.path(), &hisyocode_core::agent::ThreadEvent {
            thread_id: ThreadId("segment".into()),
            seq: 1,
            at_ms: 1,
            event: hisyocode_core::agent::AgentEvent::Started {
                native_session_id: "native-segment".into(),
                model: "model".into(),
            },
        }).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut parent = super::super::tests::session("parent", "Parent", TurnStatus::Running);
            let mut child = super::super::tests::session("child", "Child", TurnStatus::Running);
            let mut segment = super::super::tests::session("segment", "Segment", TurnStatus::Running);
            segment.agent = AgentKind::Claude;
            parent.cwd = Some(home.path().to_owned());
            child.parent = Some(parent.id.clone());
            let anchor = ThreadKey::of(&parent);
            let active = ThreadKey::of(&segment);
            let mut root = RootView::with_sessions(vec![parent, child, segment]);
            root.refresh.home = Some(home.path().to_owned());
            root.term_base = Some(home.path().to_owned());
            root.live = LivePanel::fake(FakeScript::new("native"));
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Workspace".into(), folder: home.path().to_string_lossy().into_owned(), ..Default::default()
            });
            root.provider_switch.store.chains.insert(anchor.clone(), SwitchChain {
                anchor: anchor.clone(),
                segments: vec![
                    SwitchSegment { key: anchor.clone(), provider: "codex".into(), model: None, started_at: None },
                    SwitchSegment { key: active.clone(), provider: "claude".into(), model: None, started_at: None },
                ],
                pending: None,
            });
            hisyocode_core::provider_switch::save(home.path(), &root.provider_switch.store).unwrap();
            root.list.select(0);
            root.sync_provider_switch(None);
            root.reload_agent_projects();
            root
        });
        cx.simulate_resize(gpui::size(px(1280.), px(900.)));
        click(cx, "thread-actions");
        click(cx, "thread-menu-project");
        click(cx, "thread-project-option-1");
        view.read_with(cx, |root, _| {
            assert_eq!(root.displayed_key(), Some(ThreadKey("codex/parent".into())));
            assert!(root.last_error.is_none(), "{:?}", root.last_error);
            assert!(!root.thread_actions_open, "project choice should close the thread menu");
        });
        for key in ["codex/parent", "claude/segment", "claude/native-segment"] {
            assert_eq!(agent_projects::project_of(home.path(), &ThreadKey(key.into())).unwrap(), Some(project.id.clone()), "{key}");
        }
        view.update(cx, |root, cx| {
            let parent = ThreadKey("codex/parent".into());
            let child = ThreadKey("codex/child".into());
            let (sections, parents, _) = root.sidebar_layout();
            assert_eq!(parents.get(&child), Some(&parent));
            for key in [parent, child] {
                let ids: Vec<_> = sections.iter().filter(|(_, _, keys)| keys.contains(&key))
                    .map(|(id, _, _)| id.as_str()).collect();
                assert_eq!(ids.len(), 1);
                assert!(ids[0].starts_with(&group));
            }
            root.workspaces.grouped = Some(false);
            assert!(root.sidebar_sections().iter().any(|(id, _, keys)| id.starts_with(&group) && !keys.is_empty()));
            cx.notify();
        });
        draw(cx);
        let row = cx.debug_bounds("thread-codex/parent").unwrap().center();
        cx.simulate_mouse_down(row, gpui::MouseButton::Right, gpui::Modifiers::default());
        click(cx, "thread-menu-project");
        click(cx, "thread-project-option-0");
        for key in ["codex/parent", "claude/segment", "claude/native-segment"] {
            assert_eq!(agent_projects::project_of(home.path(), &ThreadKey(key.into())).unwrap(), None);
        }
        assert!(!view.read_with(cx, |root, _| root.sidebar_sections().iter()
            .any(|(id, _, keys)| id.starts_with(&group) && !keys.is_empty())));
    }

    #[gpui::test]
    fn project_plus_launches_in_first_folder_and_restores_fresh_choice(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let first = home.path().join("first");
        std::fs::create_dir(&first).unwrap();
        let project = agent_projects::create(home.path(), "Release".into(), String::new(), String::new(), vec![
            ProjectFolder { path: first.to_string_lossy().into_owned(), location: Location::Native, remote: None },
            ProjectFolder { path: home.path().to_string_lossy().into_owned(), location: Location::Native, remote: None },
        ]).unwrap();
        let plus = format!("project-new-{}", project.id).leak();
        let group = format!("section-{}", Projects::group(&project).0).leak();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.path().to_owned());
            root.term_base = Some(home.path().to_owned());
            let mut script = FakeScript::new("native-project");
            script.provider_id = Some("codex".into());
            root.live = LivePanel::fake(script);
            hisyocode_core::event_replay::persist_supervised(home.path().to_owned(), &root.live.supervisor_handle().unwrap());
            root.reload_agent_projects();
            root
        });
        draw(cx);
        let header = cx.debug_bounds(group).unwrap().center();
        cx.simulate_mouse_move(header, None, gpui::Modifiers::default());
        click(cx, plus);
        click(cx, "fresh-project");
        cx.simulate_keystrokes("escape");
        view.update(cx, |root, _| {
            assert_eq!(root.new_thread.project.as_ref(), Some(&project.id));
            root.close_new_thread();
            root.open_new_thread().unwrap();
            assert_eq!(root.new_thread.project.as_ref(), Some(&project.id));
            root.type_text("Launch");
            root.dispatch("composer.send").unwrap();
            let threads = root.live.supervisor_handle().unwrap().list();
            assert_eq!(threads.len(), 1);
            assert_eq!(Path::new(&root.live.cwd), first);
            assert_eq!(agent_projects::project_of(home.path(), &ThreadKey::of_agent(&threads[0])).unwrap(), Some(project.id));
        });
    }

    #[gpui::test]
    fn a_project_without_a_coordinator_starts_with_one_and_later_threads_are_ordinary(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![
            ProjectFolder { path: home.to_string_lossy().into_owned(), location: Location::Native, remote: None },
        ]).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.to_owned());
            root.term_base = Some(home.to_owned());
            let mut script = FakeScript::new("native-project");
            script.provider_id = Some("codex".into());
            root.live = LivePanel::fake(script);
            hisyocode_core::event_replay::persist_supervised(home.to_owned(), &root.live.supervisor_handle().unwrap());
            root.reload_agent_projects();
            root.open_project_thread(project.id.clone()).unwrap();
            root
        });
        let labels = |root: &RootView| root.fresh_project_options().into_iter().map(|option| option.label).collect::<Vec<_>>();
        let coordinator = |root: &RootView| root.fresh_project_launch().unwrap().coordinator;
        view.read_with(cx, |root, _| {
            assert_eq!(labels(root), ["なし", "Release・調整役", "Release・普通のスレッド"]);
            assert!(coordinator(root));
        });
        click(cx, "fresh-project");
        cx.simulate_keystrokes("down enter");
        view.read_with(cx, |root, _| assert!(!coordinator(root)));
        click(cx, "fresh-project");
        cx.simulate_keystrokes("up enter");
        let key = view.update(cx, |root, _| {
            assert!(coordinator(root));
            root.type_text("Coordinate");
            root.dispatch("composer.send").unwrap();
            root.displayed_key().unwrap()
        });
        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator.as_ref(), Some(&key));
        view.update(cx, |root, _| {
            root.open_project_thread(project.id.clone()).unwrap();
            assert_eq!(labels(root), ["なし", "Release"]);
            assert!(!coordinator(root));
            root.type_text("Ordinary");
            root.dispatch("composer.send").unwrap();
            let ordinary = root.displayed_key().unwrap();
            let members = agent_projects::members(home).unwrap();
            assert!(members[&key].coordinator && !members[&ordinary].coordinator);
            assert_eq!(tasks::load(home, &project.id).unwrap().coordinator.as_ref(), Some(&key));
            root.sidebar.store.archive(key.clone(), root.sidebar.now_ms);
            root.open_project_thread(project.id.clone()).unwrap();
            assert!(coordinator(root));
        });
    }

    #[gpui::test]
    fn thread_menu_replaces_the_coordinator_and_nests_its_past_launches(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent};
        use hisyocode_core::event_replay::{self, ThreadMeta};

        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project = agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![]).unwrap();
        let key = |id: &str| ThreadKey(format!("codex/{id}"));
        for id in ["h-previous", "h-main", "h-child", "h-elsewhere"] {
            event_replay::save_meta(home, &ThreadMeta {
                thread_id: id.into(), agent: "codex".into(), cwd: None, location: None, title: None,
                native_session_id: None, model: None, parent: None, account_profile: None, side_session: false,
            }).unwrap();
            event_replay::append(home, &ThreadEvent {
                thread_id: ThreadId(id.into()), seq: 1, at_ms: 1,
                event: AgentEvent::Started { native_session_id: format!("native-{id}"), model: "model".into() },
            }).unwrap();
        }
        let other = agent_projects::create(home, "Other".into(), String::new(), String::new(), vec![]).unwrap();
        agent_projects::set_projects(home, &["h-previous", "h-main", "h-child"].map(key), Some(project.id.clone())).unwrap();
        agent_projects::set_project(home, &key("h-elsewhere"), Some(other.id)).unwrap();
        tasks::set_coordinator(home, &project.id, key("h-previous")).unwrap();
        for (index, child) in ["h-child", "h-elsewhere"].into_iter().enumerate() {
            for (phase, kind, text) in [
                (ItemPhase::Started, ItemKind::ToolCall, "mcp__hisyocode__hisyocode_thread_launch {}".to_owned()),
                (ItemPhase::Completed, ItemKind::Other { name: "tool_result".into() }, format!(r#"{{"thread_id":"{child}"}}"#)),
            ] {
                event_replay::append(home, &ThreadEvent {
                    thread_id: ThreadId("h-main".into()), seq: 2 + index as u64 * 2 + u64::from(phase == ItemPhase::Completed), at_ms: 2,
                    event: AgentEvent::Item {
                        turn_id: "turn".into(), item_id: format!("call-{index}"), phase, kind, text, exit_code: None, outcome: None,
                    },
                }).unwrap();
            }
        }
        let (view, cx) = cx.add_window_view(|_, _| {
            let sessions = ["h-previous", "h-main", "h-child", "h-elsewhere"].map(|id| {
                super::super::tests::session(id, id, TurnStatus::Completed)
            });
            let mut root = RootView::with_sessions(sessions.to_vec());
            root.refresh.home = Some(home.to_owned());
            root.term_base = Some(home.to_owned());
            root.sidebar = Sidebar::load_from(home.to_owned());
            root.live = LivePanel::fake(FakeScript::new("native"));
            root.reload_agent_projects();
            root.list.select(1);
            root
        });
        cx.simulate_resize(gpui::size(px(1280.), px(900.)));
        view.read_with(cx, |root, _| assert!(root.sidebar_layout().1.is_empty()));
        click(cx, "thread-actions");
        click(cx, "thread-menu-project");
        click(cx, "thread-coordinate");

        assert_eq!(tasks::load(home, &project.id).unwrap().coordinator, Some(key("h-main")));
        let members = agent_projects::members(home).unwrap();
        assert!(members[&key("h-main")].coordinator && !members[&key("h-previous")].coordinator);
        assert_eq!(members[&key("h-previous")].project.as_ref(), Some(&project.id));
        view.read_with(cx, |root, _| {
            assert!(root.last_error.is_none(), "{:?}", root.last_error);
            assert!(!root.thread_actions_open);
            assert_eq!(root.fill.status.as_deref(), Some("調整役にしました"));
            assert!(!root.can_become_coordinator(&key("h-main")) && root.can_become_coordinator(&key("h-previous")));
            let (sections, parents, _) = root.sidebar_layout();
            assert_eq!(parents, BTreeMap::from([(key("h-child"), key("h-main"))]));
            let (group, _) = Projects::group(&project);
            assert_eq!(sections.iter().find(|(id, _, _)| *id == format!("{group}/coordinator")).unwrap().2, [key("h-main")]);
            assert_eq!(root.sidebar.store.threads[&key("h-elsewhere")].launched_by, Some(key("h-main")));
        });
        draw(cx);
        let parent = cx.debug_bounds("thread-codex/h-main").unwrap();
        let child = cx.debug_bounds("thread-codex/h-child").unwrap();
        assert!(child.top() >= parent.bottom() && child.left() > parent.left());
        assert!(cx.debug_bounds("thread-coordinator-codex/h-main").is_some());
        view.update(cx, |root, _| {
            assert!(root.visible_sidebar_keys().contains(&key("h-child")));
            root.open_children.insert(key("h-main"), false);
            assert!(!root.visible_sidebar_keys().contains(&key("h-child")));

            // AI を切り替えると、次の依頼は新しいスレッドで始まる。調整役も引き継ぐ。
            let pending = hisyocode_core::provider_switch::PendingSwitch {
                provider: "claude".into(), model: None, effort: None, budget_bytes: 0,
                handoff_prompt: String::new(), handoff_bytes: 0, handoff_clips: 0, truncated: false,
            };
            for (id, coordinator) in [("h-main", true), ("h-previous", false)] {
                let mut session = root.sidebar_session(&key(id)).unwrap().clone();
                session.cwd = Some(home.to_owned());
                let Ok(super::super::LocalSendTarget::SwitchProvider { params, .. }) = root.provider_switch_target(&session, &pending)
                    else { panic!("missing switch target") };
                assert_eq!(params.project.unwrap().coordinator, coordinator, "{id}");
            }
        });
    }

    #[gpui::test]
    fn workspace_thread_does_not_inherit_fresh_project_but_keeps_choice(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home.path(), "Release".into(), String::new(), String::new(), vec![]).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = super::super::tests::session("workspace-seed", "Seed", TurnStatus::Running);
            session.cwd = Some(home.path().to_owned());
            let mut root = RootView::with_sessions(vec![session]);
            root.refresh.home = Some(home.path().to_owned());
            root.list.select(0);
            root.reload_agent_projects();
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Workspace".into(), folder: home.path().to_string_lossy().into_owned(), ..Default::default()
            });
            root.open_new_thread().unwrap();
            root.select_fresh_project(Some(project.id.clone()), false);
            root.close_new_thread();
            root
        });
        view.update(cx, |root, _| {
            root.open_workspace_thread(1).unwrap();
            assert_eq!(root.new_thread.project, None);
            assert_eq!(root.fresh_project_launch(), None);
            root.close_new_thread();
            root.open_new_thread().unwrap();
            assert_eq!(root.new_thread.project.as_ref(), Some(&project.id));
        });
    }

    #[gpui::test]
    fn project_goal_undo_does_not_cross_editor_projects(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let project_a = agent_projects::create(home.path(), "A".into(), "goal".into(), String::new(), vec![]).unwrap();
        let project_b = agent_projects::create(home.path(), "B".into(), String::new(), String::new(), vec![]).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.path().to_owned());
            root.reload_agent_projects();
            root
        });
        view.update(cx, |root, _| {
            root.edit_agent_project(Some(project_a.id.clone()));
            let field = InputField::AgentProject(Field::Goal);
            root.commit_input(field, "goal".into(), 4);
            root.commit_input(field, String::new(), 0);
            assert_eq!(root.project_editor.as_ref().unwrap().goal, "");
            root.close_project_editor();
            root.edit_agent_project(Some(project_b.id.clone()));
            assert!(!root.apply_text_history(field, false));
            assert_eq!(root.project_editor.as_ref().unwrap().goal, "");
        });
    }
}
