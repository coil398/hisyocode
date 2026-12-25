use super::*;

#[derive(Clone, Copy)]
pub(in crate::root) struct HeaderContextUsage {
    pub(in crate::root) used: u64,
    pub(in crate::root) max: Option<u64>,
    pub(in crate::root) threshold: Option<u64>,
}

pub(in crate::root) struct ThreadHeaderUsage {
    pub(in crate::root) context: Option<HeaderContextUsage>,
    pub(in crate::root) agy_tokens: Option<u64>,
    pub(in crate::root) breakdown: Option<Arc<ThreadBreakdown>>,
    pub(in crate::root) turns: usize,
    pub(in crate::root) lines: Vec<String>,
}

pub(in crate::root) struct ThreadHeaderData<'a> {
    pub(in crate::root) session: Option<&'a Session>,
    pub(in crate::root) remote: Option<(&'a RemotePanel, &'a ThreadId)>,
    pub(in crate::root) live: Option<&'a hisyocode_core::agent::ThreadInfo>,
    pub(in crate::root) agent: Option<(std::borrow::Cow<'a, str>, String)>,
    pub(in crate::root) limits: Option<usage_view::ThreadLimit<'a>>,
    pub(in crate::root) usage: Option<ThreadHeaderUsage>,
    /// 新規スレッド画面。入力欄で選んでいるエージェント・アカウント・フォルダを出す。
    pub(in crate::root) fresh: bool,
}

const THREAD_INFO_ITEMS: [(&str, &str, ThreadInfoItem); 9] = [
    ("identity", "エージェントと場所", ThreadInfoItem::Identity),
    ("account", "アカウント", ThreadInfoItem::Account),
    ("folder", "フォルダ", ThreadInfoItem::Folder),
    ("branch", "ブランチ", ThreadInfoItem::Branch),
    ("changes", "変更", ThreadInfoItem::Changes),
    ("editor", "エディタで開く", ThreadInfoItem::Editor),
    ("model", "モデルとコンテキスト", ThreadInfoItem::Model),
    ("usage", "使用量", ThreadInfoItem::Usage),
    ("cost", "費用の内訳", ThreadInfoItem::Cost),
];

pub(in crate::root) const THREAD_INFO_WIDTH: f32 = 320.;

pub(in crate::root) const THREAD_INFO_PILL_WIDTH: f32 = 272.;

impl RootView {
    pub(in crate::root) fn close_thread_info(&mut self) {
        if std::mem::take(&mut self.thread_info_open) {
            self.thread_info_items_open = false;
            self.project_git.picker = false;
        }
    }
}

impl RootView {
    pub(crate) fn local_thread_limit(&self, session: &Session) -> Option<usage_view::ThreadLimit<'_>> {
        let location = self.live.session_location(session);
        let provider = session_list::runtime_name(&session.agent);
        // OpenCode の利用枠は Go だけ。Go 以外のモデルのスレッドには出さない。
        if provider == "opencode" && session.model.provider.as_deref() != Some("opencode-go") {
            return None;
        }
        self.usage_page.thread_limit(None, &self.live, &location, provider, self.thread_account_profile(session))
    }

    /// モデル選択のアカウント行に出す、そのアカウントの使用量。
    pub(crate) fn account_usage_tooltip(&self, provider: &str, account: Option<&str>) -> String {
        let location = self.composer_location();
        let limit = match self.composer_remote() {
            Some(remote) => self.usage_page.thread_limit(Some(&remote.remote.id), &remote.panel, &location, provider, account),
            None => self.usage_page.thread_limit(None, &self.live, &location, provider, account),
        };
        limit.map_or_else(|| "使用量はまだ届いていません".into(), |limit| limit.tooltip_text(self.sidebar.now_ms))
    }

    pub(in crate::root) fn thread_header_data(&self) -> ThreadHeaderData<'_> {
        if self.new_thread.open {
            return self.fresh_header_data();
        }
        let remote = self.selected_remote();
        let session = self.transcript_session();
        let remote_info = remote.and_then(|(remote, thread)| {
            remote.panel.threads.iter().find(|info| &info.thread_id == thread)
        });
        let live = match remote {
            Some((remote, _)) => remote_info.filter(|_| remote.connected()),
            None => session.and_then(|session| self.live.thread_info(&session.id.0)),
        };
        let agent = session.map(|session| {
            (session_list::runtime_name(&session.agent).into(), session_list::agent_label(&session.agent))
        }).or_else(|| live.map(|info| {
            let id = info.provider.as_str();
            (id.into(), crate::live::provider_label(id).to_owned())
        }));
        let limits = match remote {
            Some((remote, _)) => remote_info.and_then(|info| {
                self.usage_page.thread_limit(
                    Some(&remote.remote.id), &remote.panel, &info.location,
                    info.provider.as_str(), info.account_profile.as_deref(),
                )
            }),
            None => session.and_then(|session| self.local_thread_limit(session)),
        };
        let usage = session.map(|session| self.thread_header_usage(session, remote, limits.as_ref().map(|limit| limit.snapshot)));
        ThreadHeaderData { session, remote, live, agent, limits, usage, fresh: false }
    }

    fn fresh_header_data(&self) -> ThreadHeaderData<'_> {
        let provider = self.composer_provider();
        let agent = provider.as_ref().map(|id| {
            (id.as_str().to_owned().into(), crate::live::provider_label(id.as_str()).to_owned())
        });
        let limits = provider.as_ref().filter(|id| {
            // OpenCode の利用枠は Go だけ。
            id.as_str() != "opencode" || self.current_model_id().is_some_and(|model| model.starts_with("opencode-go/"))
        }).and_then(|id| {
            let location = self.composer_location();
            let account = self.new_thread.account_profile.as_deref();
            match self.composer_remote() {
                Some(remote) => self.usage_page.thread_limit(Some(&remote.remote.id), &remote.panel, &location, id.as_str(), account),
                None => self.usage_page.thread_limit(None, &self.live, &location, id.as_str(), account),
            }
        });
        let usage = ThreadHeaderUsage { context: None, agy_tokens: None, breakdown: None, turns: 0, lines: Vec::new() };
        ThreadHeaderData { session: None, remote: None, live: None, agent, limits, usage: Some(usage), fresh: true }
    }

    pub(in crate::root) fn render_thread_goal(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        use crate::theme::{R_CHIP, SP_1, SP_2, SP_3, SP_4, SP_8, TEXT_XS};
        use hisyocode_core::session::{duration_text, GoalStatus::*};
        use hisyocode_core::usage::{format_context_tokens, used_percentage};
        let goal = self.transcript_session()?.goal.as_ref()?;
        let theme = Theme::current();
        let (label, color, action) = match goal.status {
            Active => ("目標を追跡中", theme.success, Some(GoalAction::Pause)),
            Paused => ("一時停止中", theme.warn, Some(GoalAction::Resume)),
            Blocked => ("停止中", theme.warn, Some(GoalAction::Resume)),
            UsageLimited => ("利用枠で停止中", theme.warn, Some(GoalAction::Resume)),
            BudgetLimited => ("上限で停止中", theme.warn, Some(GoalAction::Resume)),
            Complete => ("目標を達成", theme.success, None),
        };
        let tokens = |value| format_context_tokens(Some(value));
        let progress = used_percentage(goal.tokens_used, goal.token_budget);
        let usage = if let Some(budget) = goal.token_budget {
            let used_and_budget = format!("{} / {}", tokens(goal.tokens_used), tokens(budget));
            Some(progress.map_or_else(|| used_and_budget.clone(), |percent| format!("{used_and_budget} ({percent:.0}%)")))
        } else {
            (goal.tokens_used > 0).then(|| format!("{} トークン", tokens(goal.tokens_used)))
        };
        let actions = self.goal_thread().is_some().then_some(action.into_iter().chain([GoalAction::Clear]));
        let text = |id, value: String| {
            crate::theme::single_line(value.clone()).flex_shrink_0().debug_selector(move || format!("{id}-{value}"))
        };
        Some(div().id("thread-goal-banner").debug_selector(|| "thread-goal-banner".into())
            .flex().flex_wrap().items_center().gap(SP_2).px(SP_4).py(SP_1)
            .flex_shrink_0().text_size(TEXT_XS).text_color(rgb(theme.fg[1])).bg(rgb(theme.bg[1]))
            .child(text("thread-goal-status", label.into()).px(SP_2).rounded(R_CHIP)
                .text_color(rgb(color)).bg(rgb(theme.bg[2])))
            .child(div().id("thread-goal-objective").debug_selector(|| "thread-goal-objective".into())
                .flex_1().min_w(SP_3).overflow_hidden()
                .tooltip(crate::theme::tooltip(goal.objective.clone())).child(crate::theme::single_line(goal.objective.clone())))
            .children(usage.map(|value| text("thread-goal-tokens", value)))
            .children(progress.map(|percent| div().id("thread-goal-progress").debug_selector(|| "thread-goal-progress".into())
                .flex_shrink_0().w(SP_8).h(px(3.)).rounded_full().bg(rgb(theme.line))
                .child(div().h_full().w(gpui::relative((percent / 100.) as f32)).rounded_full().bg(rgb(color)))))
            .children((goal.time_used_seconds > 0)
                .then(|| text("thread-goal-time", duration_text(goal.time_used_seconds.saturating_mul(1000)))))
            .children(actions.into_iter().flatten().map(|action| {
                crate::ui::compact_button(action.command(), action.label(), crate::ui::ButtonVariant::Secondary, false, true, theme)
                    .flex_shrink_0().debug_selector(move || action.command().into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch(action.command()).err();
                        cx.notify();
                    }))
            })))
    }

    pub(in crate::root) fn toggle_thread_info(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.dispatch("detail.info");
        if self.thread_info_open {
            self.sync_session_prompts(cx);
        }
        self.ensure_focus(cx).focus(window);
        cx.notify();
    }

    pub(in crate::root) fn render_thread_info_popover(
        &self,
        data: &ThreadHeaderData<'_>,
        window: &Window,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let prefs = &self.fill.prefs.thread_info;
        let viewport = window.viewport_size();
        let margin = (crate::theme::SP_2 + window.client_inset().unwrap_or_default()) * 2.;
        let header_height = crate::theme::TOPBAR_H.to_pixels(window.rem_size());
        crate::ui::popover_surface(theme).id("thread-info-popover")
            .debug_selector(|| "thread-info-popover".into())
            .w(px(THREAD_INFO_WIDTH).min((viewport.width - margin).max(px(0.))))
            .max_h((viewport.height - header_height * 2. - margin).max(px(0.)))
            .overflow_y_scroll().p(crate::theme::SP_3).flex().flex_col().gap_2()
            .text_size(crate::theme::TEXT_XS)
            .child(self.render_thread_info(data, true, cx))
            .child(div().flex().flex_col().flex_shrink_0().gap_2()
                .border_t_1().border_color(rgb(theme.line)).pt_2()
                .child(self.render_thread_info_toggle("visible", "フロートを表示", None, prefs.visible, theme, cx))
                .when(prefs.visible, |controls| {
                    controls.child(div().flex().child(
                        crate::ui::compact_button("thread-info-items", "フロートの項目",
                            ButtonVariant::Ghost, self.thread_info_items_open, true, theme)
                            .debug_selector(|| "thread-info-items".into())
                            .px_0()
                            .child(disclosure_icon(self.thread_info_items_open, theme))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.thread_info_items_open = !root.thread_info_items_open;
                                cx.notify();
                            }))
                    ))
                    .when(self.thread_info_items_open, |controls| {
                        controls.children(THREAD_INFO_ITEMS.iter().map(|&(id, label, item)| {
                            self.render_thread_info_toggle(id, label, Some(item), !prefs.hidden.contains(&item), theme, cx)
                        }))
                    })
                }))
    }

    fn render_thread_info_toggle(
        &self,
        id: &'static str,
        label: &'static str,
        item: Option<ThreadInfoItem>,
        enabled: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div().flex().items_center().justify_between().gap_2().child(label)
            .child(crate::ui::toggle_switch(format!("thread-info-toggle-{id}"), label, enabled, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let prefs = &mut root.fill.prefs.thread_info;
                    if let Some(item) = item {
                        if !prefs.hidden.remove(&item) {
                            prefs.hidden.insert(item);
                        }
                    } else {
                        prefs.visible = !prefs.visible;
                        if !prefs.visible {
                            root.thread_info_items_open = false;
                            root.project_git.picker = false;
                        }
                    }
                    if root.state_writer.is_some() || root.desktop_services {
                        root.last_error = root.save_ui_preferences().err();
                    }
                    cx.notify();
                })))
    }

    pub(in crate::root) fn show_thread_info_card(&self, has_limits: bool) -> bool {
        let prefs = &self.fill.prefs.thread_info;
        prefs.visible && THREAD_INFO_ITEMS.iter().any(|(_, _, item)| {
            !prefs.hidden.contains(item) && (*item != ThreadInfoItem::Usage || has_limits)
        })
            && (self.displayed_key().is_some() || self.new_thread.open) && self.file_view().is_none()
            && !self.displaying_hermes() && !self.displaying_web_plugin()
    }

    pub(crate) fn thread_info_card_collapsed(&self) -> bool {
        !self.fill.prefs.thread_info.expanded
            && (self.fill.prefs.thread_info.collapsed || !self.thread_info_card_wide)
    }

    pub(in crate::root) fn thread_limits_can_appear(&self) -> bool {
        !self.settings.open && !self.usage_page.open
            && (self.thread_info_open || self.show_thread_info_card(true))
    }

    pub(in crate::root) fn show_thread_info_cost(&self) -> bool {
        self.thread_info_open
            || self.show_thread_info_card(false)
                && !self.fill.prefs.thread_info.hidden.contains(&ThreadInfoItem::Cost)
    }

    pub(in crate::root) fn render_thread_info_card(
        &self,
        data: &ThreadHeaderData<'_>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let collapsed = self.thread_info_card_collapsed();
        let view_height = window.viewport_size().height;
        let shell = div().id("thread-info-card-shell")
            .debug_selector(|| "thread-info-card-shell".into())
            .flex().flex_col().min_w_0().min_h_0().max_w_full().overflow_hidden()
            .child(if collapsed {
                self.render_thread_info_pill(data, cx).into_any_element()
            } else {
                crate::ui::thread_info_float_surface(theme).id("thread-info-card")
                    .debug_selector(|| "thread-info-float-card".into())
                    .w(px(THREAD_INFO_WIDTH)).max_w_full().min_h_0().max_h_full()
                    .overflow_y_scroll().p(crate::theme::SP_3).text_size(crate::theme::TEXT_XS)
                    .child(div().flex().justify_end().pb_1()
                        .child(icon_button("thread-info-collapse", Icon::Minimize2, "縮小",
                            ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "thread-info-collapse".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.fill.prefs.thread_info.collapsed = true;
                                root.fill.prefs.thread_info.expanded = false;
                                root.project_git.picker = false;
                                root.thread_info_animation_started = Some(Instant::now());
                                root.thread_info_animation_revision = root.thread_info_animation_revision.wrapping_add(1);
                                if root.state_writer.is_some() || root.desktop_services {
                                    root.last_error = root.save_ui_preferences().err();
                                }
                                cx.notify();
                            }))))
                    .child(self.render_thread_info(data, false, cx))
                    .into_any_element()
            });
        let animate = self.thread_info_animation_started.is_some_and(|started| {
            started.elapsed() < crate::theme::MOTION_BASE
                && (!self.desktop_services || window.is_window_active())
                && (!self.desktop_services || !crate::theme::reduce_motion(cx))
        });
        if animate {
            shell.with_animation(("thread-info-animation", self.thread_info_animation_revision), Animation::new(crate::theme::MOTION_BASE)
                .with_easing(crate::theme::ease_out), move |shell, progress| {
                let from_width = if collapsed { THREAD_INFO_WIDTH } else { THREAD_INFO_PILL_WIDTH };
                let to_width = if collapsed { THREAD_INFO_PILL_WIDTH } else { THREAD_INFO_WIDTH };
                let from_height = if collapsed { view_height * 0.35 } else { px(36.) };
                let to_height = if collapsed { px(36.) } else { view_height * 0.35 };
                shell.w(px(from_width + (to_width - from_width) * progress))
                    .max_h(from_height + (to_height - from_height) * progress)
                    .opacity(0.7 + progress * 0.3)
            })
            .into_any_element()
        } else {
            if collapsed {
                shell.w(px(THREAD_INFO_PILL_WIDTH)).h(px(36.)).max_h(px(36.)).into_any_element()
            } else {
                shell.w(px(THREAD_INFO_WIDTH)).max_w_full().max_h_full().into_any_element()
            }
        }
    }

    fn render_thread_info_pill(
        &self,
        data: &ThreadHeaderData<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let logo = data.agent.as_ref().and_then(|(id, _)| crate::ui::provider_logo(id, px(15.)));
        let model = self.current_model_label().unwrap_or_else(|| self.label("スレッド情報").into());
        let context = data.usage.as_ref().and_then(|usage| {
            let context = usage.context?;
            hisyocode_core::usage::used_percentage(context.used, context.max)
                .map(|percent| format!("{percent:.0}%"))
        });
        let rate = data.limits.as_ref().and_then(|limits| {
            limits.snapshot.windows.iter()
                .find(|window| window.window_minutes == Some(300))
                .or_else(|| limits.snapshot.windows.first())
                .map(|window| format!("{} {:.0}%", hisyocode_core::usage::window_label(window), window.used_percent))
        });
        let cost = data.usage.as_ref().and_then(|usage| {
            usage.breakdown.as_ref().and_then(|usage| Self::thread_cost_label(&usage.total))
        });
        let summary = [Some(model), context, rate, cost]
            .into_iter().flatten().collect::<Vec<_>>().join(" · ");
        crate::ui::popover_surface(theme).id("thread-info-pill")
            .debug_selector(|| "thread-info-pill".into())
            .w(px(THREAD_INFO_PILL_WIDTH)).max_w_full().h(px(36.))
            .px_2().flex().items_center().gap_2().overflow_hidden()
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.fill.prefs.thread_info.collapsed = false;
                root.fill.prefs.thread_info.expanded = true;
                root.thread_info_animation_started = Some(Instant::now());
                root.thread_info_animation_revision = root.thread_info_animation_revision.wrapping_add(1);
                if root.state_writer.is_some() || root.desktop_services {
                    root.last_error = root.save_ui_preferences().err();
                }
                cx.notify();
            }))
            .children(logo)
            .child(crate::theme::single_line(summary).flex_1().min_w_0().text_size(crate::theme::TEXT_MICRO))
            .child(icon_button("thread-info-expand", Icon::Maximize2, "拡大",
                ButtonVariant::Ghost, false, true, theme)
                .debug_selector(|| "thread-info-expand".into()))
    }

    fn render_thread_info(
        &self,
        data: &ThreadHeaderData<'_>,
        popover: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ThreadHeaderData { session, remote, live, agent, limits, usage, fresh } = data;
        let fresh = *fresh;
        let visible = |item| popover || !self.fill.prefs.thread_info.hidden.contains(&item);
        let picker_open = self.project_git.picker && popover == self.thread_info_open;
        let theme = Theme::current();
        let fresh_remote = fresh && self.composer_remote().is_some();
        let location = live.map(|info| &info.location).or_else(|| session.and_then(|session| session.location.as_ref()));
        let location_name = match remote {
            _ if fresh => self.composer_location_label(),
            Some((remote, _)) => location.map_or_else(|| remote.remote.name.clone(), |loc| remote.location_label(loc)),
            None => crate::live::location_label(location.unwrap_or(&Location::Native)),
        };
        let identity = match &agent {
            Some((_, agent)) => session_list::join_meta([agent.as_str(), &location_name]),
            None => location_name,
        };
        let account = agent.as_ref()
            .filter(|(id, _)| visible(ThreadInfoItem::Account) && hisyocode_core::providers::account_profiles::supported(id))
            .and_then(|(id, _)| match remote {
                _ if fresh_remote => Some(hisyocode_core::providers::account_profiles::display_name(
                    &Default::default(), self.new_thread.account_profile.as_deref())),
                _ if fresh => Some(self.account_label(id, self.new_thread.account_profile.as_deref())),
                // Labels live on the other PC, so a remote thread shows the folder name.
                Some(_) => live.map(|info| hisyocode_core::providers::account_profiles::display_name(
                    &Default::default(), info.account_profile.as_deref())),
                None => session.map(|session| self.account_label(id, self.thread_account_profile(session))),
            });
        let fresh_cwd = fresh.then(|| PathBuf::from(self.new_thread.cwd.trim()));
        let cwd = session.and_then(|session| session.cwd.as_ref()).or(fresh_cwd.as_ref());
        let remote_target = remote.is_some() || fresh_remote;
        let branches = self.project_git.branches.as_ref();
        let branch = match (branches, session) {
            (Some(branches), _) => Some(branches.current.as_deref().unwrap_or("detached HEAD")),
            (None, Some(session)) => self.git_status.as_ref()
                .filter(|_| remote.is_none() && session.cwd == self.git_status_cwd)
                .and_then(|git| git.branch.as_deref())
                .or_else(|| session.git.as_ref().and_then(|git| git.branch.as_deref())),
            _ => None,
        };
        let editor_path = cwd.filter(|_| !remote_target && visible(ThreadInfoItem::Editor)).and_then(|cwd| {
            let project = Self::local_project(cwd, self.composer_location()).ok()?;
            hisyocode_core::project::project_files::filesystem_root(&project).ok()
        });
        let folder_visible = visible(ThreadInfoItem::Folder) && cwd.is_some_and(|cwd| !cwd.as_os_str().is_empty());
        let mut editor = editor_path.map(|path| {
            icon_button("thread-info-editor", Icon::ExternalLink, "エディタで開く",
                ButtonVariant::Ghost, false, true, theme)
                .debug_selector(|| "thread-info-editor".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.close_thread_info();
                    root.last_error = root.command_with_value("file.openEditor", &path.to_string_lossy()).err();
                    cx.notify();
                }))
        });
        div().flex().flex_col().flex_shrink_0().gap_2().min_w_0()
            .when(visible(ThreadInfoItem::Identity), |panel| panel.child(div()
                .debug_selector(|| "thread-info-identity".into()).flex().items_center().gap_1().min_w_0().flex_shrink_0()
                .children(agent.as_ref().and_then(|(id, _)| crate::ui::provider_logo(id, px(14.))))
                .child(thread_info_value(cx, "thread-identity", &identity, crate::theme::single_line(identity.clone())))))
            .when_some(account, |panel, account| panel.child(div()
                .debug_selector(|| "thread-info-account".into()).flex().items_center().gap_2().min_w_0()
                .child(div().flex_shrink_0().text_color(rgb(theme.fg[1])).child("アカウント"))
                .child(thread_info_value(cx, "thread-account", &account, crate::theme::single_line(account.clone())))))
            .when_some(cwd.filter(|_| folder_visible), |panel, cwd| {
                let path = cwd.to_string_lossy().into_owned();
                let folder = if hisyocode_core::git::worktrees::is_scratch_path_str(&cwd.to_string_lossy()) {
                    "一時作業".to_owned()
                } else {
                    cwd.file_name().map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| display_path(cwd))
                };
                panel.child(div().flex().min_w_0().items_center().justify_between()
                    .gap(crate::theme::SP_2)
                    .child(thread_header_context(cx, "chip-cwd", "フォルダ", folder, path, theme))
                    .children(editor.take()))

            })
            .when_some(branch.filter(|branch| visible(ThreadInfoItem::Branch) && !branch.trim().is_empty()), |panel, branch| {
                panel.child(div().flex().items_center().justify_between().gap(crate::theme::SP_2).min_w_0()
                    .child(thread_header_context(cx, "chip-branch", "ブランチ", branch.to_owned(), branch.to_owned(), theme))
                    .when(branches.is_some() && !fresh, |row| {
                        let switching = self.project_git.switching;
                        row.child(icon_button("composer-branch", Icon::GitBranch,
                            if switching { "切り替え中" } else { "ブランチを選ぶ" },
                            ButtonVariant::Ghost, picker_open, !switching, theme)
                            .debug_selector(|| "composer-branch".into())
                            .when(!switching, |button| button.on_click(
                                cx.listener(|root, _: &ClickEvent, window, cx| {
                                    root.project_git.picker = !root.project_git.picker;
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }))))
                    }))
            })
            .when_some(branches.zip(branch).filter(|_| picker_open && !fresh && visible(ThreadInfoItem::Branch)), |panel, (branches, branch)| {
                panel.child(self.render_branch_picker(branches, branch, cx))
            })
            .when(!remote_target, |panel| {
                let changes = visible(ThreadInfoItem::Changes);
                let pr = changes.then(|| self.render_github_pr_status(theme, cx)).flatten();
                let links = if changes && !fresh { self.render_thread_links(theme, cx) } else { Vec::new() };
                let branches = branches.filter(|_| changes);
                if pr.is_none() && links.is_empty() && branches.is_none() && editor.is_none() {
                    return panel;
                }
                panel.child(div().flex().flex_wrap().gap_1().children(pr).children(links)
                    .when_some(branches, |row, branches| {
                        let label = if branches.changed == 0 { "差分".into() } else { format!("変更 {} 件", branches.changed) };
                        row.child(toolbar_button("thread-info-diff", &label, "差分を開く", theme)
                            .debug_selector(|| "thread-info-diff".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.close_thread_info();
                                root.project_git.picker = false;
                                root.show_panel_tab(right_panel::PanelTab::Diff);
                                cx.notify();
                            })))
                    })
                    .children(editor))
            })
            .when(visible(ThreadInfoItem::Model), |panel| {
                let has_model_table = visible(ThreadInfoItem::Cost)
                    && usage.as_ref().and_then(|usage| usage.breakdown.as_ref())
                        .is_some_and(|usage| !usage.models.is_empty());
                panel.children(usage.as_ref().and_then(|usage| self.render_header_usage(usage, theme, cx)))
                    .children(self.thread_context_breakdown().map(|data| render_thread_context_breakdown(data, theme)))
                    .when(!has_model_table, |panel| panel.children(self.current_model_label().map(|model| {
                        div().flex().flex_col().gap(crate::theme::SP_1)
                            .child(crate::ui::section_heading("モデル", theme))
                            .child(thread_cost_row(&model, Default::default(), [false; 5], false))
                    })))
            })
            .when(visible(ThreadInfoItem::Usage), |panel| {
                panel.children(limits.as_ref().map(|limit| limit.render(self.sidebar.now_ms, theme)))
            })
            .when(visible(ThreadInfoItem::Cost), |panel| panel
                .children(usage.as_ref().map(|usage| self.render_thread_cost(usage, data, theme))))
    }

    fn thread_header_usage(
        &self,
        session: &Session,
        remote: Option<(&RemotePanel, &ThreadId)>,
        limits: Option<&hisyocode_core::agent::RateLimitSnapshot>,
    ) -> ThreadHeaderUsage {
        use hisyocode_core::usage::used_percentage;
        let key = remote.map_or_else(|| ThreadKey::of(session), |(remote, thread)| remote.key(thread));
        let provider = session_list::runtime_name(&session.agent);
        let breakdown = match remote {
            Some(_) => self.refresh.remote_usage.as_ref().filter(|(loaded, _)| *loaded == key).map(|(_, usage)| usage),
            None => self.refresh.usage_for(&key),
        }.cloned().or_else(|| (!self.desktop_services).then(|| Arc::new(
            ThreadBreakdown::from_session(session, provider, &ModelPrefs::default(), None)
        )));
        let compact_off = remote.is_none() && session.agent == AgentKind::Claude && !self.fill.prefs.claude_auto_compact;
        let context = session.context.as_ref().map(|context| {
            let max = crate::live::context_window_max(Some(context), session.model.model.as_deref())
                .filter(|max| *max > 0);
            let threshold = (session.agent == AgentKind::Claude && !compact_off).then(|| {
                context.auto_compact_threshold.or_else(|| self.refresh.compact_threshold_for(&key))
                    .filter(|threshold| *threshold > 0)
            }).flatten();
            HeaderContextUsage { used: context.used, max, threshold }
        });
        let mut lines = Vec::new();
        if let Some(context) = context {
            let short = |tokens| hisyocode_core::usage::format_context_tokens(Some(tokens));
            let used = short(context.used);
            lines.push(match context.max.zip(used_percentage(context.used, context.max)) {
                Some((max, percent)) => format!("コンテキスト {used} / {} トークン ({percent:.1}%)", short(max)),
                None => format!("コンテキスト {used} トークン"),
            });
            if let Some(threshold) = context.threshold {
                lines.push(format!("自動圧縮 {} トークン", short(threshold)));
            }
            if compact_off {
                lines.push("自動圧縮 オフ".into());
            }
        }
        if let Some(data) = self.thread_context_breakdown() {
            let mut categories: Vec<_> = data.categories.iter().collect();
            categories.sort_by_key(|category| std::cmp::Reverse(category.tokens));
            let summary = categories.into_iter().take(3).map(|category| {
                let tokens = hisyocode_core::usage::format_context_tokens(Some(category.tokens));
                format!("{} {tokens}", category.label)
            }).collect::<Vec<_>>().join(" · ");
            lines.push(format!("{}: {summary}", thread_context_breakdown_title(data)));
        }
        if let Some(totals) = breakdown.as_ref().map(|usage| &usage.total) {
            if let Some(cost) = Self::thread_cost_label(totals) {
                lines.push(totals.tier_note().map_or_else(
                    || format!("スレッドの費用 {cost}"),
                    |note| format!("スレッドの費用 {cost}（{note}）"),
                ));
            }
        }
        let tokens = session_list::token_usage_text(breakdown.as_ref().filter(|usage| !usage.models.is_empty())
            .map_or(&session.usage, |usage| &usage.total.tokens));
        if !tokens.is_empty() {
            lines.push(tokens);
        }
        if let Some(snapshot) = limits {
            if let Some(plan) = snapshot.plan.as_deref().and_then(hisyocode_core::usage::plan_label) {
                lines.push(format!("{} {plan}", session_list::agent_label(&session.agent)));
            }
            for limit in &snapshot.windows {
                lines.push(hisyocode_core::usage::window_summary(limit, self.sidebar.now_ms));
            }
        }
        let agy_tokens = breakdown.as_ref().filter(|usage| {
            hisyocode_core::usage::usage_history::is_agy(provider) && !usage.models.is_empty()
        }).map(|usage| usage.total.token_count());
        ThreadHeaderUsage { context, agy_tokens, breakdown, turns: session.turns.len(), lines }
    }

    fn render_header_usage(&self, data: &ThreadHeaderUsage, theme: Theme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        use hisyocode_core::usage::format_context_tokens;
        let mut row = div().flex().items_center().gap_1().min_w_0();
        if let Some(context) = data.context {
            let used = format_context_tokens(Some(context.used));
            let context_label = context.max.map_or(used.clone(), |max| format!("{used} / {}", format_context_tokens(Some(max))));
            row = row.child(thread_info_value(cx, "thread-context-usage", &context_label,
                div().flex_shrink_0().child(context_label.clone())))
                .children(Self::render_context_usage_bar(context, theme));
        } else if let Some(total) = data.agy_tokens {
            use hisyocode_core::usage::format_tokens;
            let value = format!("{} トークン", format_tokens(total));
            row = row.child(thread_info_value(cx, "thread-context-usage", &value,
                div().flex_shrink_0().child(value.clone())));
        }
        let has_tokens = data.context.is_some() || data.agy_tokens.is_some();
        has_tokens.then(|| div().id("header-usage").flex().flex_col().gap(crate::theme::SP_1)
            .text_color(rgb(theme.fg[1])).child(row)
            .when(!data.lines.is_empty(), |usage| usage.tooltip(crate::theme::tooltip(data.lines.join("\n")))))
    }

    fn thread_cost_label(totals: &Totals) -> Option<String> {
        totals.cost.map(|_| usage_view::amount(totals, false))
    }

    fn render_thread_cost(&self, data: &ThreadHeaderUsage, header: &ThreadHeaderData<'_>, theme: Theme) -> gpui::Div {
        let table = data.breakdown.as_ref().filter(|usage| !usage.models.is_empty());
        let today = self.today_usage().and_then(Self::thread_cost_label);
        div().debug_selector(|| "thread-cost".into()).flex().flex_col().gap(crate::theme::SP_1)
            .when(table.is_some() || today.is_some() || data.turns > 0, |panel| {
                panel.border_t_1().border_color(rgb(theme.line)).pt(crate::theme::SP_2)
            })
            .when_some(table, |panel, usage| {
                let columns = thread_cost_values(&usage.total).map(|value| !value.is_empty());
                panel.child(thread_cost_row("モデル", ["入力", "出力", "読込", "書込", "費用"].map(str::to_owned), columns, false))
                    .children(usage.models.iter().map(|(model, total)| {
                        let id = model.as_deref().unwrap_or_default();
                        let label = header.agent.as_ref().zip(header.session).map_or_else(|| id.to_owned(), |((provider, _), session)| {
                            let location = self.live.session_location(session);
                            header.remote.map_or_else(|| self.models.display_name(provider, &location, id),
                                |(remote, _)| remote.models.display_name(provider, &location, id)).to_owned()
                        });
                        thread_cost_row(&label, thread_cost_values(total), columns, true)
                    }))
                    .child(thread_cost_row("合計", thread_cost_values(&usage.total), columns, true)
                        .border_t_1().border_color(rgb(theme.line)).pt(crate::theme::SP_1))
            })
            .when(data.turns > 0, |panel| panel.child(div().flex().justify_between().text_color(rgb(theme.fg[1]))
                .child(format!("{} ターン", data.turns))
                .when(table.is_some_and(|usage| usage.total.unpriced && usage.total.cost.is_some()),
                    |row| row.child("価格判明分"))))
            .when_some(today, |panel, today| panel.child(
                div().debug_selector(|| "thread-cost-today".into()).child(format!("今日 {today}"))
            ))
    }

    pub(in crate::root) fn render_context_usage_bar(
        context: HeaderContextUsage,
        theme: Theme,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        use hisyocode_core::usage::{auto_compact_tick, used_percentage};
        let percent = used_percentage(context.used, context.max)?;
        let tick = auto_compact_tick(context.threshold, context.max);
        let fill = if percent >= 90.0 { theme.danger } else if percent >= 80.0 { theme.warn } else { theme.fg[1] };
        Some(div().id("context-usage-bar").debug_selector(|| "context-usage-bar".into())
            .relative().flex_shrink_0().w(px(36.)).h(px(4.))
            .rounded_full().bg(rgb(theme.line))
            .child(div().h_full().w(gpui::relative((percent / 100.0) as f32)).rounded_full().bg(rgb(fill)))
            .when_some(tick, |bar, tick| bar.child(div().absolute().left(gpui::relative(tick))
                .top(px(0.)).bottom(px(0.)).w(px(1.)).bg(rgb(theme.fg[0])))))
    }
}

fn thread_context_breakdown_title(data: &hisyocode_core::session::session_prompts::ContextBreakdown) -> &'static str {
    use hisyocode_core::session::session_prompts::ContextBreakdownSource;

    match data.source {
        ContextBreakdownSource::Reported => "コンテキスト内訳",
        ContextBreakdownSource::Transcript => "コンテキスト内訳（概算）",
    }
}

fn render_thread_context_breakdown(
    data: &hisyocode_core::session::session_prompts::ContextBreakdown,
    theme: Theme,
) -> gpui::Div {
    use crate::theme::{SP_1, SP_1_5, SP_2};
    use hisyocode_core::{session::session_prompts::ContextBreakdownSource, usage::format_context_tokens};

    let sum: f64 = data.categories.iter().map(|category| category.tokens as f64).sum();
    let denominator = match data.source {
        ContextBreakdownSource::Reported => data.window_tokens.filter(|window| *window > 0)
            .map_or(sum, |window| window as f64),
        ContextBreakdownSource::Transcript => sum,
    }.max(1.);
    let colors = [theme.accent, theme.info, theme.warn, theme.success, theme.fg[1], theme.idle, theme.done, theme.fg[2]];
    let mut bar = div().flex().w_full().h(SP_1).rounded_full().overflow_hidden().bg(rgb(theme.line));
    let mut rows = Vec::with_capacity(data.categories.len());
    for (index, category) in data.categories.iter().enumerate() {
        let fraction = category.tokens as f64 / denominator;
        let color = rgb(colors[index % colors.len()]);
        bar = bar.child(div().h_full().flex_shrink_0().w(gpui::relative(fraction.min(1.) as f32)).bg(color));
        let value = format!("{} · {:.1}%", format_context_tokens(Some(category.tokens)), fraction * 100.);
        rows.push(div().flex().items_center().gap(SP_2).min_w_0()
            .child(div().w(SP_1_5).h(SP_1_5).flex_shrink_0().rounded_full().bg(color))
            .child(crate::theme::single_line(category.label.clone()).flex_1().min_w_0())
            .child(div().flex_shrink_0().text_color(rgb(theme.fg[1]))
                .debug_selector({
                    let label = format!("{} {value}", category.label);
                    move || label.clone()
                })
                .child(value)));
    }
    div().debug_selector(|| "thread-context-breakdown".into())
        .flex().flex_col().gap(SP_1)
        .child(crate::ui::section_heading(thread_context_breakdown_title(data), theme))
        .child(bar)
        .children(rows)
}

pub(in crate::root) fn context_gauge_hover(lines: Vec<String>) -> impl IntoElement {
    gpui::canvas(move |anchor, window, cx| {
        let viewport = window.content_mask().bounds;
        if !anchor.intersect(&viewport).contains(&window.mouse_position()) {
            return;
        }
        let margin = crate::theme::SP_2;
        let max_width = (viewport.size.width - margin * 2.).min(px(360.));
        let mut panel = crate::theme::tooltip_panel().max_w(max_width)
            .debug_selector(|| "context-gauge-hover".into())
            .flex().flex_col().gap_1()
            .children(lines.into_iter().map(|label| {
                div().child(label.clone()).debug_selector(move || label.clone())
            })).into_any_element();
        let panel_size = panel.layout_as_root(
            size(gpui::AvailableSpace::Definite(max_width), gpui::AvailableSpace::MaxContent),
            window, cx,
        );
        let x = anchor.left().min(viewport.right() - panel_size.width - margin).max(viewport.left() + margin);
        let y = anchor.bottom().min(viewport.bottom() - panel_size.height - margin).max(viewport.top() + margin);
        window.defer_draw(panel, gpui::point(x, y), crate::theme::Z_FLOAT);
    }, |_, (), _, _| {}).absolute().inset_0()
}

fn thread_cost_values(totals: &Totals) -> [String; 5] {
    let tokens = &totals.tokens;
    let [input, output, read, write] = [tokens.input, tokens.output, tokens.cached_input, tokens.cache_write]
        .map(|count| if count == 0 { String::new() } else {
            hisyocode_core::usage::format_tokens(count).replace('K', "k")
        });
    let cost = totals.cost.map(|_| usage_view::amount(totals, false)).unwrap_or_default();
    [input, output, read, write, cost]
}

fn thread_cost_row(model: &str, values: [String; 5], columns: [bool; 5], numeric: bool) -> gpui::Div {
    let selector = format!("thread-cost-row-{model}");
    div().debug_selector(move || selector.clone()).flex().items_center().min_w_0().gap_1()
        .child(crate::theme::single_line(model.to_owned()).flex_1().min_w_0())
        .children(values.into_iter().zip(columns).enumerate().filter(|(_, (_, show))| *show).map(|(index, (value, _))| {
            div().w(if index == 4 { crate::theme::THREAD_INFO_COST_W } else { crate::theme::SP_8 }).flex_shrink_0().text_right().whitespace_nowrap()
                .when(numeric, |cell| cell.font_family(crate::theme::font_mono()))
                .when(!value.is_empty(), |cell| {
                    let selector = format!("thread-cost-value-{value}");
                    cell.child(value).debug_selector(move || selector.clone())
                })
        }))
}

fn thread_header_context(
    cx: &mut Context<RootView>,
    id: &'static str,
    heading: &'static str,
    label: String,
    value: String,
    theme: Theme,
) -> impl IntoElement {
    let selector = format!("{id}-{label}");
    let selection = SelectableText::new(TextRegion::ThreadInfo(id), value.as_str().into(), None, cx);
    let value_label = selection.span(0..value.len()).atom(crate::theme::single_line(label));
    let row = div().id(id).debug_selector(move || selector.clone())
        .flex().items_center().gap_2().min_w_0().cursor_pointer()
        .tooltip(crate::theme::tooltip(if id == "chip-cwd" { display_path(std::path::Path::new(&value)) } else { value.clone() }))
        .hover(|style| style.text_color(rgb(theme.fg[0])))
        .child(div().flex_shrink_0().text_color(rgb(theme.fg[1])).child(heading))
        .child(value_label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.close_thread_info();
            this.insert_chip(&value);
            cx.notify();
        }));
    selection.with_context_menu(row, None)
}

fn thread_info_value(cx: &Context<RootView>, id: &'static str, value: &str, body: gpui::Div) -> gpui::Div {
    let selection = SelectableText::new(TextRegion::ThreadInfo(id), value.into(), None, cx);
    selection.with_context_menu(selection.span(0..value.len()).atom(body), None)
}

pub(in crate::root) fn thread_rate_limit_warning(limit: &hisyocode_core::agent::RateWindow) -> bool {
    limit.used_percent >= 80.0
}
