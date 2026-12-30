use std::borrow::Cow;
use std::path::Path;

use gpui::AnyElement;
use crate::settings::control_button;
use hisyocode_core::{
    agent::ProjectLaunch,
    agent_projects::{self, AgentProject, Member, ProjectFolder, tasks::{self, Board}},
    project::{work_split::UuidString, workspaces::{same_folder, Workspace}},
};

use super::*;
use crate::{theme, ui};

const GROUP_PREFIX: &str = "agent-project:";
pub(in crate::root) const REMOVE_CONFIRM: &str = "agentProject.remove";
pub(in crate::root) const PROJECTS_SECTION: &str = "agent-projects";

pub(in crate::root) fn is_group(section: &str) -> bool {
    section.starts_with(GROUP_PREFIX)
}

pub(in crate::root) fn group_project_id(section: &str) -> Option<UuidString> {
    UuidString::try_from(section.strip_prefix(GROUP_PREFIX)?.to_owned()).ok()
}

#[derive(Default, PartialEq, Eq)]
pub(in crate::root) struct Projects {
    pub(in crate::root) entries: Vec<AgentProject>,
    members: BTreeMap<ThreadKey, Member>,
    boards: BTreeMap<UuidString, Board>,
}

impl Projects {
    pub(in crate::root) fn load(home: &Path) -> Result<Self, String> {
        let mut entries = agent_projects::list(home)?;
        entries.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        let boards = entries.iter().map(|project| {
            tasks::load(home, &project.id).map(|board| (project.id.clone(), board))
        }).collect::<Result<_, _>>()?;
        Ok(Self { entries, members: agent_projects::members(home)?, boards })
    }

    pub(in crate::root) fn board(&self, id: &UuidString) -> Option<&Board> {
        self.boards.get(id)
    }

    pub(in crate::root) fn coordinator_project(&self, key: &ThreadKey) -> Option<&UuidString> {
        self.boards.iter().find_map(|(id, board)| (board.coordinator.as_ref() == Some(key)).then_some(id))
    }

    pub(in crate::root) fn get(&self, id: &UuidString) -> Option<&AgentProject> {
        self.entries.iter().find(|project| &project.id == id)
    }

    pub(in crate::root) fn group(project: &AgentProject) -> (String, String) {
        (format!("{GROUP_PREFIX}{}", project.id), project.name.clone())
    }

    pub(in crate::root) fn assigned_threads(&self) -> impl Iterator<Item = &ThreadKey> {
        let projects: BTreeSet<_> = self.entries.iter().map(|project| &project.id).collect();
        self.members.iter().filter_map(move |(key, member)| {
            member.project.as_ref().filter(|id| projects.contains(*id)).map(|_| key)
        })
    }

    pub(in crate::root) fn project_of(&self, key: &ThreadKey) -> Option<&AgentProject> {
        self.get(self.members.get(key)?.project.as_ref()?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Name,
    Goal,
    Instructions,
}

pub(in crate::root) struct ProjectEditor {
    pub(in crate::root) field: Field,
    id: Option<UuidString>,
    memory_count: usize,
    confirm_tasks: bool,
    pub(in crate::root) confirm_tasks_focused: bool,
    pub(in crate::root) assignments_focused: bool,
    name: String,
    goal: String,
    instructions: String,
    folders: Vec<ProjectFolder>,
    pub(in crate::root) location: Location,
    error: Option<String>,
}

impl ProjectEditor {
    pub(in crate::root) fn text(&self, field: Field) -> &str {
        match field {
            Field::Name => &self.name,
            Field::Goal => &self.goal,
            Field::Instructions => &self.instructions,
        }
    }

    pub(in crate::root) fn set_text(&mut self, field: Field, text: String) {
        *match field {
            Field::Name => &mut self.name,
            Field::Goal => &mut self.goal,
            Field::Instructions => &mut self.instructions,
        } = text;
    }
}

impl RootView {
    pub(in crate::root) fn apply_agent_projects(&mut self, projects: Result<Projects, String>) {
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

    pub(in crate::root) fn reload_agent_projects(&mut self) {
        self.agent_projects_revision += 1;
        self.apply_agent_projects(Projects::load(&self.refresh_home()));
    }

    pub(in crate::root) fn edit_agent_project(&mut self, id: Option<UuidString>) {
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

    pub(in crate::root) fn set_project_memory_count(&mut self, project: &UuidString, count: usize) {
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

    pub(in crate::root) fn confirm_project_remove(&mut self) -> Result<(), String> {
        let Some(id) = self.project_editor.as_ref().and_then(|editor| editor.id.clone()) else {
            return Ok(());
        };
        if let Err(error) = agent_projects::remove(&self.refresh_home(), &id) {
            if let Some(editor) = &mut self.project_editor { editor.error = Some(error.clone()); }
            return Err(error);
        }
        hisyocode_core::dlog::kv("agent_projects.removed", &[("project", &id.to_string())]);
        if self.new_thread.project.as_ref() == Some(&id) {
            self.new_thread.project = None;
        }
        self.reload_agent_projects();
        self.close_project_editor();
        Ok(())
    }

    pub(in crate::root) fn project_editor_key(&mut self, stroke: &str) -> bool {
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

    pub(in crate::root) fn folder_editor_open(&self) -> bool {
        self.workspace_editor.is_some() || self.project_editor.is_some()
    }

    pub(in crate::root) fn select_folder_editor_location(&mut self, remote: Option<String>, location: Location) {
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

    pub(in crate::root) fn apply_project_folder(&mut self, location: Location, path: String) {
        if let Some(editor) = &mut self.project_editor {
            if !editor.folders.iter().any(|folder| {
                folder.location == location && hisyocode_core::project::workspaces::same_folder(&folder.path, &path, &location)
            }) {
                editor.folders.push(ProjectFolder { location, remote: None, path });
            }
            self.focus_composer();
        }
    }

    pub(in crate::root) fn fresh_project_launch(&self) -> Option<ProjectLaunch> {
        if self.new_thread.remote.is_some() { return None; }
        let project = self.agent_projects.get(self.new_thread.project.as_ref()?)?;
        Some(ProjectLaunch {
            id: project.id.to_string(), instructions: None,
            coordinator: self.needs_coordinator(&project.id),
        })
    }

    /// 開ける調整役がいない。起動中と、一覧を読み込む前の調整役は「いる」とみなす。
    pub(in crate::root) fn needs_coordinator(&self, project: &UuidString) -> bool {
        let board = self.agent_projects.board(project);
        !(board.is_some_and(|board| self.board_coordinator(board).is_some()
                || self.initial_list_pending() && board.coordinator.is_some())
            || self.fresh_launches.values().any(|launch| launch.starting_coordinator(project)))
    }

    /// スレッドで使うフォルダのまとまり。ワークスペースのフォルダに、プロジェクトの同じ場所のフォルダを続ける。
    /// `key` がなければ、開いている新規スレッドか表示中のスレッドのもの。
    pub(in crate::root) fn folder_set(&self, key: Option<&ThreadKey>) -> Option<Cow<'_, Workspace>> {
        let displayed = if key.is_none() && !self.new_thread.open { self.displayed_key() } else { None };
        let key = key.or(displayed.as_ref());
        let workspace = match key {
            Some(key) => self.workspace_for_key(key),
            None => self.current_workspace(),
        };
        self.project_folder_set(key, workspace).map(Cow::Owned).or(workspace.map(Cow::Borrowed))
    }

    fn project_folder_set(&self, key: Option<&ThreadKey>, workspace: Option<&Workspace>) -> Option<Workspace> {
        if workspace.is_some_and(|workspace| workspace.remote.is_some()) { return None; }
        let (project, location) = match key {
            Some(key) if key.0.starts_with('@') => return None,
            Some(key) => (self.thread_agent_project(key)?, self.live.session_location(self.sidebar_session(key)?)),
            None if !self.new_thread.open || self.new_thread.remote.is_some() => return None,
            None => (self.agent_projects.get(self.new_thread.project.as_ref()?)?, self.composer_location()),
        };
        let mut folders: Vec<String> = workspace.into_iter().flat_map(Workspace::folders).map(str::to_owned).collect();
        for folder in project.local_folders().filter(|folder| folder.location == location) {
            if !folders.iter().any(|path| same_folder(path, &folder.path, &location)) {
                folders.push(folder.path.clone());
            }
        }
        if folders.is_empty() { return None; }
        Some(Workspace {
            id: workspace.map_or(0, |workspace| workspace.id),
            name: workspace.map_or(&project.name, |workspace| &workspace.name).clone(),
            folder: folders.remove(0),
            additional_folders: folders,
            location,
            remote: None,
        })
    }

    /// メニューで選んだスレッドが、いま入っているプロジェクト。
    pub(in crate::root) fn thread_agent_project(&self, key: &ThreadKey) -> Option<&AgentProject> {
        let active = self.active_switch_key(key);
        self.agent_projects.project_of(active)
            .or_else(|| self.sidebar_session(active).and_then(|session| {
                self.live.thread_info(&session.id.0)
                    .and_then(|info| self.agent_projects.project_of(&ThreadKey::of_agent(info)))
            }))
            .or_else(|| self.agent_projects.project_of(key))
    }

    pub(in crate::root) fn can_become_coordinator(&self, key: &ThreadKey) -> bool {
        self.sidebar_session(key).is_some_and(|session| session.parent.is_none())
            && self.thread_agent_project(key).is_some_and(|project| self.coordinated_project(key) != Some(&project.id))
    }

    /// 既存のスレッドをプロジェクトの調整役にして、前に始めたスレッドを一覧でその下に並べる。
    pub(in crate::root) fn make_coordinator(&mut self, key: &ThreadKey) -> Result<(), String> {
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

    pub(in crate::root) fn thread_project_keys(&self, key: &ThreadKey) -> Vec<ThreadKey> {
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

    pub(in crate::root) fn set_thread_project(&mut self, key: &ThreadKey, project: Option<UuidString>) -> Result<(), String> {
        self.set_threads_project(std::slice::from_ref(key), project)?;
        self.sidebar_context = None;
        self.thread_actions_open = false;
        self.thread_submenu = None;
        Ok(())
    }

    pub(in crate::root) fn set_threads_project(&mut self, threads: &[ThreadKey], project: Option<UuidString>) -> Result<(), String> {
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

    pub(in crate::root) fn render_project_editor(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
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
mod tests;
