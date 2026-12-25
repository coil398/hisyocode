use super::*;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct AgySource {
    pub(super) thread_id: String,
    pub(super) native_id: Option<String>,
    pub(super) location: Location,
}

#[derive(Default)]
pub(super) struct AgySubagents {
    pub(super) source: Option<PanelSource<AgySource>>,
    pub(super) reader: Option<agy::Reader>,
    pub(super) children: Vec<agy::Child>,
    pub(super) worker: Option<std::sync::Arc<agy::WorkerState>>,
    pub(super) tab: Option<PanelTab>,
    pub(super) checked_at: Option<Instant>,
    pub(super) reading: bool,
    pub(super) error: Option<io::Error>,
}

impl RootView {
    pub(in crate::root) fn is_agy_panel_session(&self) -> bool {
        self.panel_session().is_some_and(|session| {
            matches!(session_list::runtime_name(&session.agent), "agy" | "antigravity")
        })
    }

    pub(in crate::root) fn agy_plan_for_panel(&self) -> Option<&agy::Handoff> {
        let state = &self.right_panel.agy;
        self.agy_tab()?;
        if !state.source.as_ref()?.same_thread(&self.agy_source()?) { return None; }
        state.worker.as_ref()?.latest_plan.as_ref()
    }

    fn agy_tab(&self) -> Option<PanelTab> {
        let tab = self.panel_tab();
        if matches!(tab, Some(PanelTab::Subagents | PanelTab::Worker | PanelTab::Plan)) {
            tab
        } else {
            self.plan_mode().then_some(PanelTab::Plan)
        }
    }

    pub(super) fn agy_source(&self) -> Option<PanelSource<AgySource>> {
        if !self.is_agy_panel_session() {
            return None;
        }
        if let Some(remote) = self.panel_remote_thread() {
            return Some(PanelSource::Remote(remote));
        }
        let session = self.panel_session()?;
        let info = self.live.thread_info(&session.id.0);
        Some(PanelSource::Local(AgySource {
            thread_id: session.id.0.clone(),
            native_id: info.and_then(|info| info.native_session_id.clone()),
            location: self.live.session_location(session),
        }))
    }

    pub(in crate::root) fn sync_agy_subagents(&mut self, cx: &mut Context<Self>) {
        enum AgyRead {
            Subagents(Vec<agy::Child>),
            Worker(Option<std::sync::Arc<agy::WorkerState>>),
        }

        let tab = self.agy_tab();
        if tab.is_none() {
            return;
        }
        let source = self.agy_source();
        let remote = match &source {
            Some(PanelSource::Remote(source)) => self.panel_remote_agent(source),
            _ => None,
        };
        let state = &mut self.right_panel.agy;
        if state.source.as_ref().zip(source.as_ref()).is_some_and(|(old, new)| old != new && old.same_thread(new)) {
            state.source = source.clone();
            state.reader = None;
            state.checked_at = None;
        }
        if state.source != source {
            *state = AgySubagents {
                source: source.clone(),
                tab,
                reading: state.reading,
                ..Default::default()
            };
        } else if state.tab != tab {
            state.tab = tab;
            state.checked_at = None;
            state.error = None;
        }
        if state.reading || state.checked_at.is_some_and(|at| {
            at.elapsed() < Duration::from_millis(super::super::REFRESH_TICK_MS)
        }) {
            return;
        }
        let Some(source) = source else { return };
        let home = self.term_base.clone();
        let want_worker = matches!(tab, Some(PanelTab::Worker | PanelTab::Plan));
        let readable = match &source {
            PanelSource::Local(_) => home.is_some(),
            PanelSource::Remote(_) => want_worker,
        };
        if !readable {
            return;
        }
        state.reading = true;
        let reader = state.reader.take();
        let previous_error = state.error.as_ref().map(ToString::to_string);
        cx.spawn(async move |view, cx| {
            let queried = source.clone();
            let (reader, result) = cx.background_executor().spawn(async move {
                let queried = match queried {
                    PanelSource::Remote(query) => {
                        let result = remote.ok_or_else(|| io::Error::other("接続先が見つかりません"))
                            .and_then(|agent| agent.agy_worker(&query.thread))
                            .map(AgyRead::Worker);
                        if let Err(error) = &result {
                            if previous_error.as_deref() != Some(error.to_string().as_str()) {
                                hisyocode_core::dlog::err("remote.agy_worker", &format!("thread={} {error}", query.thread.0));
                            }
                        }
                        return (None, result);
                    }
                    PanelSource::Local(query) => query,
                };
                let home = home.expect("local Antigravity home");
                let opened = match reader {
                    Some(reader) => Ok(Some(reader)),
                    None => {
                        let native_id = agy::conversation_id(&home, &queried.thread_id, queried.native_id);
                        native_id.map(|id| agy::Reader::open(&home, &queried.location, &id)).transpose()
                    }
                };
                let (reader, result) = match opened {
                    Ok(Some(mut reader)) => {
                        let payload = if want_worker {
                            reader.read_worker().map(AgyRead::Worker)
                        } else {
                            reader.read().map(AgyRead::Subagents)
                        };
                        (Some(reader), payload)
                    }
                    Ok(None) => (
                        None,
                        Ok(if want_worker {
                            AgyRead::Worker(None)
                        } else {
                            AgyRead::Subagents(Vec::new())
                        }),
                    ),
                    Err(error) => (None, Err(io::Error::other(error))),
                };
                if let Err(error) = &result {
                    if previous_error.as_deref() != Some(error.to_string().as_str()) {
                        hisyocode_core::dlog::err("agy.subagents.read", &format!("thread={} {error}", queried.thread_id));
                    }
                }
                (reader, result)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.agy;
                state.reading = false;
                if state.source.as_ref() != Some(&source) {
                    root.notify_right_panel(cx);
                    return;
                }
                state.reader = reader;
                if state.tab != tab {
                    root.sync_agy_subagents(cx);
                    return;
                }
                let first_read = state.checked_at.replace(Instant::now()).is_none();
                match result {
                    Ok(AgyRead::Subagents(children)) => {
                        let recovered = state.error.take().is_some();
                        if state.children != children || first_read || recovered {
                            state.children = children;
                            root.notify_right_panel(cx);
                        }
                    }
                    Ok(AgyRead::Worker(worker)) => {
                        let recovered = state.error.take().is_some();
                        if state.worker != worker || first_read || recovered {
                            state.worker = worker;
                            root.sync_plan_panel();
                            root.notify_right_panel(cx);
                        }
                    }
                    Err(error) => {
                        let changed = first_read
                            || state.error.as_ref().map(ToString::to_string) != Some(error.to_string());
                        state.error = Some(error);
                        if changed {
                            root.notify_right_panel(cx);
                        }
                    }
                }
            });
        }).detach();
    }

    pub(super) fn render_subagents_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        use session_list::RowStatus;

        let mut rows = panel_scroll("thread-subagents");
        let Some(parent) = self.panel_session() else {
            return rows.into_any_element();
        };
        let mut children = BTreeMap::new();
        if let Some((remote, _)) = self.panel_remote() {
            for thread in &remote.panel.threads {
                if let Some(child) = remote
                    .session(&thread.thread_id)
                    .filter(|session| session.parent.as_ref() == Some(&parent.id))
                {
                    children.insert(
                        child.id.0.as_str(),
                        (
                            child,
                            remote.key(&thread.thread_id),
                            remote.thread_status(&thread.thread_id),
                        ),
                    );
                }
            }
        } else {
            for child in subagents::children(&self.list.sessions, parent) {
                if hisyocode_core::threads::is_deleted(
                    self.sidebar.store.threads.get(&ThreadKey::of(child)),
                ) {
                    continue;
                }
                children.insert(
                    child.id.0.as_str(),
                    (child, ThreadKey::of(child), self.local_row_status(child)),
                );
            }
        }
        let panel = self.panel_remote().map_or(&self.live, |(remote, _)| &remote.panel);
        let mut known_ids: BTreeSet<_> = children.keys().copied().collect();
        known_ids.extend(children.values().filter_map(|(child, _, _)| {
            panel.thread_info(&child.id.0)?.native_session_id.as_deref()
        }));
        let agy = &self.right_panel.agy;
        let agy_children: Vec<_> = agy.children.iter()
            .filter(|child| known_ids.insert(child.id.as_str()))
            .collect();
        let parent_key = self.panel_key().unwrap_or_else(|| ThreadKey::of(parent));
        let external = self.shell_children(&parent_key);
        let report_children: BTreeMap<_, _> = external.iter()
            .filter_map(|child| Some((child.report_id.as_deref()?, child)))
            .collect();
        let mut linked_ids = BTreeSet::new();
        let stubs = self.history_stubs();
        let reports: Vec<_> = parent.turns.iter().enumerate().flat_map(|(pos, turn)| {
            stubs.and_then(|stubs| stubs.get(&pos)).into_iter().flat_map(|stub| &stub.reports)
                .chain(turn.items.iter().filter_map(|item| match item {
                    TurnItem::ProviderSubagent(report) => Some(report),
                    _ => None,
                }))
        })
            .filter(|report| !known_ids.contains(report.id.as_str()))
            .filter_map(|report| {
                let child = report_children.get(report.id.as_str()).copied();
                child.is_none_or(|child| linked_ids.insert(child.id.as_str()))
                    .then_some((report, child))
            })
            .collect();
        children.retain(|id, (child, _, _)| {
            !linked_ids.contains(id) && !panel.thread_info(&child.id.0)
                .and_then(|info| info.native_session_id.as_deref())
                .is_some_and(|id| linked_ids.contains(id))
        });
        let shell_children: Vec<_> = external.iter()
            .filter(|child| child.report_id.is_none()
                && !linked_ids.contains(child.id.as_str())
                && !known_ids.contains(child.id.as_str()))
            .collect();
        if children.is_empty() && reports.is_empty() && agy_children.is_empty() && shell_children.is_empty() {
            let message = if agy.reading && agy.checked_at.is_none() {
                Some("読み込み中…")
            } else if agy.error.is_some() {
                Some("サブエージェントを読み込めません")
            } else {
                None
            };
            return rows
                .when_some(message, |rows, message| rows.child(panel_message(message, theme)))
                .into_any_element();
        }

        if agy.error.is_some() {
            rows = rows.child(panel_message("サブエージェントを更新できませんでした", theme));
        }
        let elapsed = |status: RowStatus, start: Option<Timestamp>, end: Option<Timestamp>| {
            if let Some(start) = start.filter(|_| status == RowStatus::Running) {
                Some(self.elapsed_label(start, super::super::live_duration::Format::Japanese))
            } else {
                elapsed_time(start, end).map(|time| div().flex_shrink_0().child(time))
            }
        };
        let mut children: Vec<_> = children.into_values().collect();
        children.sort_by_key(|(child, _, status)| {
            (status.priority(), std::cmp::Reverse(child.updated_at))
        });
        for (index, (child, key, status)) in children.into_iter().enumerate() {
            let latest = child.turns.last();
            let activity = latest
                .into_iter()
                .flat_map(|turn| turn.items.iter().rev())
                .find_map(session_list::item_text)
                .unwrap_or_default();
            rows = rows.child(
                subagent_row(
                    ("child-thread", index),
                    self.presented_title(child),
                    (session_list::runtime_name(&child.agent), &session_list::agent_label(&child.agent)),
                    session_list::status_badge(status, theme),
                    elapsed(
                        status,
                        child.started_at,
                        latest
                            .and_then(|turn| turn.completed_at)
                            .or(child.updated_at),
                    ),
                    &activity,
                    theme,
                )
                .debug_selector(move || format!("child-thread-{index}"))
                .cursor_pointer()
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.select_key(&key);
                    cx.notify();
                })),
            );
        }

        for (index, (report, child)) in reports.into_iter().enumerate() {
            let status = provider_status(report.status);
            let key = (parent_key.clone(), report.id.clone());
            let expanded = child.is_none() && self.right_panel.expanded.contains(&key);
            let activity = child.and_then(|child| child.preview.as_deref()).unwrap_or(&report.summary);
            let title = report.title.as_deref().filter(|title| !title.is_empty()).unwrap_or("サブエージェント");
            let row = subagent_row(
                    ("provider-child", index),
                    title,
                    (session_list::runtime_name(&parent.agent), &session_list::agent_label(&parent.agent)),
                    session_list::status_badge(status, theme),
                    elapsed(status, report.started_at, Some(report.updated_at)),
                    activity,
                    theme,
                )
                .debug_selector(move || format!("provider-child-{index}"))
                .when(expanded && !report.summary.trim().is_empty(), |row| {
                    row.child(
                        div()
                            .debug_selector(move || format!("provider-child-summary-{index}"))
                            .w_full()
                            .min_w_0()
                            .text_color(rgb(theme.fg[1]))
                            .child(report.summary.clone()),
                    )
                });
            rows = rows.child(if let Some(child) = child.cloned() {
                row.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.open_shell_child(child.clone(), cx);
                }))
            } else {
                expandable_panel_row(row, key, cx)
            });
        }
        let parent_running = panel.thread_info(&parent.id.0).is_some_and(|info| matches!(
            info.status,
            hisyocode_core::agent::SessionStatus::Running | hisyocode_core::agent::SessionStatus::WaitingApproval,
        ));
        for child in agy_children {
            let status = provider_status(child.status(self.sidebar.now_ms, parent_running));
            let transcript = &child.transcript;
            let title = [&child.role, &child.type_name].into_iter()
                .map(|label| label.trim()).find(|label| !label.is_empty()).unwrap_or("サブエージェント");
            let model = transcript.model.as_deref().unwrap_or("Antigravity");
            let activity = transcript.items.last().and_then(session_list::item_text).unwrap_or_default();
            let key = (parent_key.clone(), child.id.clone());
            let expanded = self.right_panel.expanded.contains(&key);
            let id = child.id.clone();
            let row = subagent_row(
                gpui::SharedString::from(format!("agy-child-{id}")), title, ("agy", model), session_list::status_badge(status, theme),
                elapsed(status, transcript.started_at, transcript.updated_at), &activity, theme,
            )
            .debug_selector(move || format!("agy-child-{id}"))
            .when(expanded, |row| {
                row.child(agy_subagent_detail(child, self.sidebar.now_ms, theme))
            });
            rows = rows.child(expandable_panel_row(row, key, cx));
        }
        for (index, child) in shell_children.into_iter().enumerate() {
            let status = provider_status(child.status);
            let provider = child.source.provider();
            let label = match child.status {
                subagents::Status::Attention => "失敗",
                _ => status.label(),
            };
            let duration = child.started_at.filter(|_| status == RowStatus::Running || child.finished_at.is_some())
                .and_then(|start| elapsed(status, Some(start), child.finished_at));
            let mut row = subagent_row(
                ("shell-child", index), &child.title,
                (provider, child.model.as_deref().unwrap_or_else(|| crate::live::provider_label(provider))),
                session_list::status_badge_label(status, label, theme),
                duration, child.preview.as_deref().unwrap_or_default(), theme,
            );
            let usage = child.tokens.map(|tokens| format!("{} tokens", hisyocode_core::usage::format_usage_tokens(tokens)));
            let usage = usage.as_deref().into_iter().chain(child.cost.as_deref()).collect::<Vec<_>>().join(" · ");
            if !usage.is_empty() {
                row = row.child(single_line(usage).w_full().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])));
            }
            let child = child.clone();
            rows = rows.child(row.debug_selector(move || format!("shell-child-{index}"))
                .cursor_pointer()
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| root.open_shell_child(child.clone(), cx))));
        }
        rows.into_any_element()
    }

    pub(super) fn render_agy_worker_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        use session_list::RowStatus;

        let mut rows = panel_scroll("agy-worker-panel");
        let Some(parent) = self.panel_session() else {
            return rows.into_any_element();
        };
        let agy = &self.right_panel.agy;
        if let Some(link_error) = agy.error.as_ref().and_then(io::Error::get_ref)
            .and_then(|error| error.downcast_ref::<agy::WorkerLogLinkError>())
        {
            let message = match link_error {
                agy::WorkerLogLinkError::OutsideBrain => "記録のリンク先が範囲外",
                agy::WorkerLogLinkError::Broken => "記録のリンク切れ",
            };
            return rows.child(panel_message(message, theme)).into_any_element();
        }
        let Some(worker) = agy.worker.as_ref() else {
            let message = if agy.reading && agy.checked_at.is_none() {
                "読み込み中…"
            } else if agy.error.is_some() {
                "ワーカーの記録を読めません"
            } else {
                "まだ記録がありません"
            };
            return rows.child(panel_message(message, theme)).into_any_element();
        };

        let (info, status) = if let Some((remote, thread)) = self.panel_remote() {
            (remote.panel.thread_info(&thread.0), remote.thread_status(thread))
        } else {
            (self.live.thread_info(&parent.id.0), self.local_row_status(parent))
        };
        let parent_running = info.is_some_and(|info| {
            matches!(
                info.status,
                hisyocode_core::agent::SessionStatus::Running
                    | hisyocode_core::agent::SessionStatus::WaitingApproval
            )
        }) || status == RowStatus::Running;
        let badge_status = if parent_running {
            RowStatus::Running
        } else {
            status
        };
        let parent_key = self.panel_key().unwrap_or_else(|| ThreadKey::of(parent));

        if agy.error.is_some() {
            rows = rows.child(panel_message("ワーカーの記録を更新できません", theme));
        }
        rows = rows.child(worker_summary_card(
            worker,
            parent_running,
            badge_status,
            self.sidebar.now_ms,
            theme,
        ));
        if !worker.checklist.is_empty() {
            rows = rows.child(worker_steps_card(&worker.checklist, theme));
        }
        if !worker.models.is_empty() {
            rows = rows.child(worker_models_card(&worker.models, theme));
        }
        if let Some(plan) = &worker.latest_plan {
            let key = (parent_key.clone(), "worker:plan".into());
            let expanded = self.right_panel.expanded.contains(&key);
            rows = rows.child(expandable_panel_row(
                worker_handoff_card(
                    "agy-worker-plan",
                    "最新の計画",
                    plan,
                    self.sidebar.now_ms,
                    expanded,
                    theme,
                ),
                key,
                cx,
            ));
        }
        if let Some(handback) = &worker.latest_handback {
            let key = (parent_key.clone(), "worker:handback".into());
            let expanded = self.right_panel.expanded.contains(&key);
            rows = rows.child(expandable_panel_row(
                worker_handoff_card(
                    "agy-worker-handback",
                    "差し戻し理由",
                    handback,
                    self.sidebar.now_ms,
                    expanded,
                    theme,
                ),
                key,
                cx,
            ));
        }
        if !worker.runs.is_empty() {
            let mut list = div()
                .id("agy-worker-runs")
                .debug_selector(|| "agy-worker-runs".into())
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_1()
                .mt_2()
                .child(panel_heading("動き", theme));
            for run in &worker.runs {
                let key = (parent_key.clone(), format!("worker-run:{}", run.id));
                let expanded = self.right_panel.expanded.contains(&key);
                let id = run.id.clone();
                let row = div()
                    .id(gpui::SharedString::from(format!("agy-worker-run-{id}")))
                    .debug_selector(move || format!("agy-worker-run-{id}"))
                    .w_full()
                    .flex_shrink_0()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_2()
                    .py_2()
                    .rounded(crate::theme::R_SM)
                    .hover(|row| row.bg(rgb(theme.bg[2])))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                single_line(worker_role_label(run.role).to_owned())
                                    .font_weight(gpui::FontWeight::SEMIBOLD),
                            )
                            .child(
                                single_line(format!(
                                    "{} · {} ステップ · {}",
                                    run.model,
                                    run.steps,
                                    elapsed_time(run.started_at, run.updated_at).unwrap_or_default(),
                                ))
                                .flex_1()
                                .text_size(crate::theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1])),
                            ),
                    )
                    .when_some(
                        run.actions
                            .last()
                            .or(run.handoff.as_ref())
                            .or(run.note.as_ref()),
                        |row, preview| {
                            row.child(
                                single_line(preview.clone())
                                    .text_size(crate::theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[1])),
                            )
                        },
                    )
                    .when(expanded, |row| row.child(worker_run_detail(run, theme)));
                list = list.child(expandable_panel_row(row, key, cx));
            }
            rows = rows.child(list);
        }
        rows.into_any_element()
    }
}

fn worker_summary_card(
    worker: &agy::WorkerState,
    parent_running: bool,
    badge_status: session_list::RowStatus,
    now: Timestamp,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let phase = match (worker.current_role, parent_running) {
        (Some(agy::WorkerRole::Worker), true) => "ワーカー実行中",
        (Some(agy::WorkerRole::Planner), true) => "プランナー検討中",
        (Some(agy::WorkerRole::Single) | None, true) => "実行中",
        (Some(agy::WorkerRole::Worker), false) => "ワーカー",
        (Some(agy::WorkerRole::Planner), false) => "プランナー",
        (Some(agy::WorkerRole::Single), false) => "単一モデル",
        (None, false) => "待機中",
    };
    let mut step_summary = format!("合計 {} ステップ", worker.total_steps);
    if let Some(model) = &worker.current_model {
        step_summary = format!("{model} · {step_summary}");
    }
    let updated = elapsed_time(worker.updated_at, Some(now)).map(|time| format!("更新 {time}前"));
    let switches = worker.orchestrator.then(|| format!("引き継ぎ {} · 差し戻し {}", worker.handoffs, worker.handbacks));
    let meta = updated.into_iter().chain(switches).collect::<Vec<_>>().join(" · ");
    div()
        .id("agy-worker-summary")
        .debug_selector(|| "agy-worker-summary".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_1()
        .p_2()
        .rounded(crate::theme::R_SM)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(crate::ui::provider_logo("agy", px(14.)))
                .child(
                    single_line(phase)
                        .flex_1()
                        .font_weight(gpui::FontWeight::SEMIBOLD),
                )
                .child(session_list::status_badge(badge_status, theme)),
        )
        .child(
            single_line(step_summary)
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[1])),
        )
        .when(!meta.is_empty(), |card| card.child(
            single_line(meta)
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[2])),
        ))
}

fn worker_steps_card(steps: &[agy::WorkStep], theme: Theme) -> gpui::Stateful<gpui::Div> {
    let done = steps
        .iter()
        .filter(|step| step.status == agy::StepStatus::Done)
        .count();
    let heading_label = format!("ステップ（{done}/{}）", steps.len());
    div()
        .id("agy-worker-steps")
        .debug_selector(|| "agy-worker-steps".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_2()
        .p_2()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.card))
        .child(
            div()
                .text_size(crate::theme::TEXT_XS)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme.fg[0]))
                .child(heading_label),
        )
        .children(steps.iter().enumerate().map(|(index, step)| {
            let (mark, mark_color, text_color) = match step.status {
                agy::StepStatus::Done => (Some(Icon::Check), theme.success, theme.fg[1]),
                agy::StepStatus::InProgress => (Some(Icon::LoaderCircle), theme.info, theme.fg[0]),
                agy::StepStatus::Failed => (Some(Icon::X), theme.danger, theme.danger),
                agy::StepStatus::Skipped => (Some(Icon::Minus), theme.fg[2], theme.fg[2]),
                agy::StepStatus::Pending => (None, theme.fg[2], theme.fg[1]),
            };
            div()
                .id(("agy-worker-step", index))
                .flex()
                .items_start()
                .gap_2()
                .text_size(crate::theme::TEXT_XS)
                .child(div().size(px(14.)).flex_shrink_0().flex().items_center().justify_center()
                    .when_some(mark, |slot, mark| slot.child(crate::ui::icon(mark, px(14.), mark_color)))
                    .when(mark.is_none(), |slot| slot.child(crate::theme::dot(mark_color))))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(rgb(text_color))
                        .when(step.status == agy::StepStatus::InProgress, |label| {
                            label.font_weight(gpui::FontWeight::SEMIBOLD)
                        })
                        .child(step.title.clone()),
                )
        }))
}

fn worker_models_card(models: &[agy::ModelStats], theme: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("agy-worker-models")
        .debug_selector(|| "agy-worker-models".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_2()
        .p_2()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.card))
        .child(
            div()
                .text_size(crate::theme::TEXT_XS)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme.fg[0]))
                .child("モデル内訳"),
        )
        .children(models.iter().enumerate().map(|(index, stat)| {
            let role = worker_role_label(stat.role);
            let tokens = format!(
                "入力 {} · キャッシュ {} · 出力 {}",
                format_compact_tokens(stat.input_tokens),
                format_compact_tokens(stat.cache_read_tokens),
                format_compact_tokens(stat.output_tokens),
            );
            div()
                .id(("agy-worker-model", index))
                .flex()
                .flex_col()
                .gap_1()
                .py_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(crate::theme::TEXT_XS)
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .rounded(crate::theme::R_SM)
                                .bg(rgb(theme.bg[2]))
                                .text_color(rgb(theme.fg[0]))
                                .child(role),
                        )
                        .child(
                            single_line(stat.model.clone())
                                .flex_1()
                                .text_color(rgb(theme.fg[0])),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(rgb(theme.fg[1]))
                                .child(format!("{} ステップ", stat.steps)),
                        ),
                )
                .child(
                    single_line(tokens)
                        .text_size(crate::theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[2])),
                )
        }))
}

fn worker_handoff_card(
    id: &'static str,
    title: &'static str,
    handoff: &agy::Handoff,
    now: Timestamp,
    expanded: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let step = handoff.step_index.saturating_add(1);
    let mut meta = format!("ステップ {step}");
    if let Some(at) = handoff.at {
        if let Some(time) = elapsed_time(Some(at), Some(now)) {
            meta.push_str(&format!(" · {time}前"));
        }
    }
    div()
        .id(id)
        .debug_selector(move || id.into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_2()
        .p_2()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.card))
        .hover(|card| card.bg(rgb(theme.bg[2])))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_size(crate::theme::TEXT_XS)
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.fg[0]))
                        .child(title),
                )
                .child(
                    single_line(meta)
                        .flex_1()
                        .text_color(rgb(theme.fg[2])),
                ),
        )
        .when(!expanded, |card| {
            card.child(
                single_line(handoff.text.clone())
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1])),
            )
        })
        .when(expanded, |card| {
            card.child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(handoff.text.clone()),
            )
        })
}

fn worker_run_detail(run: &agy::WorkerRun, theme: Theme) -> gpui::Div {
    let id = run.id.clone();
    div()
        .debug_selector(move || format!("agy-worker-run-detail-{id}"))
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .pt_1()
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .when_some(run.handoff.as_ref(), |detail, handoff| {
            detail.child(
                div()
                    .whitespace_normal()
                    .text_color(rgb(theme.fg[0]))
                    .child(format!("引き継ぎ: {handoff}")),
            )
        })
        .when_some(run.note.as_ref(), |detail, note| {
            detail.child(div().whitespace_normal().child(format!("メモ: {note}")))
        })
        .children(run.actions.iter().map(|action| single_line(action.clone())))
}

fn worker_role_label(role: agy::WorkerRole) -> &'static str {
    match role {
        agy::WorkerRole::Planner => "プランナー",
        agy::WorkerRole::Worker => "ワーカー",
        agy::WorkerRole::Single => "モデル",
    }
}

fn format_compact_tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}
