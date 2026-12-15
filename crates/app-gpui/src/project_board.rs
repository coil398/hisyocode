use hisyocode_core::{
    agent_projects::tasks::{self, Board, ReportOutcome, Task, TaskState},
    sys::{local_clock, local_date},
    work_split::UuidString,
};

use super::*;
use crate::{theme, ui};

#[derive(Clone, PartialEq, Eq)]
enum Target {
    Coordinator,
    Retry,
    Task(UuidString),
    Start(UuidString),
    Cancel(UuidString),
    End(UuidString),
    Finished,
    Close,
}

pub(super) struct Dialog {
    pub(super) project: UuidString,
    target: Target,
    prompt: Option<UuidString>,
    finished: bool,
    scroll: gpui::ScrollHandle,
    error: Option<(&'static str, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Attention,
    Running,
    Starting,
    Proposed,
    Report,
    Idle,
    Closed,
}

impl Status {
    fn from_task(task: &Task, row: RowStatus, interrupted: bool, starting: bool) -> Self {
        match task.state {
            _ if starting => Self::Starting,
            TaskState::Closed => Self::Closed,
            TaskState::Proposed => Self::Proposed,
            TaskState::Open => match row {
                RowStatus::Attention(_) => Self::Attention,
                RowStatus::Running => Self::Running,
                RowStatus::Completed if interrupted || task.reports.last().is_some_and(|report| {
                    matches!(report.outcome, ReportOutcome::Failed | ReportOutcome::UsageLimit | ReportOutcome::Interrupted)
                }) => Self::Attention,
                RowStatus::Completed if !task.reports.is_empty() => Self::Report,
                RowStatus::Completed => Self::Idle,
            },
        }
    }

    fn render(self, root: &RootView, theme: Theme, cx: &Context<RootView>) -> gpui::Div {
        use theme::StatusTone;
        let (label, tone) = match self {
            Self::Attention => ("要対応", StatusTone::Watching),
            Self::Running => ("実行中", StatusTone::Running),
            Self::Starting => ("開始しています", StatusTone::Running),
            Self::Proposed => ("提案", StatusTone::Idle),
            Self::Report => ("報告あり", StatusTone::Waiting),
            Self::Idle => ("待機中", StatusTone::Idle),
            Self::Closed => ("終了", StatusTone::Idle),
        };
        let label = if self == Self::Closed {
            i18n::t(root.fill.prefs.language, label, "Closed")
        } else {
            root.label(label)
        };
        let dot = theme::dot(theme.status_bar(tone));
        let dot = if matches!(self, Self::Running | Self::Starting) && !theme::reduce_motion(cx) {
            dot.with_animation("board-status-pulse", gpui::Animation::new(theme::MOTION_PULSE).repeat(),
                |dot, progress| dot.opacity(1.0 - progress.min(1.0 - progress))).into_any_element()
        } else {
            dot.into_any_element()
        };
        div().flex().items_center().gap_1().text_size(theme::TEXT_XS)
            .text_color(rgb(theme.fg[1])).flex_shrink_0().whitespace_nowrap().child(dot).child(label)
    }
}

struct Row<'a> {
    task: &'a Task,
    key: Option<ThreadKey>,
    status: Status,
    updated_at: hisyocode_core::session::Timestamp,
}

impl Row<'_> {
    fn targets(&self) -> Vec<Target> {
        let id = &self.task.id;
        match self.status {
            Status::Starting => vec![],
            Status::Proposed => vec![Target::Task(id.clone()), Target::Start(id.clone()), Target::Cancel(id.clone())],
            _ => {
                let mut targets = Vec::new();
                if self.key.is_some() {
                    targets.push(Target::Task(id.clone()));
                }
                if self.task.state == TaskState::Open {
                    targets.push(Target::End(id.clone()));
                }
                targets
            }
        }
    }
}

impl RootView {
    pub(super) fn open_project_board(&mut self, project: UuidString) {
        self.close_overlays();
        self.palette.close();
        self.focus_composer();
        self.request_frame_refresh();
        self.project_board = Some(Dialog {
            project,
            target: Target::Coordinator,
            prompt: None,
            finished: false,
            scroll: gpui::ScrollHandle::new(),
            error: None,
        });
    }

    fn close_project_board(&mut self) {
        self.project_board = None;
        self.focus_composer();
    }

    fn project_board_thread(&self, key: &ThreadKey) -> Option<ThreadKey> {
        let key = self.thread_anchor(key);
        if self.sidebar_session(&key).is_some() {
            return (!threads::is_deleted(self.sidebar.store.threads.get(&key))).then_some(key);
        }
        let info = self.live.threads.iter().find(|info| ThreadKey::of_agent(info) == key)?;
        let native = info.native_session_id.as_ref()?;
        let alias = self.thread_anchor(&ThreadKey::for_runtime(info.provider.as_str(), native));
        (!threads::is_deleted(self.sidebar.store.threads.get(&alias))
            && self.sidebar_session(&alias).is_some()).then_some(alias)
    }

    fn board_coordinator(&self, board: &Board) -> Option<ThreadKey> {
        let key = board.coordinator.as_ref()?;
        if self.is_archived_thread(key) || threads::is_deleted(self.sidebar.store.threads.get(key)) {
            return None;
        }
        self.project_board_thread(key).filter(|key| !self.is_archived_thread(key))
    }

    pub(super) fn coordinated_project(&self, key: &ThreadKey) -> Option<&UuidString> {
        self.agent_projects.coordinator_project(key).or_else(|| {
            self.agent_projects.entries.iter().find_map(|project| {
                let coordinator = self.board_coordinator(self.agent_projects.board(&project.id)?)?;
                (&coordinator == key).then_some(&project.id)
            })
        })
    }

    pub(super) fn displayed_project(&self) -> Option<&UuidString> {
        if self.new_thread.open {
            return self.new_thread.project.as_ref();
        }
        let key = self.displayed_key()?;
        let active = self.active_switch_key(&key);
        self.agent_projects.project_of(active)
            .or_else(|| self.agent_projects.project_of(&key))
            .map(|project| &project.id)
            .or_else(|| self.coordinated_project(&key))
    }

    fn project_board_rows<'a>(&self, project: &UuidString, board: &'a Board) -> Vec<Row<'a>> {
        let mut rows: Vec<_> = board.tasks.iter().map(|task| {
            let runtime_key = task.thread.as_ref().map(|id| ThreadKey::for_runtime(task.launch.provider.as_str(), id.as_str()));
            let key = runtime_key.as_ref().and_then(|key| self.project_board_thread(key));
            let session = key.as_ref().and_then(|key| self.sidebar_session(key));
            let active = session.map(|session| self.active_switch_session(session));
            let interrupted = active.is_some_and(|session| session_list::last_turn_status(session) == TurnStatus::Interrupted);
            let thread_status = session.map(|session| self.local_row_status(session))
                .or_else(|| task.thread.as_ref().and_then(|id| self.live.thread_info(id.as_str()))
                    .map(|info| self.live.thread_status(info)))
                .unwrap_or(RowStatus::Completed);
            let starting = self.project_board_starts.contains(&(project.clone(), task.id.clone()));
            Row {
                task,
                key,
                status: Status::from_task(task, thread_status, interrupted, starting),
                updated_at: task.updated_at.max(active.and_then(|session| session.updated_at).unwrap_or_default()),
            }
        }).collect();
        rows.sort_by_key(|row| (row.status, std::cmp::Reverse(row.updated_at)));
        rows
    }

    fn project_board_error(&mut self, project: &UuidString, label: &'static str, error: String) {
        hisyocode_core::dlog::err("agent_projects.board", &format!("project={project} {error}"));
        if let Some(dialog) = self.project_board.as_mut().filter(|dialog| &dialog.project == project) {
            dialog.error = Some((label, error));
        } else {
            self.last_error = Some(format!("{} · {error}", self.label(label)));
        }
    }

    fn start_project_board_task(&mut self, project: UuidString, task: UuidString, cx: &mut Context<Self>) {
        const ERROR: &str = "仕事を開始できませんでした";
        let Some(supervisor) = self.live.supervisor_handle() else {
            self.project_board_error(&project, ERROR, self.label("スレッドを開始できません").to_owned());
            return;
        };
        self.project_board_starts.insert((project.clone(), task.clone()));
        let home = self.refresh_home();
        cx.spawn(async move |view, cx| {
            let job = (project.clone(), task.clone());
            let result = cx.background_executor().spawn(async move {
                tasks::start(&supervisor, &home, &project, tasks::StartTask::Proposed(task))
            }).await;
            view.update(cx, |root, cx| {
                root.project_board_starts.remove(&job);
                root.reload_agent_projects();
                match result {
                    Ok(_) => root.wake_project_runner(),
                    Err(error) => {
                        root.project_board_error(&job.0, ERROR, error);
                        if let Some(dialog) = root.project_board.as_mut().filter(|dialog| dialog.project == job.0) {
                            dialog.target = Target::Start(job.1);
                        }
                    }
                }
                root.refresh_live(cx);
                cx.notify();
            }).ok();
        }).detach();
    }

    fn activate_project_board(&mut self, target: Target, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.project_board else { return };
        let project = dialog.project.clone();
        dialog.target = target.clone();
        dialog.error = None;
        let Some(board) = self.agent_projects.board(&project) else {
            self.close_project_board();
            return;
        };
        match target {
            Target::Close => self.close_project_board(),
            Target::Finished => {
                dialog.finished = !dialog.finished;
            }
            Target::Retry => {
                self.wake_project_runner();
                self.request_frame_refresh();
            }
            Target::Coordinator => {
                if let Some(key) = self.board_coordinator(board) {
                    self.open_project_board_thread(&key);
                } else {
                    match self.open_project_thread(project.clone()) {
                        Ok(()) => self.new_thread.coordinator = true,
                        Err(error) => self.project_board_error(&project, "調整役を開始できませんでした", error),
                    }
                }
            }
            Target::Task(id) => {
                if let Some(task) = board.tasks.iter().find(|task| task.id == id) {
                    if task.state == TaskState::Proposed {
                        dialog.prompt = (dialog.prompt.as_ref() != Some(&id)).then_some(id);
                    } else if let Some(key) = task.thread.as_ref().and_then(|id| self.project_board_thread(
                        &ThreadKey::for_runtime(task.launch.provider.as_str(), id.as_str()),
                    )) {
                        self.open_project_board_thread(&key);
                    }
                }
            }
            Target::Start(id) => self.start_project_board_task(project, id, cx),
            Target::Cancel(id) | Target::End(id) => {
                let cancel = matches!(dialog.target, Target::Cancel(_));
                let home = self.refresh_home();
                let (result, label) = if cancel {
                    (tasks::cancel(&home, &project, &id), "提案を取り消せませんでした")
                } else {
                    (tasks::close(&home, &project, &id).map(drop), "仕事を終わりにできませんでした")
                };
                match result {
                    Ok(()) => self.reload_agent_projects(),
                    Err(error) => self.project_board_error(&project, label, error),
                }
            }
        }
    }

    fn open_project_board_thread(&mut self, key: &ThreadKey) {
        self.close_project_board();
        self.select_key(key);
        self.show_conversation();
    }

    pub(super) fn project_board_key(&mut self, stroke: &str, cx: &mut Context<Self>) {
        self.keyboard_navigation = true;
        let Some(dialog) = &self.project_board else { return };
        if stroke == "escape" {
            self.close_project_board();
            return;
        }
        let Some(board) = self.agent_projects.board(&dialog.project) else { return };
        let rows = self.project_board_rows(&dialog.project, board);
        let open_count = rows.partition_point(|row| row.status != Status::Closed);
        let mut targets = vec![(Target::Coordinator, None)];
        if board.delivery_error.is_some() {
            targets.push((Target::Retry, None));
        }
        for (index, row) in rows.iter().enumerate() {
            if index == open_count {
                targets.push((Target::Finished, Some(index)));
            }
            if index >= open_count && !dialog.finished {
                break;
            }
            let item = index + usize::from(index >= open_count);
            targets.extend(row.targets().into_iter().map(|target| (target, Some(item))));
        }
        targets.push((Target::Close, None));
        let current = targets.iter().position(|(target, _)| *target == dialog.target);
        match stroke {
            "tab" | "shift-tab" | "down" | "up" | "left" | "right" => {
                let forward = matches!(stroke, "tab" | "down" | "right");
                let next = match current {
                    Some(index) if forward => (index + 1) % targets.len(),
                    Some(index) => (index + targets.len() - 1) % targets.len(),
                    None if forward => 0,
                    None => targets.len() - 1,
                };
                let (target, item) = &targets[next];
                if let Some(index) = item {
                    dialog.scroll.scroll_to_item(*index);
                }
                self.project_board.as_mut().unwrap().target = target.clone();
            }
            "enter" | "space" => {
                if let Some(index) = current {
                    self.activate_project_board(targets[index].0.clone(), cx);
                }
            }
            _ => {}
        }
    }

    pub(super) fn project_board_button(
        &self, id: &'static str, project: UuidString, theme: Theme, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        ui::compact_button(id, self.label("状況"), ui::ButtonVariant::Ghost, false, true, theme)
            .debug_selector(move || id.into())
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.open_project_board(project.clone());
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }

    fn board_button(
        &self, id: impl Into<gpui::ElementId>, selector: String, label: impl Into<SharedString>,
        target: Target, variant: ui::ButtonVariant, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let focused = self.keyboard_navigation && self.project_board.as_ref().is_some_and(|dialog| dialog.target == target);
        ui::compact_button(id, label, variant, focused, true, Theme::current())
            .debug_selector(move || selector)
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                root.activate_project_board(target.clone(), cx);
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }

    pub(super) fn render_project_board_dialog(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let dialog = self.project_board.as_ref()?;
        let project = self.agent_projects.get(&dialog.project)?;
        let board = self.agent_projects.board(&dialog.project)?;
        let theme = Theme::current();
        let viewport = window.viewport_size();
        let rows = self.project_board_rows(&dialog.project, board);
        let (open, closed) = rows.split_at(rows.partition_point(|row| row.status != Status::Closed));
        let coordinator = self.board_coordinator(board).and_then(|key| self.sidebar_session(&key));
        let coordinator_button = self.board_button(
            "board-coordinator", "board-coordinator".into(),
            self.label(if coordinator.is_some() { "開く" } else { "調整役を開始" }),
            Target::Coordinator, if coordinator.is_some() { ui::ButtonVariant::Secondary } else { ui::ButtonVariant::Primary }, cx,
        );
        let coordinator_section = if let Some(session) = coordinator {
            let status = match self.local_row_status(session) {
                RowStatus::Attention(_) => Status::Attention,
                RowStatus::Running => Status::Running,
                RowStatus::Completed => Status::Idle,
            };
            div().flex().items_center().gap_2().min_w_0()
                .child(div().flex_shrink_0().text_size(theme::TEXT_SM).child(self.label("調整役")))
                .child(theme::single_line(self.presented_title(session).to_owned()).flex_1().min_w_0())
                .child(status.render(self, theme, cx))
                .child(coordinator_button)
        } else {
            div().flex().items_center().child(coordinator_button.justify_start())
        };
        let retry = board.delivery_error.as_ref().map(|error| {
            ui::error_banner_shell(theme)
                .child(div().flex_1().min_w_0().child(self.label("報告を届けられませんでした"))
                    .child(div().text_size(theme::TEXT_XS).child(error.clone())))
                .child(self.board_button("board-retry", "board-retry".into(), self.label("もう一度送る"),
                    Target::Retry, ui::ButtonVariant::Secondary, cx))
        });
        let content = div().id("board-rows").flex().flex_col().gap_3().overflow_y_scroll()
            .max_h(viewport.height * 0.55).track_scroll(&dialog.scroll)
            .children(open.iter().map(|row| self.render_board_row(row, dialog, theme, cx)).collect::<Vec<_>>())
            .when(!closed.is_empty(), |list| {
                let label = format!("{} ({})", self.label("終わった仕事"), closed.len());
                list.child(self.board_button("board-finished", "board-finished".into(),
                    label, Target::Finished, ui::ButtonVariant::Ghost, cx)
                    .w_full().justify_start().gap_1()
                    .child(ui::animated_disclosure_icon(dialog.finished, theme::SP_3, theme.fg[1])))
                    .when(dialog.finished, |list| list.children(closed.iter().map(|row| self.render_board_row(row, dialog, theme, cx))))
            });
        Some(div().id("project-board").absolute().inset_0().occlude().flex().items_center().justify_center()
            .child(ui::scrim("project-board-scrim", theme).absolute().inset_0())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.close_project_board();
                cx.notify();
            }))
            .child(ui::surface_motion("project-board-motion",
                ui::modal_surface(theme).id("project-board-panel").debug_selector(|| "project-board-panel".into())
                    .occlude().flex().flex_col().gap_3().w(theme::DIALOG_W)
                    .max_w(viewport.width * 0.94).max_h(viewport.height * 0.92).overflow_y_scroll()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(div().flex_shrink_0().font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(theme::single_line(format!("{} · {}", project.name, self.label("状況")))))
                    .when(!project.goal.trim().is_empty(), |panel| panel.child(
                        theme::single_line(project.goal.clone()).text_size(theme::TEXT_SM).text_color(rgb(theme.fg[1]))))
                    .child(coordinator_section)
                    .children(retry)
                    .when_some(dialog.error.as_ref(), |panel, (label, error)| panel.child(
                        ui::error_banner_shell(theme).child(div().min_w_0().child(self.label(label))
                            .child(div().text_size(theme::TEXT_XS).child(error.clone())))))
                    .when(rows.is_empty(), |panel| panel.child(
                        ui::empty_message(Some(self.label("仕事はまだありません").into()), theme)
                            .child(div().child(self.label("調整役に頼むと、仕事がここに並びます")))))
                    .child(content)
                    .child(div().flex().justify_end().flex_shrink_0().child(self.board_button(
                        "board-close", "board-close".into(), self.label("閉じる"), Target::Close, ui::ButtonVariant::Secondary, cx,
                    ))),
                theme::MOTION_BASE, theme::MOTION_SHIFT))
            .into_any_element())
    }

    fn render_board_row(&self, data: &Row<'_>, dialog: &Dialog, theme: Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let row = data;
        let id = &row.task.id;
        let key = id.to_string();
        let status_id = id.to_string();
        let provider = row.task.launch.provider.as_str();
        let mut agent = crate::live::provider_label(provider).to_owned();
        if let Some(account) = row.task.launch.account.as_deref() {
            agent = format!("{agent} · {}", self.account_label(provider, Some(account)));
        }
        let task_target = Target::Task(id.clone());
        let date = local_date(row.updated_at);
        let clock = local_clock(row.updated_at);
        let time_label = if date == local_date(self.sidebar.now_ms) {
            clock[..5].to_owned()
        } else {
            date[5..].to_owned()
        };
        let time_detail = format!("{date} {}", &clock[..5]);
        let openable = row.key.is_some() || row.status == Status::Proposed;
        let title = theme::single_line(row.task.title.clone()).min_w_0();
        let row_target = task_target.clone();
        div().id(SharedString::from(format!("board-row-{id}"))).debug_selector(move || format!("board-row-{key}"))
            .flex().flex_col().gap_1().flex_shrink_0()
            .when(openable, |item| item.cursor_pointer()
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    root.activate_project_board(row_target.clone(), cx);
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .child(div().flex().items_center().gap_2().min_w_0()
                .child(div().flex_1().min_w_0().flex().flex_col()
                    .child(if openable {
                        self.board_button(
                            SharedString::from(format!("board-task-{id}")), format!("board-task-{id}"),
                            row.task.title.clone(), task_target, ui::ButtonVariant::Ghost, cx,
                        ).flex_1().min_w_0().overflow_hidden().justify_start().into_any_element()
                    } else {
                        title.flex_1().min_w_0().pl(theme::SP_2).into_any_element()
                    })
                    .child(div().flex().items_center().gap_2().min_w_0().pl(theme::SP_2)
                        .child(div().id(SharedString::from(format!("board-status-{id}")))
                            .debug_selector(move || format!("board-status-{status_id}"))
                            .flex_shrink_0().child(row.status.render(self, theme, cx)))
                        .child(theme::single_line(agent).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).min_w_0())
                        .child(div().id("board-last-active").text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2]))
                            .flex_shrink_0().tooltip(theme::tooltip(time_detail)).child(time_label))))
                .child(div().flex_shrink_0().flex().items_center().gap_1()
                    .children(row.targets().into_iter().filter_map(|target| {
                        let (name, label) = match &target {
                            Target::Start(_) => ("start", "開始"),
                            Target::Cancel(_) => ("cancel", "取り消し"),
                            Target::End(_) => ("end", "終わりにする"),
                            _ => return None,
                        };
                        let selector = format!("board-{name}-{id}");
                        Some(self.board_button(SharedString::from(selector.clone()), selector, self.label(label),
                            target, ui::ButtonVariant::Ghost, cx).flex_shrink_0())
                    }))))
            .when(matches!(row.status, Status::Proposed | Status::Starting) && dialog.prompt.as_ref() == Some(id), |item| {
                item.child(div().px(theme::SP_2).text_size(theme::TEXT_SM).whitespace_normal()
                    .text_color(rgb(theme.fg[1])).child(row.task.prompt.clone()))
            })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use hisyocode_core::{
        agent::{AgentEvent, FakeRule, FakeScript, ItemKind, ItemPhase, TurnOutcome},
        agent_projects::{self, AgentProject, ProjectFolder},
        session::PermissionMode,
    };

    fn project(home: &Path) -> AgentProject {
        agent_projects::create(home, "Release".into(), "Ship this week".into(), String::new(), vec![
            ProjectFolder { path: home.to_string_lossy().into_owned(), location: Location::Native, remote: None },
        ]).unwrap()
    }

    fn request(home: &Path, title: &str) -> tasks::TaskRequest {
        tasks::TaskRequest {
            title: title.into(),
            prompt: "/reply".into(),
            launch: tasks::TaskLaunch {
                provider: ProviderId("codex".into()), account: None, model: None, effort: None,
                auto_account: false,
                permission: PermissionMode::Supervised, location: Location::Native, folder: home.to_owned(),
                additional_folders: vec![], worktree: false,
            },
        }
    }

    fn root(home: &Path, sessions: Vec<Session>) -> RootView {
        let mut root = RootView::with_sessions(sessions);
        root.refresh.home = Some(home.to_owned());
        root.term_base = Some(home.to_owned());
        let mut script = FakeScript::new("board-native");
        script.provider_id = Some("codex".into());
        script.rules.push(FakeRule {
            text: "/reply".into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "reply".into() },
                AgentEvent::Item {
                    turn_id: "reply".into(), item_id: "answer".into(), kind: ItemKind::AgentMessage,
                    phase: ItemPhase::Completed, text: "The report".into(), exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id: "reply".into(), outcome: TurnOutcome::Completed },
            ],
        });
        root.live = LivePanel::fake(script);
        hisyocode_core::event_replay::persist_supervised(home.to_owned(), &root.live.supervisor_handle().unwrap());
        root.reload_agent_projects();
        root
    }

    fn bounds(cx: &mut gpui::VisualTestContext, id: String) -> gpui::Bounds<gpui::Pixels> {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let id: &'static str = id.leak();
        cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}"))
    }

    fn click(cx: &mut gpui::VisualTestContext, id: impl Into<String>) {
        let center = bounds(cx, id.into()).center();
        cx.simulate_mouse_move(center, None, gpui::Modifiers::default());
        cx.simulate_click(center, gpui::Modifiers::default());
    }

    fn start(root: &RootView, project: &AgentProject, home: &Path, title: &str) -> Task {
        tasks::start(&root.live.supervisor_handle().unwrap(), home, &project.id,
            tasks::StartTask::New(request(home, title))).unwrap()
    }

    fn write_board(home: &Path, project: &AgentProject, board: &Board) {
        let directory = home.join(".hisyocode/agent-projects").join(project.id.to_string());
        hisyocode_core::events::save_atomic(&directory, &directory.join("tasks.json"),
            &serde_json::to_vec(board).unwrap()).unwrap();
    }

    #[gpui::test]
    fn board_orders_work_and_opens_threads_from_the_heading(cx: &mut gpui::TestAppContext) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let project = project(home);
        let mut root = root(home, vec![]);
        let running = start(&root, &project, home, "Running");
        let pending = start(&root, &project, home, "Pending");
        let idle = start(&root, &project, home, "Idle");
        let report = start(&root, &project, home, "Report");
        let closed = start(&root, &project, home, "Closed");
        tasks::close(home, &project.id, &closed.id).unwrap();
        let proposed = tasks::propose(home, &project.id, request(home, "Proposed")).unwrap();
        let mut board = tasks::load(home, &project.id).unwrap();
        board.tasks.iter_mut().find(|task| task.id == report.id).unwrap().reports.push(tasks::Report {
            seq: 1, at_ms: 1, outcome: ReportOutcome::Completed, body: "Report".into(),
        });
        write_board(home, &project, &board);

        for (task, status) in [
            (&running, TurnStatus::Running), (&pending, TurnStatus::WaitingApproval),
            (&idle, TurnStatus::Completed), (&report, TurnStatus::Completed), (&closed, TurnStatus::Completed),
        ] {
            let key = task.thread.as_ref().unwrap().as_str();
            root.list.upsert_provisional(&ThreadKey::for_runtime("codex", key),
                super::super::tests::session(key, &task.title, status));
        }
        root.reload_agent_projects();
        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        let group = projects::Projects::group(&project).0;
        let heading = bounds(cx, format!("section-{group}")).center();
        cx.simulate_mouse_move(heading, None, gpui::Modifiers::default());
        click(cx, format!("project-board-{}", project.id));
        view.read_with(cx, |root, _| {
            let board = root.agent_projects.board(&project.id).unwrap();
            let rows = root.project_board_rows(&project.id, board);
            let actual: Vec<_> = rows.iter().map(|row| (&row.task.id, row.status)).collect();
            assert_eq!(actual, [
                (&pending.id, Status::Attention), (&running.id, Status::Running),
                (&proposed.id, Status::Proposed), (&report.id, Status::Report),
                (&idle.id, Status::Idle), (&closed.id, Status::Closed),
            ]);
        });
        let above = |cx: &mut gpui::VisualTestContext, a: &Task, b: &Task| {
            assert!(bounds(cx, format!("board-row-{}", a.id)).top() < bounds(cx, format!("board-row-{}", b.id)).top());
        };
        above(cx, &pending, &running);
        above(cx, &running, &proposed);
        above(cx, &proposed, &report);
        above(cx, &report, &idle);
        assert!(cx.debug_bounds(format!("board-row-{}", closed.id).leak()).is_none());
        click(cx, "board-finished");
        above(cx, &idle, &closed);
        assert_eq!(
            bounds(cx, format!("board-status-{}", pending.id)).left(),
            bounds(cx, format!("board-status-{}", closed.id)).left(),
        );
        click(cx, format!("board-task-{}", running.id));
        view.read_with(cx, |root, _| {
            assert!(root.project_board.is_none());
            assert_eq!(root.displayed_key(), Some(ThreadKey::for_runtime("codex", running.thread.as_ref().unwrap().as_str())));
        });
        let heading = bounds(cx, format!("section-{group}")).center();
        cx.simulate_mouse_down(heading, gpui::MouseButton::Right, gpui::Modifiers::default());
        click(cx, "project-board-menu");
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| assert!(root.project_board.is_none()));
    }

    #[gpui::test]
    fn proposals_can_be_read_started_cancelled_and_closed_with_the_keyboard(cx: &mut gpui::TestAppContext) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let project = project(home);
        let first = tasks::propose(home, &project.id, request(home, "First")).unwrap();
        let second = tasks::propose(home, &project.id, request(home, "Second")).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| root(home, vec![]));
        view.update(cx, |root, cx| {
            root.open_project_board(project.id.clone());
            let dialog = root.project_board.as_mut().unwrap();
            dialog.target = Target::Task(first.id.clone());
            cx.notify();
        });
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| assert_eq!(root.project_board.as_ref().unwrap().prompt.as_ref(), Some(&first.id)));
        cx.simulate_keystrokes("right enter");
        cx.run_until_parked();
        assert!(tasks::load(home, &project.id).unwrap().tasks.iter().any(|task| {
            task.id == first.id && task.state == TaskState::Open && task.thread.is_some()
        }));
        view.update(cx, |root, _| root.project_board.as_mut().unwrap().target = Target::Task(second.id.clone()));
        cx.simulate_keystrokes("tab tab enter");
        assert!(tasks::load(home, &project.id).unwrap().tasks.iter().all(|task| task.id != second.id));
        click(cx, format!("board-end-{}", first.id));
        assert_eq!(tasks::load(home, &project.id).unwrap().tasks[0].state, TaskState::Closed);
    }

    #[gpui::test]
    fn board_retries_a_failed_report_through_the_project_runner(cx: &mut gpui::TestAppContext) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let project = project(home);
        let mut root = root(home, vec![]);
        let supervisor = root.live.supervisor_handle().unwrap();
        let coordinator = || {
            supervisor.start(&ProviderId("codex".into()), hisyocode_core::agent::StartParams {
                project: Some(hisyocode_core::agent::ProjectLaunch {
                    id: project.id.to_string(), instructions: None, coordinator: true,
                }),
                cwd: home.to_owned(),
                side_session: false,
                account_profile: None,
                additional_folders: vec![],
                model: None,
                permission_mode: PermissionMode::Supervised,
                initial_prompt: None,
                resume_native_id: None,
                fork_from_native_id: None,
                effort: None,
                service_tier: None,
                location: Location::Native,
            }).unwrap()
        };
        let broken = coordinator();
        supervisor.send(&broken, "/reply").unwrap();
        let (exited, stopped) = std::sync::mpsc::channel();
        let broken_thread = broken.clone();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if event.thread_id == broken_thread && matches!(event.event, AgentEvent::Exited { .. }) {
                let _ = exited.send(());
            }
        }));
        supervisor.stop(&broken).unwrap();
        stopped.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        supervisor.unsubscribe(subscription);
        let log = hisyocode_core::events::log_path(home, broken.as_str()).unwrap();
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        assert!(hisyocode_core::event_replay::load_meta(home, broken.as_str()).is_some());
        let ready = coordinator();
        let ready_key = ThreadKey::for_runtime("codex", ready.as_str());
        tasks::set_coordinator(home, &project.id, ThreadKey::for_runtime("codex", broken.as_str())).unwrap();
        let task = start(&root, &project, home, "Report");
        let ready_session = super::super::tests::session(ready.as_str(), "Coordinator", TurnStatus::Completed);
        root.list.upsert_provisional(&ready_key, ready_session);
        let until = |condition: &dyn Fn(&Board) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let board = tasks::load(home, &project.id).unwrap();
                if condition(&board) {
                    return board;
                }
                assert!(std::time::Instant::now() < deadline, "{board:?}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        let (view, cx) = cx.add_window_view(|_, _| root);
        view.update(cx, |root, cx| root.resume_interrupted_work(cx));
        let failed = until(&|board| board.delivery_error.is_some());
        assert_eq!(failed.tasks[0].id, task.id);
        assert_eq!(failed.tasks[0].reports.len(), 1);
        tasks::set_coordinator(home, &project.id, ready_key).unwrap();
        view.update(cx, |root, cx| {
            root.reload_agent_projects();
            root.open_project_board(project.id.clone());
            cx.notify();
        });
        click(cx, "board-retry");
        until(&|board| board.delivery_error.is_none() && board.tasks[0].reports.is_empty());
    }

    #[gpui::test]
    fn coordinator_launch_and_reselection_and_confirmation_setting(cx: &mut gpui::TestAppContext) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let project = project(home);
        let (view, cx) = cx.add_window_view(|_, _| root(home, vec![]));
        view.update(cx, |root, cx| {
            root.edit_agent_project(Some(project.id.clone()));
            cx.notify();
        });
        cx.simulate_keystrokes("shift-tab space");
        click(cx, "project-save");
        assert!(agent_projects::load(home, &project.id).unwrap().unwrap().confirm_tasks);
        view.update(cx, |root, cx| {
            root.open_project_board(project.id.clone());
            cx.notify();
        });
        click(cx, "board-coordinator");
        view.read_with(cx, |root, _| {
            assert!(root.new_thread.open);
            assert_eq!(Path::new(&root.new_thread.cwd), home);
            assert!(root.fresh_project_launch().unwrap().coordinator);
        });
        click(cx, "fresh-project");
        click(cx, "fresh-project-option-1");
        view.read_with(cx, |root, _| assert!(!root.fresh_project_launch().unwrap().coordinator));
        view.update(cx, |root, cx| {
            root.open_project_board(project.id.clone());
            cx.notify();
        });
        click(cx, "board-coordinator");
        view.update(cx, |root, _| {
            root.type_text("Coordinate this project");
            root.dispatch("composer.send").unwrap();
        });
        let board = tasks::load(home, &project.id).unwrap();
        let coordinator = board.coordinator.unwrap();
        view.update(cx, |root, cx| {
            root.reload_agent_projects();
            assert_eq!(root.displayed_key().as_ref(), Some(&coordinator));
            assert_eq!(root.coordinated_project(&coordinator), Some(&project.id));
            cx.notify();
        });
        click(cx, "thread-project-board");
        view.update(cx, |root, cx| {
            assert_eq!(root.project_board.as_ref().map(|dialog| &dialog.project), Some(&project.id));
            assert_eq!(root.sidebar_sections().iter().find(|(id, _, _)| id.ends_with("/coordinator")).unwrap().2, [coordinator.clone()]);
            root.sidebar.store.archive(coordinator.clone(), root.sidebar.now_ms);
            assert!(root.board_coordinator(root.agent_projects.board(&project.id).unwrap()).is_none());
            cx.notify();
        });
    }
}
