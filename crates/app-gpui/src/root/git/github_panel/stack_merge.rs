use super::*;

pub(super) struct AutoMergeTrack {
    pub(super) method_label: String,
    pub(super) result: Option<AutoMergeState>,
}

fn auto_merge_result_label(state: AutoMergeState) -> &'static str {
    match state {
        AutoMergeState::Waiting => "待機中",
        AutoMergeState::Merged => "自動マージでマージしました",
        AutoMergeState::Closed => "自動マージ前にクローズされました",
    }
}

pub(in crate::root) const AUTO_MERGE_CONFIRM: &str = "github.auto-merge";

const MERGE_METHODS: [(MergeMethod, &str); 3] = [
    (MergeMethod::Merge, "マージ"),
    (MergeMethod::Squash, "スカッシュ"),
    (MergeMethod::Rebase, "リベース"),
];

#[derive(Clone, Copy)]
pub(super) enum StackCommand {
    Rebase,
    Merge(MergeMethod),
}

impl StackCommand {
    pub(super) fn command(self) -> &'static str {
        match self {
            Self::Rebase => STACK_REBASE_CONFIRM,
            Self::Merge(_) => STACK_MERGE_CONFIRM,
        }
    }

    fn busy_label(self) -> &'static str {
        match self {
            Self::Rebase => "リベース中…",
            Self::Merge(_) => "マージ中…",
        }
    }
}

pub(super) struct StackRequest {
    pub(super) repo: Repository,
    pub(super) stack: PrStack,
    pub(super) command: StackCommand,
    pub(super) revision: u64,
}

impl StackRequest {
    pub(super) fn run(&self, strip_ai: bool) -> Result<StackRunReport, String> {
        match self.command {
            StackCommand::Rebase => {
                if RepoKey::from(&github::repository(&self.repo.project)?) != RepoKey::from(&self.repo) {
                    return Err("対象のリポジトリが変わりました".into());
                }
                let nodes: Vec<_> = self.stack.nodes.iter().map(|node| StackRebaseTarget {
                    number: node.pr.number,
                    title: node.pr.title.clone(),
                    head: node.pr.head_ref_name.clone(),
                    base: node.pr.base_ref_name.clone(),
                    expected_head_sha: node.pr.head_ref_oid.clone(),
                    parent_base: self.stack.nodes.iter().find(|parent| Some(parent.pr.number) == node.parent_number)
                        .map(|parent| parent.pr.base_ref_name.clone()),
                }).collect();
                pr_open::rebase_stack_in(&self.repo.project, &nodes, Some(&self.repo.slug))
            }
            StackCommand::Merge(method) => {
                let nodes: Vec<_> = self.stack.nodes.iter().map(|node| StackMergeTarget {
                    number: node.pr.number,
                    title: node.pr.title.clone(),
                    head: node.pr.head_ref_name.clone(),
                    base: node.pr.base_ref_name.clone(),
                    expected_head_sha: node.pr.head_ref_oid.clone(),
                }).collect();
                Ok(pr_open::merge_stack_in(&self.repo.project, &nodes, method, strip_ai, Some(&self.repo.slug)))
            }
        }
    }
}

fn same_stack_members(a: &PrStack, b: &PrStack) -> bool {
    a.nodes.iter().map(|node| node.pr.number).eq(b.nodes.iter().map(|node| node.pr.number))
}

fn stack_status_text(status: &StackStepStatus) -> String {
    match status {
        StackStepStatus::Rebased => "リベースしました".into(),
        StackStepStatus::UpToDate => "最新".into(),
        StackStepStatus::Merged => "マージしました".into(),
        StackStepStatus::AlreadyMerged => "すでにマージされています".into(),
        StackStepStatus::Conflict { message, .. } => format!("競合で停止しました。{message}"),
        StackStepStatus::Failed(message) => format!("処理できませんでした。{message}"),
        StackStepStatus::Skipped(message) => format!("スキップしました。{message}"),
    }
}

impl RootView {
    pub(super) fn ask_github_rerun(&mut self, repo: Repository, id: u64, name: &str) {
        self.github.rerun = Some((repo, id));
        self.pending_confirm = Some(PendingConfirm {
            command: "github.rerun".into(),
            title: "Actions を再実行".into(),
            detail: format!("「{name}」の失敗ジョブを再実行\n実行 #{id}"),
            thread_keys: Vec::new(),
        });
    }

    pub(in crate::root) fn confirm_github_rerun(&mut self) -> Result<(), String> {
        let (repo, id) = self
            .github
            .rerun
            .take()
            .ok_or("再実行する Actions がありません")?;
        self.queue_remote(move || {
            github::rerun(&repo, id)?;
            Ok(Box::new(move |root| {
                if let Some(cache) = root.github.cache.get_mut(&RepoKey::from(&repo)) {
                    for (query, cached) in cache {
                        if matches!(query, Query::Runs(_)) || *query == Query::Run(id) {
                            cached.refresh.started = None;
                        }
                    }
                }
                root.fill.note("Actions の再実行を依頼しました");
                Ok(())
            }))
        })
    }

    fn ask_github_stack(&mut self, repo: Repository, stack: PrStack, command: StackCommand) {
        let mut lines = vec![repo.slug.clone()];
        lines.extend(stack.nodes.iter().enumerate().map(|(index, node)| {
            format!("{}. #{} {}", index + 1, node.pr.number, node.pr.title)
        }));
        let title = match command {
            StackCommand::Rebase => {
                lines.push("--force-with-lease でリモートのブランチを更新します。".into());
                "順にリベース"
            }
            StackCommand::Merge(method) => {
                let label = MERGE_METHODS.iter().find(|(choice, _)| *choice == method).unwrap().1;
                lines.push(format!("マージ方式  {label}"));
                "順にマージ"
            }
        };
        self.github.stack_confirm = Some(StackRequest { repo, stack, command, revision: self.selection_revision });
        self.pending_confirm = Some(PendingConfirm {
            command: command.command().into(),
            title: title.into(),
            detail: lines.join("\n"),
            thread_keys: Vec::new(),
        });
    }

    pub(in crate::root) fn confirm_github_stack(&mut self) -> Result<(), String> {
        let request = self.github.stack_confirm.take().ok_or("操作するスタックがありません")?;
        if request.revision != self.selection_revision || self.github.repo() != Some(&request.repo) {
            return Err("対象のリポジトリが変わりました".into());
        }
        let repo = RepoKey::from(&request.repo);
        if self.github.stack_busy.contains_key(&repo) {
            return Err("このリポジトリのスタック操作を実行中です".into());
        }
        self.github.stack_busy.insert(repo, request.command);
        self.github.stack_jobs.push(request);
        Ok(())
    }

    pub(in crate::root) fn drive_github_stacks(&mut self, cx: &mut Context<Self>) {
        for request in std::mem::take(&mut self.github.stack_jobs) {
            let strip_ai = self.fill.prefs.strip_ai_coauthors;
            cx.spawn(async move |view, cx| {
                let (request, result) = cx.background_executor().spawn(async move {
                    let started = Instant::now();
                    let _span = hisyocode_core::dlog::slow(request.command.command());
                    let result = request.run(strip_ai);
                    hisyocode_core::dlog::kv(request.command.command(), &[
                        ("repo", &request.repo.slug),
                        ("root_pr", &request.stack.nodes[0].pr.number.to_string()),
                        ("count", &request.stack.nodes.len().to_string()),
                        ("result", match &result {
                            Ok(report) if report.cleanup_error.is_some() => "cleanup_failed",
                            Ok(report) if report.steps.iter().any(|step| matches!(step.status, StackStepStatus::Failed(_) | StackStepStatus::Conflict { .. })) => "stopped",
                            Ok(_) => "ok",
                            Err(_) => "failed",
                        }),
                        ("ms", &started.elapsed().as_millis().to_string()),
                    ]);
                    (request, result)
                }).await;
                let _ = view.update(cx, |root, cx| {
                    root.finish_github_stack(request, result);
                    cx.notify();
                });
            }).detach();
        }
    }

    pub(super) fn finish_github_stack(&mut self, request: StackRequest, result: Result<StackRunReport, String>) {
        let key = RepoKey::from(&request.repo);
        self.github.stack_busy.remove(&key);
        for node in &request.stack.nodes {
            self.github.invalidate_pulls(&key, Some(node.pr.number));
        }
        if self.github.repo().is_some_and(|repo| RepoKey::from(repo) == key) {
            self.github.refresh_now = true;
        }
        let error = match &result {
            Ok(report) => {
                let error = report.steps.iter().find_map(|step| match &step.status {
                    StackStepStatus::Conflict { .. } | StackStepStatus::Failed(_) => {
                        Some(format!("PR #{}  {}", step.number, stack_status_text(&step.status)))
                    }
                    _ => None,
                }).or_else(|| report.cleanup_error.clone());
                if error.is_none() {
                    self.fill.note(match report.action {
                        StackAction::Rebase => "スタックのリベースが完了しました",
                        StackAction::Merge => "スタックのマージが完了しました",
                    });
                }
                error
            }
            Err(error) => Some(error.clone()),
        };
        self.github.stack_results.insert((key, request.stack.nodes[0].pr.number), (request.stack, result));
        if let Some(error) = error {
            self.fill.announce_error(&error);
            self.last_error = Some(error);
        }
    }

    pub(super) fn render_pr_stacks(&self, pulls: &[Pull], repo: &Repository, theme: Theme, cx: &mut Context<Self>) -> Div {
        let key = RepoKey::from(repo);
        let stacks = pr_open::build_stacks(pulls);
        let mut list = div().flex().flex_col().gap(theme::SP_3)
            .when_some(self.github.stack_busy.get(&key), |list, command| {
                list.child(message(command.busy_label(), theme).id("github-stack-busy")
                    .debug_selector(|| "github-stack-busy".into()))
            });
        if stacks.is_empty() {
            list = list.child(message("つながった PR はありません", theme));
        }
        for stack in &stacks {
            let result = self.github.stack_results.get(&(key.clone(), stack.nodes[0].pr.number))
                .filter(|(old, _)| same_stack_members(old, stack));
            list = list.child(self.render_pr_stack(stack, repo, result, true, theme, cx));
        }
        let mut history: Vec<_> = self.github.stack_results.iter()
            .filter(|((repo, _), (old, _))| *repo == key && !stacks.iter().any(|stack| same_stack_members(old, stack)))
            .collect();
        history.sort_by_key(|((_, number), _)| *number);
        for (_, result) in history {
            list = list.child(self.render_pr_stack(&result.0, repo, Some(result), false, theme, cx));
        }
        list
    }

    fn render_pr_stack(
        &self, stack: &PrStack, repo: &Repository, result: Option<&(PrStack, Result<StackRunReport, String>)>, actionable: bool,
        theme: Theme, cx: &mut Context<Self>,
    ) -> Div {
        let key = RepoKey::from(repo);
        let number = stack.nodes[0].pr.number;
        let enabled = !self.github.stack_busy.contains_key(&key);
        let report = result.and_then(|(_, result)| result.as_ref().ok());
        let error = result.and_then(|(_, result)| match result {
            Ok(report) => report.cleanup_error.as_ref(),
            Err(error) => Some(error),
        });
        let card_id = if actionable { "github-stack" } else { "github-stack-history" };
        let mut card = div().id((card_id, number)).debug_selector(move || format!("{card_id}-{number}"))
            .flex().flex_col().gap(theme::SP_2)
            .px(theme::SP_3).py(theme::SP_2).rounded(theme::R_MD).border_1()
            .border_color(rgb(theme.line)).bg(rgb(theme.card))
            .child(div().text_size(theme::TEXT_SM).font_weight(FontWeight::SEMIBOLD).child(stack.root_base.clone()))
            .when_some(error, |card, error| {
                card.child(ui::error_banner_shell(theme).child(error.clone()))
            });
        for (index, node) in stack.nodes.iter().enumerate() {
            let status = report.and_then(|report| report.steps.get(index)).map(|step| &step.status);
            let pr = &node.pr;
            let number = pr.number;
            let counts = pr.check_counts();
            let conflict = actionable && (pr.has_conflict()
                || (matches!(status, Some(StackStepStatus::Conflict { .. }))
                    && result.is_some_and(|(old, _)| {
                        let previous = &old.nodes[index].pr;
                        previous.head_ref_oid == pr.head_ref_oid && previous.state == pr.state
                            && previous.base_ref_name == pr.base_ref_name
                            && previous.mergeable == pr.mergeable && previous.merge_state_status == pr.merge_state_status
                    })));
            let selector = format!("github-stack-pr-{number}");
            let title = div().id(("github-stack-pr", number)).debug_selector(move || selector.clone())
                .cursor_pointer().hover(|row| row.text_color(rgb(theme.accent)))
                .child(format!("{}. #{} {}", index + 1, number, pr.title))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| root.show_github_detail(Query::Pull(number), cx)));
            let title = with_link_actions(title, pull_item(repo, pr), false, cx);
            let branches = div().id(("github-stack-branches", number))
                .child(format!("{} → {}", pr.head_ref_name, pr.base_ref_name))
                .when(!pr.head_ref_oid.is_empty(), |branches| {
                    branches.tooltip(theme::tooltip(format!("HEAD {}", pr.head_ref_oid)))
                });
            let meta = div().flex().flex_wrap().items_center().gap(theme::SP_2)
                .child(branches)
                .when(counts.total() > 0, |row| row.child(check_counts_badge(("github-stack-checks", number), counts, theme)
                    .debug_selector(move || format!("github-stack-checks-{number}"))))
                .children(review_badge(pr, theme))
                .when(pr.is_draft, |row| row.child(quiet_pill("ドラフト", theme)))
                .when(conflict, |row| row.child(div().id(("github-stack-conflict", number))
                    .debug_selector(move || format!("github-stack-conflict-{number}"))
                    .child(state_badge("競合", theme.danger, theme))));
            card = card.child(div().flex().flex_col().gap(theme::SP_1).pl(theme::SP_3 * node.depth.min(6) as f32)
                .text_size(theme::TEXT_SM).child(title)
                .child(meta.text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])))
                .when_some(status, |row, status| row.child(div().id(("github-stack-result", number))
                    .debug_selector(move || format!("github-stack-result-{number}"))
                    .text_size(theme::TEXT_XS).whitespace_normal()
                    .text_color(rgb(if matches!(status, StackStepStatus::Conflict { .. } | StackStepStatus::Failed(_)) {
                        theme.danger
                    } else { theme.fg[1] }))
                    .child(stack_status_text(status))
                    .when_some(match status {
                        StackStepStatus::Conflict { files, .. } => Some(files),
                        _ => None,
                    }, |result, files| result.children(files.iter().enumerate().map(|(index, file)| {
                        div().id(("github-stack-conflict-file", index)).child(file.clone())
                            .debug_selector(move || format!("github-stack-conflict-file-{number}-{index}"))
                    }))))));
        }
        if actionable {
            let selection_key = (key, number);
            let method = self.github.stack_methods.get(&selection_key).copied().unwrap_or(MergeMethod::Merge);
            let choices = ui::segment_control(("github-stack-methods", number), theme);
            card = card.child(choices.row(MERGE_METHODS.map(|(choice, label)| {
                let key = selection_key.clone();
                choices.item(label, label, method == choice, enabled)
                    .debug_selector(move || format!("github-stack-method-{number}-{choice:?}"))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.stack_methods.insert(key.clone(), choice);
                        cx.notify();
                    }))
            })));
            let operations = [
                ("github-stack-rebase", "順にリベース", StackCommand::Rebase),
                ("github-stack-merge", "順にマージ", StackCommand::Merge(method)),
            ];
            card = card.child(actions().children(operations.map(|(id, label, command)| {
                let repo = repo.clone();
                let stack = stack.clone();
                ui::compact_button((id, number), label, ButtonVariant::Secondary, false, enabled, theme)
                    .debug_selector(move || format!("{id}-{number}"))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if !root.github.stack_busy.contains_key(&RepoKey::from(&repo)) {
                            root.ask_github_stack(repo.clone(), stack.clone(), command);
                            cx.notify();
                        }
                    }))
            })));
        }
        div().child(card)
    }

    pub(super) fn ask_github_merge(
        &mut self,
        repo: Repository,
        number: u64,
        method: MergeMethod,
        title: &str,
        base: &str,
        head: String,
    ) {
        let method_name = match method {
            MergeMethod::Merge => "マージ",
            MergeMethod::Squash => "スカッシュしてマージ",
            MergeMethod::Rebase => "リベースしてマージ",
        };
        let short_head: String = head.chars().take(7).collect();
        self.github.merge = Some((repo, number, method, head));
        self.pending_confirm = Some(PendingConfirm {
            command: "github.merge".into(),
            title: "PR をマージ".into(),
            detail: format!("PR #{number}「{title}」を {base} へ{method_name}\nHEAD {short_head}"),
            thread_keys: Vec::new(),
        });
    }

    pub(in crate::root) fn confirm_github_merge(&mut self) -> Result<(), String> {
        let (repo, number, method, head) = self
            .github
            .merge
            .take()
            .ok_or("マージする PR がありません")?;
        let cwd = repo.project.cwd.clone();
        let strip_ai = self.fill.prefs.strip_ai_coauthors;
        self.queue_remote(move || {
            hisyocode_core::git::pr_open::merge_number(&cwd, number, method, &head, strip_ai)?;
            Ok(Box::new(move |root| {
                root.github.invalidate_pulls(&RepoKey::from(&repo), Some(number));
                root.fill.note("マージしました");
                Ok(())
            }))
        })
    }

    fn ask_auto_merge(&mut self, repo: Repository, number: u64, title: &str, method: MergeMethod, label: &str) {
        self.github.auto_merge_confirm = Some((repo, number, method, self.selection_revision));
        self.pending_confirm = Some(PendingConfirm {
            command: AUTO_MERGE_CONFIRM.into(),
            title: "自動マージを設定".into(),
            detail: format!("PR #{number}「{title}」 · {label}\n条件がそろうとマージします。"),
            thread_keys: Vec::new(),
        });
    }

    pub(in crate::root) fn confirm_github_auto_merge(&mut self) -> Result<(), String> {
        let (repo, number, method, revision) = self.github.auto_merge_confirm.take()
            .ok_or("自動マージを設定する PR がありません")?;
        if self.selection_revision != revision || self.github.repo() != Some(&repo) {
            return Err("自動マージを設定する PR が変わりました".into());
        }
        self.change_auto_merge(repo, number, Some(method))
    }

    fn change_auto_merge(&mut self, repo: Repository, number: u64, method: Option<MergeMethod>) -> Result<(), String> {
        let key = (RepoKey::from(&repo), number);
        if self.github.auto_merge_busy.contains(&key) {
            return Ok(());
        }
        let job_key = key.clone();
        self.queue_remote(move || {
            let started = Instant::now();
            let result = github::change_auto_merge(&repo, number, method);
            hisyocode_core::dlog::kv("github.auto_merge", &[
                ("pr", &number.to_string()),
                ("action", if method.is_some() { "enable" } else { "disable" }),
                ("result", if result.is_ok() { "ok" } else { "failed" }),
                ("ms", &started.elapsed().as_millis().to_string()),
            ]);
            Ok(Box::new(move |root| {
                root.github.auto_merge_busy.remove(&job_key);
                result?;
                if let Some(method) = method {
                    let label = MERGE_METHODS.iter().find(|(value, _)| *value == method).unwrap().1;
                    root.github.track_auto_merge(job_key.clone(), label.into());
                    root.fill.note("自動マージを設定しました");
                } else {
                    root.github.auto_merge_tracked.remove(&job_key);
                    root.fill.note("自動マージを解除しました");
                }
                root.github.invalidate_pulls(&job_key.0, Some(number));
                root.github.refresh_now = true;
                Ok(())
            }))
        })?;
        self.github.auto_merge_busy.insert(key);
        Ok(())
    }

    pub(super) fn render_auto_merge(
        &self, repo: &Repository, detail: &github::PullDetail, theme: Theme, cx: &mut Context<Self>,
    ) -> Option<Div> {
        let pull = &detail.pull;
        let number = pull.number;
        if repo.host != GitHost::GitHub {
            return None;
        }
        let key = (RepoKey::from(repo), number);
        let enable = !self.github.auto_merge_busy.contains(&key);
        let section = div().flex().flex_col().gap(theme::SP_2).child(ui::section_heading("自動マージ", theme));
        if let Some(status) = self.github.auto_merge_status(&key, detail) {
            let label = match status.state {
                AutoMergeState::Waiting => "待機中",
                AutoMergeState::Merged => "マージ完了",
                AutoMergeState::Closed => "クローズ",
            };
            let repo = repo.clone();
            return Some(section.child(message(&format!("{} · {label}", status.method_label), theme))
                .children(status.conditions.iter().map(|condition| {
                    div().flex().items_center().gap(theme::SP_2)
                        .child(theme::dot(theme.fg[2])).child(message(condition, theme))
                }))
                .when(status.state != AutoMergeState::Waiting, |section| {
                    section.child(message(auto_merge_result_label(status.state), theme))
                })
                .when(status.state == AutoMergeState::Waiting && pull.state == "OPEN", |section| {
                    section.child(actions().child(ui::compact_button("github-auto-merge-disable", "自動マージを解除",
                        ButtonVariant::Secondary, false, enable, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.change_auto_merge(repo.clone(), number, None).err();
                            cx.notify();
                        }))))
                }));
        }
        if pull.state != "OPEN" {
            return None;
        }
        let method = self.github.auto_merge_method.unwrap_or(MergeMethod::Merge);
        let label = MERGE_METHODS.iter().find(|(value, _)| *value == method).unwrap().1;
        let selector = ui::segment_control("github-auto-merge-method", theme);
        let repo = repo.clone();
        let title = pull.title.clone();
        let choices = selector.row(MERGE_METHODS.map(|(choice, label)| {
            selector.item(label, label, method == choice, enable)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.github.auto_merge_method = Some(choice);
                    cx.notify();
                }))
        }));
        let setup = ui::compact_button("github-auto-merge-enable", "自動マージを設定",
            ButtonVariant::Secondary, false, enable, theme)
            .debug_selector(|| "github-auto-merge-enable".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.ask_auto_merge(repo.clone(), number, &title, method, label);
                cx.notify();
            }));
        Some(section.child(actions().child(choices).child(setup)))
    }

    pub(in crate::root) fn render_github_pr_status(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pr = self.github.branch_pr()?;
        if self.thread_links().iter().any(|link| link.url == pr.url) {
            return None;
        }
        let repo = self.github.repo()?;
        let number = pr.number;
        let item = pull_item(repo, pr);
        let (symbol, color, _) = check_style(pr.checks_state(), theme);
        let summary = check_counts_summary(pr.check_counts());
        let mut tooltip = if summary.is_empty() {
            format!("PR #{number}")
        } else {
            summary
        };
        if pr.auto_merge_waiting() {
            tooltip.push_str(" · 自動マージ設定中");
        }
        let title = if pr.auto_merge_waiting() {
            format!("PR #{number} · 自動マージ設定中")
        } else {
            format!("PR #{number}")
        };
        let chip = toolbar_button(
            "github-thread-pr",
            &title,
            &tooltip,
            theme,
        )
        .debug_selector(|| "github-thread-pr".into())
        .text_color(rgb(color))
        .child(check_glyph(symbol, color))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.close_thread_info();
            root.show_panel_tab(PanelTab::Pull);
            root.show_github_detail(Query::Pull(number), cx);
        }));
        Some(with_link_actions(chip, item, true, cx).into_any_element())
    }
}
