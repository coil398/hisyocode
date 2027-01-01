use super::*;

impl RootView {
    pub(in crate::root) fn render_github_tab(
        &self,
        tab: PanelTab,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = &self.github;
        let Some(repo) = state.repo() else {
            if let Some(reason) = self.folder_unavailable() {
                return ui::empty_message(Some(reason.into()), theme).into_any_element();
            }
            let status = match &state.repository.error {
                Some(error) if error == github::UNSUPPORTED_ORIGIN => Some(github::UNSUPPORTED_ORIGIN),
                Some(_) => Some("リポジトリを確認できませんでした"),
                _ if state.discovery.busy => Some("リポジトリを確認中"),
                _ => None,
            };
            let message = ui::empty_message(status.map(Into::into), theme);
            return match &state.repository.error {
                Some(error) if error != github::UNSUPPORTED_ORIGIN => message
                    .id("github-repository-error")
                    .tooltip(theme::tooltip(error.clone()))
                    .into_any_element(),
                _ => message.into_any_element(),
            };
        };
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .text_size(crate::theme::TEXT_SM);
        let detail = state.visible_detail(tab);
        let list = state.list_query(tab);
        let job = state
            .job_log
            .as_ref()
            .filter(|_| matches!(detail, Some(Query::Run(_))));
        let pull_tab = match detail {
            Some(Query::Pull(number)) => Some((*number, true)),
            Some(Query::PullDiff(number)) => Some((*number, false)),
            _ => None,
        };
        let log_query = job.map(|job| Query::JobLog(job.id));
        let key = log_query.as_ref().or(detail).unwrap_or(&list);
        let busy = state.cached(key).is_some_and(|cache| cache.refresh.busy)
            || (state.repository.unread() && state.discovery.busy);
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_1)
                .px(theme::SP_3)
                .py(theme::SP_1_5)
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(theme.line))
                .when(detail.is_some(), |bar| {
                    bar.child(
                        ui::icon_button(
                            "github-back",
                            Icon::ArrowLeft,
                            "一覧に戻る",
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.clear_github_compose();
                                if root.github.job_log.take().is_none() {
                                    root.github.detail = None;
                                }
                                cx.notify();
                            },
                        )),
                    )
                })
                .when_some(pull_tab, |bar, (number, selected_overview)| {
                    let files_label = match state.cached(&Query::Pull(number)).and_then(|cache| cache.data.as_ref()) {
                        Some(Data::Pull(detail)) => format!("変更内容 +{} −{}", detail.pull.additions, detail.pull.deletions),
                        _ => "変更内容".to_owned(),
                    };
                    let tabs = ui::segment_control("github-pr-tabs", theme);
                    bar.child(tabs.row([
                        tabs.item("github-pr-tab-overview", "概要", selected_overview, true).debug_selector(|| "github-pr-tab-overview".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.show_github_detail(Query::Pull(number), cx);
                            })),
                        tabs.item("github-pr-tab-files", files_label, !selected_overview, true).debug_selector(|| "github-pr-tab-files".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.show_pull_diff(number, None, cx);
                            })),
                    ]))
                })
                .child(
                    single_line(
                        repo.slug
                            .rsplit('/')
                            .next()
                            .unwrap_or(&repo.slug)
                            .to_owned(),
                    )
                    .flex_1()
                    .text_size(theme::TEXT_SM)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.fg[0]))
                    .id("github-repo-slug")
                    .tooltip(theme::tooltip(repo.slug.clone())),
                )
                .when(detail.is_none(), |bar| {
                    let count = cached_item_count(state.cached(&list));
                    bar.when(count > 0, |bar| {
                        bar.child(
                            div()
                                .text_size(theme::TEXT_MICRO)
                                .font_family(theme::font_mono())
                                .text_color(rgb(theme.fg[2]))
                                .child(format!("{count} 件")),
                        )
                    })
                })
                .when(pull_tab.is_some_and(|(number, _)| {
                    repo.host == GitHost::GitHub
                        && state.cached(&Query::Pull(number)).and_then(|cached| cached.data.as_ref()).is_some_and(|data| {
                            matches!(data, Data::Pull(detail) if detail.pull.state.eq_ignore_ascii_case("OPEN") || detail.pull.state.is_empty())
                        })
                }), |bar| {
                    let (number, _) = pull_tab.expect("pull tab was checked");
                    let Some(Cached { data: Some(Data::Pull(pull)), .. }) = state.cached(&Query::Pull(number)) else {
                        return bar;
                    };
                    let cwd = repo.project.cwd.clone();
                    let approve = icon_label_button(
                        "github-pr-approve",
                        "承認",
                        Icon::Check,
                        ButtonVariant::Secondary,
                        None,
                        theme,
                    )
                    .debug_selector(|| "github-pr-approve".into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let cwd = cwd.clone();
                        root.run_github(
                            move || hisyocode_core::git::pr_open::review_number(&cwd, number, ReviewAction::Approve, ""),
                            |root, _| {
                                root.fill.note("承認しました");
                                root.github.refresh_now = true;
                            },
                            cx,
                        );
                    }));
                    let merge_open = state.merge_menu;
                    let merge_repo = repo.clone();
                    let head_ref_oid = pull.pull.head_ref_oid.clone();
                    let title = pull.pull.title.clone();
                    let base = pull.pull.base_ref_name.clone();
                    let menu = icon_label_button(
                        "github-pr-merge",
                        "マージ",
                        Icon::GitMerge,
                        ButtonVariant::Primary,
                        None,
                        theme,
                    )
                        .child(ui::icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                        .debug_selector(|| "github-pr-merge".into())
                        .relative()
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.github.merge_menu = !root.github.merge_menu;
                            cx.notify();
                        }));
                    let methods = [
                        (MergeMethod::Merge, "マージ"),
                        (MergeMethod::Squash, "スカッシュしてマージ"),
                        (MergeMethod::Rebase, "リベースしてマージ"),
                    ];
                    let menu = menu.when(merge_open, |menu| menu.child(ui::trigger_popover(
                        gpui::Corner::TopRight,
                        ui::popover_surface(theme).id("github-pr-merge-menu")
                            .w(theme::MENU_W_MIN).p(theme::SP_1).flex().flex_col()
                            .children(methods.into_iter().map(|(method, label)| {
                                let repo = merge_repo.clone();
                                let head = head_ref_oid.clone();
                                let title = title.clone();
                                let base = base.clone();
                                ui::menu_row(gpui::SharedString::from(format!("github-pr-merge-method-{label}")), None, label, false, true, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        root.github.merge_menu = false;
                                        if head.is_empty() {
                                            root.last_error = Some("PR の HEAD を確認できません".into());
                                        } else {
                                            root.ask_github_merge(repo.clone(), number, method, &title, &base, head.clone());
                                        }
                                        cx.notify();
                                    }))
                            })),
                        None,
                    )));
                    bar.child(approve).child(menu)
                })
                .child(
                    icon_label_button(
                        "github-refresh",
                        if busy { "更新中" } else { "更新" },
                        Icon::RefreshCw,
                        ButtonVariant::Ghost,
                        None,
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.github.refresh_now = true;
                        cx.notify();
                    })),
                ),
        );
        if let Some(error) = &state.repository.error {
            panel = panel.child(div().p(theme::SP_3).flex_shrink_0().child(ui::error_banner_shell(theme)
                .id("github-repository-error").debug_selector(|| "github-repository-error".into())
                .tooltip(theme::tooltip(error.clone()))
                .child("リポジトリを確認できませんでした")));
        }
        if tab == PanelTab::Actions && repo.host != GitHost::GitHub {
            return panel.child(message(github::GITHUB_ACTIONS_ONLY, theme)).into_any_element();
        }
        if tab == PanelTab::Projects && repo.host != GitHost::GitHub {
            return panel.child(message("Projects は GitHub でしか使えません", theme)).into_any_element();
        }
        if detail.is_none() {
            match tab {
                PanelTab::Issue => panel = panel.child(self.render_issue_filters(theme, cx)),
                PanelTab::Pull if repo.host == GitHost::GitHub => {
                    panel = panel.child(self.render_pull_filters(theme, cx));
                    if repo.branch.is_some() && state.pull_filter != PullFilter::Stack {
                        panel = panel.child(self.render_pr_form(theme, cx));
                    }
                }
                PanelTab::Actions if repo.branch.is_some() => {
                    panel = panel.child(self.render_run_filters(theme, cx))
                }
                _ => {}
            }
        }
        let cached = state.cached(key);
        let scroll_id = if let Some(job) = job {
            panel = panel.child(self.render_job_log_controls(job, cached, theme, cx));
            "github-job-log"
        } else if detail.is_some() {
            "github-detail"
        } else {
            "github-list"
        };
        let mut scroll = panel_scroll(scroll_id).pt(theme::SP_3).pb(theme::SP_4)
            .when_some(job, |scroll, job| scroll.track_scroll(&job.scroll));
        let login = cached
            .and_then(|cached| cached.error.as_deref())
            .filter(|error| *error == github::NEED_LOGIN)
            .and_then(|_| host_service(repo));
        if let Some(service) = login {
            scroll = scroll.child(self.render_service_connect(&service, theme, cx));
        } else if let Some(error) = cached.and_then(|cached| cached.error.as_deref()) {
            scroll = scroll.child(
                ui::error_banner_shell(theme)
                    .id("github-error")
                    .tooltip(theme::tooltip(error.to_owned()))
                    .child(div().flex_1().min_w_0().child(format!("{} を読み込めません。接続を確認してください",
                        hisyocode_core::git::githost::host_label(&repo.host)))),
            );
        }
        if let Some(data) = cached.and_then(|cached| cached.data.as_ref()) {
            let data = self.render_github_data(key, data, repo, theme, cx).flex_shrink_0();
            scroll = scroll.child(if detail.is_some() && job.is_none() {
                div().w_full().flex().justify_center().child(data).into_any_element()
            } else {
                data.into_any_element()
            });
        } else if cached.is_some_and(|cached| cached.refresh.busy && cached.error.is_none()) {
            scroll = scroll.child(message("読み込み中…", theme));
        }
        panel.child(scroll).into_any_element()
    }

    fn render_job_log_controls(
        &self,
        job: &SelectedJob,
        cached: Option<&Cached>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let controls = div().px_2().py_1().flex_shrink_0().child(single_line(job.name.clone()));
        let controls = if let (Some(repo), Some((id, workflow))) = (self.github.repo(), job.failed_run.as_ref()) {
            controls.child(self.render_job_fix_actions(repo, *id, workflow, job.id, &job.name, theme, cx))
        } else {
            controls
        };
        let Some(Data::JobLog(lines)) = cached.and_then(|cache| cache.data.as_ref()) else {
            return controls;
        };
        if lines.is_empty() {
            return controls;
        }
        let range = job_log_range(job.page, lines.len());
        let page = range.start / JOB_LOG_PAGE_SIZE;
        let mut bar = actions().items_center().child(message(
            &format!("全 {} 行 · {}〜{} 行", lines.len(), range.start + 1, range.end),
            theme,
        ));
        for (id, label, destination) in [
            ("github-log-prev", "前へ", page.checked_sub(1)),
            ("github-log-next", "次へ", (range.end < lines.len()).then_some(page + 1)),
        ] {
            if let Some(destination) = destination {
                bar = bar.child(ui::compact_button(id, label, ButtonVariant::Ghost, false, true, theme).on_click(
                    cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if let Some(job) = &mut root.github.job_log {
                            job.page = destination;
                            job.scroll.set_offset(gpui::Point::default());
                            cx.notify();
                        }
                    }),
                ));
            }
        }
        controls.child(bar)
    }

    fn render_pull_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let filters = ui::segment_control("github-pull-filters", theme);
        div().px(theme::SP_3).py(theme::SP_2).flex_shrink_0().child(filters.row(
            PULL_FILTERS.map(|(filter, label)| {
                filters.item(label, label, self.github.pull_filter == filter, true)
                    .debug_selector(move || format!("github-pull-filter-{filter:?}"))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.pull_filter = filter;
                        cx.notify();
                    }))
            }),
        ).max_w_full())
    }

    fn render_issue_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let selected = self.github.issue_filter;
        let focused = self.focus == Focus::IssueSearch;
        let filters = ui::segment_control("github-issue-filters", theme);
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::SP_2)
            .px(theme::SP_3)
            .py(theme::SP_2)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                filters
                    .row(
                        [
                            (IssueFilter::Open, "オープン"),
                            (IssueFilter::Closed, "クローズ"),
                            (IssueFilter::Assigned, "自分に割り当て"),
                        ]
                        .map(|(filter, label)| {
                            filters
                                .item(label, label, selected == filter, true)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.github.issue_filter = filter;
                                    root.submit_issue_search();
                                    cx.notify();
                                }))
                        }),
                    )
                    .max_w_full(),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_1_5)
                    .flex_1()
                    .min_w(px(200.))
                    .max_w(px(420.))
                    .child(
                        ui::input_shell("github-issue-search-field", focused, false, theme)
                            .flex()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .h(theme::CONTROL_H)
                            .px(theme::SP_2)
                            .gap(theme::SP_1_5)
                            .child(ui::icon(
                                Icon::Search,
                                theme::SP_2 + theme::SP_1_5,
                                theme.fg[1],
                            ))
                            .child(
                                input_field(
                                    &self.text_input,
                                    InputField::IssueSearch,
                                    &self.github.search,
                                    "Issue を検索",
                                    cx,
                                )
                                .flex_1()
                                .min_w_0(),
                            )
                            .when(!self.github.search.is_empty(), |field| {
                                field.child(
                                    crate::ui::icon_close_button(
                                        "github-issue-search-clear",
                                        "検索をクリア",
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, window, cx| {
                                            root.github.search.clear();
                                            root.github.submitted_search.clear();
                                            root.focus = Focus::IssueSearch;
                                            root.ensure_focus_for_window(window, cx).focus(window);
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|root, _: &MouseDownEvent, window, cx| {
                                    root.focus = Focus::IssueSearch;
                                    root.ensure_focus_for_window(window, cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        ui::compact_button(
                            "github-issue-search",
                            "検索",
                            ButtonVariant::Secondary,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.submit_issue_search();
                                cx.notify();
                            },
                        )),
                    ),
            )
    }

    fn render_run_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let filters = ui::segment_control("github-run-filters", theme);
        div()
            .px(theme::SP_3)
            .py(theme::SP_2)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                filters
                    .row([(false, "すべてのブランチ"), (true, "現在のブランチ")].map(
                        |(current, label)| {
                            filters
                                .item(label, label, self.github.runs_on_branch == current, true)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.github.runs_on_branch = current;
                                    cx.notify();
                                }))
                        },
                    ))
                    .max_w_full(),
            )
    }

    fn render_github_data(
        &self,
        query: &Query,
        data: &Data,
        repo: &Repository,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let thread_links = self.thread_links();
        let can_link = self.list.selected_session().is_some();
        match data {
            Data::Issues(issues) => list_surface(
                issues
                    .iter()
                    .enumerate()
                    .map(|(index, issue)| {
                        issue_row(repo, issue, index, self.sidebar.now_ms, theme, cx)
                    })
                    .collect(),
                theme,
            ),
            Data::Pulls(pulls) if *query == Query::Pulls(PullFilter::Stack) => {
                self.render_pr_stacks(pulls, repo, theme, cx)
            }
            Data::Pulls(pulls) => {
                let pinned = self.github.pinned_pull(repo, pulls);
                let mut rows = Vec::new();
                if let Some(pr) = pinned {
                    rows.push(pull_row(repo, pr, true, 0, self.sidebar.now_ms, theme, cx));
                }
                for (index, pr) in pulls
                    .iter()
                    .filter(|pr| pinned.is_none_or(|current| current.number != pr.number))
                    .enumerate()
                {
                    rows.push(pull_row(
                        repo,
                        pr,
                        false,
                        index + usize::from(pinned.is_some()),
                        self.sidebar.now_ms,
                        theme,
                        cx,
                    ));
                }
                list_surface(rows, theme)
            }
            Data::Runs(runs) => list_surface(
                runs.iter()
                    .enumerate()
                    .map(|(index, run)| {
                        run_row(repo, run, self, index, self.sidebar.now_ms, theme, cx)
                    })
                    .collect(),
                theme,
            ),
            Data::Issue(issue) => {
                let target = repo.clone();
                let draft = format!("# {}\n\n{}", issue.title, issue.body);
                let worktree_repo = target.clone();
                let worktree_draft = draft.clone();
                let url = issue_url(repo, issue.number, &issue.url);
                let issue_item = LinkItem::github("Issue", issue.number, &issue.title, url);
                let number = issue.number;
                let closed = issue.state.eq_ignore_ascii_case("CLOSED");
                let is_github = repo.host == GitHost::GitHub;
                let state_label = if closed {
                    "クローズ"
                } else {
                    "オープン"
                };
                let updated = relative_time_label(&issue.updated_at, self.sidebar.now_ms);
                let description = body(&issue.body, theme, "github-issue-body");
                div()
                    .w_full()
                    .max_w(theme::CHAT_W)
                    .flex()
                    .flex_col()
                    .gap(theme::SP_4)
                    .pt(theme::SP_1)
                    .pb(theme::SP_4)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(theme::SP_2)
                            .child(state_badge(
                                state_label,
                                if state_label == "クローズ" {
                                    theme.done
                                } else {
                                    theme.success
                                },
                                theme,
                            ))
                            .child(
                                div()
                                    .font_family(theme::font_mono())
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[2]))
                                    .child(format!("#{}", issue.number)),
                            )
                            .when_some(issue.author.as_ref(), |row, author| {
                                row.child(
                                    div()
                                        .flex().items_center().gap(theme::SP_1_5)
                                        .child(avatar(&author.login, px(20.), self.github.avatars.get(&format!("{}/{}", repo.slug.split_once('/').map_or("", |(host, _)| host), author.login)), theme))
                                        .text_size(theme::TEXT_XS)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(author.login.clone()),
                                )
                            })
                            .when_some(updated.clone(), |row, (label, tip)| {
                                row.child(
                                    div()
                                        .id(("github-issue-detail-time", issue.number))
                                        .text_size(theme::TEXT_MICRO)
                                        .font_family(theme::font_mono())
                                        .text_color(rgb(theme.fg[2]))
                                        .tooltip(theme::tooltip(tip))
                                        .child(label),
                                )
                            }),
                    )
                    .child(detail_link_heading(
                        ("github-issue-detail", issue.number),
                        format!("github-issue-detail-{}", issue.number),
                        issue.title.clone(),
                        issue_item.clone(),
                        theme,
                        cx,
                    ))
                    .when(!issue.labels.is_empty(), |panel| {
                        panel.child(
                            div().flex().flex_wrap().gap(theme::SP_2).children(
                                issue
                                    .labels
                                    .iter()
                                    .map(|label| quiet_pill(&label.name, theme)),
                            ),
                        )
                    })
                    .when(!issue.assignees.is_empty(), |panel| {
                        panel.child(
                            div().flex().flex_wrap().items_center().gap(theme::SP_2)
                                .child(div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("担当"))
                                .children(issue.assignees.iter().map(|user| quiet_pill(&user.login, theme))),
                        )
                    })
                    .child(
                        actions()
                            .when(is_github, |bar| {
                                bar.child(
                                    ui::compact_button("github-issue-comment", "コメント", ButtonVariant::Secondary, false, true, theme)
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(Compose::IssueComment(number), window, cx);
                                        })),
                                )
                                .child(
                                    ui::compact_button("github-issue-labels", "ラベル", ButtonVariant::Secondary, false, true, theme)
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(Compose::IssueLabels(number), window, cx);
                                        })),
                                )
                                .child(
                                    ui::compact_button("github-issue-assign", "担当", ButtonVariant::Secondary, false, true, theme)
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(Compose::IssueAssignees(number), window, cx);
                                        })),
                                )
                                .child(
                                    ui::compact_button(
                                        "github-issue-state",
                                        if closed { "開き直す" } else { "閉じる" },
                                        ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.set_issue_state(number, !closed, cx);
                                    })),
                                )
                            })
                            .child(
                                icon_label_button(
                                    "github-issue-thread",
                                    "この Issue で新規スレッド",
                                    Icon::MessageSquare,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        root.last_error =
                                            root.github_draft(&target.project, draft.clone()).err();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child({
                                let worktree = worktree_repo.clone();
                                let draft = worktree_draft.clone();
                                icon_label_button(
                                    "github-issue-worktree",
                                    "worktree で新規スレッド",
                                    Icon::GitBranch,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let (project, repo) = (worktree.project.clone(), worktree.clone());
                                    root.start_worktree_thread(project, move || github::worktree_start(&repo, &github::WorktreeSource::Issue { number }), draft.clone(), cx);
                                }))
                            })
                            .child({
                                let link = issue_link(issue, issue_url(repo, issue.number, &issue.url));
                                let linked = thread_links.iter().any(|item| item.url == link.url);
                                ui::compact_button(
                                    "github-issue-link",
                                    if linked { "スレッドから外す" } else { "スレッドにつなぐ" },
                                    ButtonVariant::Secondary,
                                    false,
                                    can_link,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.toggle_thread_link(link.clone(), cx);
                                }))
                            })
                            .child(browser(issue_item, theme, cx)),
                    )
                    .children(self.render_compose(theme, cx))
                    .when_some(description, |panel, content| {
                        panel.child(content).child(div().h(px(1.)).bg(rgb(theme.line)))
                    })
                    .child(comments_with_avatars(
                        "コメント",
                        &issue.comments.iter().collect::<Vec<_>>(),
                        self.sidebar.now_ms,
                        theme,
                        is_github.then_some(&mut *cx),
                        repo.slug.split_once('/').map_or("", |(host, _)| host),
                        &self.github.avatars,
                    ))
            }
            Data::Pull(detail) => {
                let pr = &detail.pull;
                let pr_item = pull_item(repo, pr);
                let fix_key = (RepoKey::from(repo), pr.number);
                let is_github = repo.host == GitHost::GitHub;
                let reference = pull_reference(repo, pr.number);
                let kind = if repo.host == GitHost::GitLab { "MR" } else { "PR" };
                let inline = detail
                    .inline
                    .as_ref()
                    .and_then(|comments| comments.as_ref().ok());
                let review_text = detail
                    .reviews
                    .iter()
                    .chain(inline.into_iter().flatten())
                    .filter(|comment| !comment.body.trim().is_empty())
                    .map(|comment| format!("{}\n{}", comment_heading(comment), comment.body))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let mut draft = format!(
                    "{kind} {reference} {} のレビューを確認して。\n{}\nブランチ: {}\n\n{}",
                    pr.title, pr.url, pr.head_ref_name, detail.body
                );
                if !review_text.is_empty() {
                    draft.push_str("\n\n");
                    draft.push_str(&review_text);
                }
                let target = repo.clone();
                let worktree_repo = target.clone();
                let worktree_draft = draft.clone();
                let checkout = repo.clone();
                let branch = pr.head_ref_name.clone();
                let number = pr.number;
                let fork = pr.is_cross_repository;
                let updated = relative_time_label(&pr.updated_at, self.sidebar.now_ms);
                let description = body(&detail.body, theme, "github-pr-body");
                let mut all_comments = detail
                    .comments
                    .iter()
                    .chain(detail.reviews.iter())
                    .chain(inline.into_iter().flatten())
                    .collect::<Vec<_>>();
                all_comments.sort_by_key(|comment| comment.created_at.as_deref());
                div()
                    .w_full().max_w(theme::CHAT_W + px(260.)).flex().flex_row().flex_wrap().items_start().gap(theme::SP_6).pt(theme::SP_1).pb(theme::SP_4)
                    .child(div().flex_1().flex_basis(px(420.)).min_w_0().flex().flex_col().gap(theme::SP_4)
                    .child(div().flex().flex_wrap().items_center().gap(theme::SP_2)
                    .child(pull_state_badge(pr, theme))
                        .when_some(review_badge(pr, theme), |row, badge| row.child(badge))
                        .child(div().font_family(theme::font_mono()).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child(format!("#{}", pr.number))))
                    .child(detail_link_heading(
                        ("github-pr-detail", pr.number),
                        format!("github-pr-detail-{}", pr.number),
                        pr.title.clone(),
                        pr_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(div().flex().flex_wrap().items_center().gap(theme::SP_1_5).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                        .when_some(pr.author.as_ref(), |row, author| row.child(div().flex().items_center().gap(theme::SP_1_5)
                            .child(avatar(&author.login, px(20.), self.github.avatars.get(&format!("{}/{}", repo.slug.split_once('/').map_or("", |(host, _)| host), author.login)), theme))
                            .child(div().font_weight(FontWeight::MEDIUM).text_color(rgb(theme.fg[0])).child(author.login.clone()))))
                        .when_some(updated, |row, (label, tip)| row.child(div().id(("github-pr-detail-time", pr.number)).font_family(theme::font_mono()).text_color(rgb(theme.fg[2])).tooltip(theme::tooltip(tip)).child(label)))
                        .when(!pr.head_ref_name.is_empty() || !pr.base_ref_name.is_empty(), |row| row.child(div().text_color(rgb(theme.fg[2])).child("·")))
                        .when(!pr.head_ref_name.is_empty(), |row| row.child(div().font_family(theme::font_mono()).child(pr.head_ref_name.clone())))
                        .when(!pr.head_ref_name.is_empty() && !pr.base_ref_name.is_empty(), |row| row.child(ui::icon(Icon::ArrowRight, px(14.), theme.fg[2])))
                        .when(!pr.base_ref_name.is_empty(), |row| row.child(div().font_family(theme::font_mono()).child(pr.base_ref_name.clone())))
                        .when(pr.changed_files > 0, |row| row.child(div().text_color(rgb(theme.fg[2])).child("·")).child(div().child(format!("変更 {} ファイル", pr.changed_files))))
                        .when(pr.additions > 0 || pr.deletions > 0, |row| row.child(div().text_color(rgb(theme.fg[2])).child("·")).child(div().flex().items_center().gap(theme::SP_2).font_family(theme::font_mono())
                            .child(div().text_color(rgb(theme.success)).child(format!("+{}", pr.additions)))
                            .child(div().text_color(rgb(theme.danger)).child(format!("−{}", pr.deletions))))))
                    .child(
                        actions()
                            .when(is_github, |bar| bar.child(
                                icon_label_button(
                                    "github-pr-branch",
                                    "このブランチに切り替え",
                                    Icon::GitBranch,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let repo = checkout.clone();
                                    let branch = branch.clone();
                                    root.last_error = root.queue_branch_switch(
                                        &checkout.project, &checkout.project.cwd,
                                        move || github::switch_pull(&repo, number, &branch, fork),
                                    ).err();
                                    cx.notify();
                                })),
                            ))
                            .child(
                                icon_label_button(
                                    "github-pr-review",
                                    "レビューをスレッドに",
                                    Icon::MessageSquare,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        root.last_error =
                                            root.github_draft(&target.project, draft.clone()).err();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child({
                                let (title, body) = (pr.title.clone(), detail.body.clone());
                                let guiding = self.github.review.guiding();
                                ui::compact_button(
                                    "github-pr-guide",
                                    if guiding { "作成中" } else { "読む順番" },
                                    ButtonVariant::Secondary,
                                    false,
                                    !guiding,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.generate_guide(number, title.clone(), body.clone(), cx);
                                }))
                            })
                            .child({
                                let project = repo.project.clone();
                                let draft = pull_thread_draft(repo, detail);
                                icon_label_button(
                                    "github-pr-thread",
                                    "この PR で新規スレッド",
                                    Icon::MessageSquare,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .debug_selector(|| "github-pr-thread".into())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.start_pull_thread(project.clone(), draft.clone(), cx);
                                }))
                            })
                            .when(!(worktree_repo.host == GitHost::Bitbucket && fork), |row| row.child({
                                let worktree = worktree_repo.clone();
                                let draft = worktree_draft.clone();
                                let branch = pr.head_ref_name.clone();
                                icon_label_button(
                                    "github-pr-worktree",
                                    "worktree で新規スレッド",
                                    Icon::GitBranch,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let source = github::WorktreeSource::Pull { number, branch: branch.clone(), fork };
                                    let (project, repo) = (worktree.project.clone(), worktree.clone());
                                    root.start_worktree_thread(project, move || github::worktree_start(&repo, &source), draft.clone(), cx);
                                }))
                            }))
                            .when(is_github, |bar| {
                                bar.children([
                                    ("github-pr-reviewers", "レビュアー", Compose::PullReviewers(number)),
                                    ("github-pr-labels", "ラベル", Compose::PullLabels(number)),
                                ].map(|(id, label, compose)| {
                                    ui::compact_button(id, label, ButtonVariant::Secondary, false, true, theme)
                                        .debug_selector(move || id.into())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(compose.clone(), window, cx);
                                        }))
                                }))
                            })
                            .child({
                                let link = pull_link(pr);
                                let linked = thread_links.iter().any(|item| item.url == link.url);
                                ui::compact_button(
                                    "github-pr-link",
                                    if linked { "スレッドから外す" } else { "スレッドにつなぐ" },
                                    ButtonVariant::Secondary,
                                    false,
                                    can_link,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.toggle_thread_link(link.clone(), cx);
                                }))
                            })
                            .child(browser(pr_item, theme, cx)),
                    )
                    .children(self.render_compose(theme, cx))
                    .children(self.render_pull_fix_actions(fix_key.clone(), detail, theme, cx))
                    .children(self.render_auto_merge(repo, detail, theme, cx))
                    .children(self.render_guide(number, theme, cx))
                    .when_some(description, |panel, content| {
                        panel.child(content).child(div().h(px(1.)).bg(rgb(theme.line)))
                    })
                    .child(render_activity(detail, repo, &self.github.avatars, self.sidebar.now_ms, theme, self.github.reaction_menu.as_deref(), self.github.fix_selection.get(&fix_key), cx))
                    .when_some(detail.inline.as_ref(), |panel, result| match result {
                        Ok(_) => panel,
                        Err(error) => {
                            panel.child(message(error, theme).text_color(rgb(theme.danger)))
                        }
                    }))
                    .child(render_pull_side(detail, repo.slug.split_once('/').map_or("", |(host, _)| host), &self.github.avatars, fix_key.clone(), self.github.fix_selection.get(&fix_key), theme, cx))
            }
            Data::PullDiff(files) => {
                let number = match self.github.detail {
                    Some(Query::PullDiff(number)) => number,
                    _ => 0,
                };
                self.render_pull_diff(number, files, repo, theme, cx)
            }
            Data::Projects(_) | Data::Project(_) => self.render_projects(data, repo, theme, cx),
            Data::Run(detail, log) => {
                let run = &detail.run;
                let run_item = LinkItem::github_run(&run.workflow_name, run_url(repo, run));
                let target = repo.clone();
                let name = run.workflow_name.clone();
                let id = run.database_id;
                let updated = relative_time_label(&run.created_at, self.sidebar.now_ms);
                div()
                    .w_full()
                    .max_w(theme::CHAT_W)
                    .flex()
                    .flex_col()
                    .gap(theme::SP_4)
                    .pt(theme::SP_1)
                    .pb(theme::SP_4)
                    .child(detail_link_heading(
                        ("github-run-detail", id),
                        format!("github-run-detail-{id}"),
                        run.workflow_name.clone(),
                        run_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(theme::SP_2)
                            .when(!run.head_branch.is_empty(), |row| {
                                row.child(branch_chip(&run.head_branch, theme))
                            })
                            .child(
                                div()
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[1]))
                                    .child(run.event.clone()),
                            )
                            .when_some(updated, |row, (label, tip)| {
                                row.child(
                                    div()
                                        .id(("github-run-detail-time", id))
                                        .text_size(theme::TEXT_MICRO)
                                        .font_family(theme::font_mono())
                                        .text_color(rgb(theme.fg[2]))
                                        .tooltip(theme::tooltip(tip))
                                        .child(label),
                                )
                            }),
                    )
                    .child(run_summary(run, self, theme))
                    .child(
                        actions()
                            .when(run.failed(), |a| {
                                a.child(
                                    icon_label_button(
                                        "github-rerun",
                                        "再実行",
                                        Icon::RefreshCw,
                                        ButtonVariant::Secondary,
                                        None,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            root.ask_github_rerun(target.clone(), id, &name);
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .child(browser(run_item, theme, cx)),
                    )
                    .when(!detail.jobs.is_empty(), |panel| {
                        panel.child(ui::section_heading("ジョブ", theme))
                    })
                    .children(detail.jobs.iter().map(|job| {
                        let id = job.database_id;
                        let name = job.name.clone();
                        let (label, state) = run_state(&job.status, &job.conclusion);
                        let (glyph, color, _) = check_style(state, theme);
                        let failed_run = (state == CheckState::Failed).then(|| (run.database_id, run.workflow_name.clone()));
                        let log_run = failed_run.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::SP_2)
                            .p(theme::SP_3)
                            .rounded(theme::R_MD)
                            .border_1()
                            .border_color(rgb(theme.line))
                            .bg(rgb(theme.card))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(theme::SP_2)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme::SP_2)
                                            .min_w_0()
                                            .child(check_glyph(glyph, color))
                                            .child(
                                                div()
                                                    .text_size(theme::TEXT_SM)
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.fg[0]))
                                                    .min_w_0()
                                                    .child(job.name.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::TEXT_MICRO)
                                            .text_color(rgb(color))
                                            .flex_shrink_0()
                                            .child(label),
                                    )
                                    .child(ui::compact_button(
                                        ("github-job", id), "ログ", ButtonVariant::Ghost, false, true, theme,
                                    ).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.show_job_log(id, name.clone(), log_run.clone(), cx);
                                    }))),
                            )
                            .when_some(failed_run, |row, (run_id, workflow)| {
                                row.child(self.render_job_fix_actions(repo, run_id, &workflow, id, &job.name, theme, cx))
                            })
                            .children(
                                job.steps
                                    .iter()
                                    .filter(|step| {
                                        matches!(step.conclusion.as_str(), "failure" | "timed_out")
                                    })
                                    .map(|step| {
                                        message(
                                            &format!(
                                                "{} · {}",
                                                step.name,
                                                run_state(&step.status, &step.conclusion).0
                                            ),
                                            theme,
                                        )
                                        .text_color(rgb(theme.danger))
                                    }),
                            )
                    }))
                    .when_some(log.as_ref(), |p, log| {
                        p.when_some(log.as_ref().ok().filter(|log| !log.is_empty()), |p, log| {
                            p.child(
                                div().child(ui::section_heading(
                                    "失敗したステップのログ末尾",
                                    theme,
                                )),
                            )
                            .child(
                                div()
                                    .rounded(theme::R_MD)
                                    .border_1()
                                    .border_color(rgb(theme.line))
                                    .bg(rgb(theme.log))
                                    .p(theme::SP_3)
                                    .font_family(theme::font_mono())
                                    .text_size(theme::TEXT_XS)
                                    .whitespace_normal()
                                    .child(log.clone()),
                            )
                        })
                        .when_some(log.as_ref().err(), |p, error| {
                            p.child(message(error, theme).text_color(rgb(theme.danger)))
                        })
                    })
            }
            Data::JobLog(lines) => {
                let page = self.github.job_log.as_ref().map_or(0, |job| job.page);
                if lines.is_empty() {
                    message("", theme)
                } else {
                    let text = lines[job_log_range(page, lines.len())].join("\n");
                    session_list::stacked_text(&text, theme, None)
                        .font_family(crate::theme::font_mono())
                }
            }
        }
    }
}
