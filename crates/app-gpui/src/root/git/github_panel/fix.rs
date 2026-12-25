use super::*;

pub(super) struct SelectedJob {
    pub(super) id: u64,
    pub(super) name: String,
    pub(super) failed_run: Option<(u64, String)>,
    pub(super) page: usize,
    pub(super) scroll: ScrollHandle,
}

pub(super) fn job_log_range(page: usize, total: usize) -> std::ops::Range<usize> {
    let last = total.saturating_sub(1) / JOB_LOG_PAGE_SIZE;
    let start = page.min(last) * JOB_LOG_PAGE_SIZE;
    start..(start + JOB_LOG_PAGE_SIZE).min(total)
}

#[derive(Default)]
pub(super) struct FixSelection {
    pub(super) checks: BTreeSet<CheckKey>,
    pub(super) reviews: BTreeSet<String>,
}

pub(super) fn check_key(check: &Check) -> CheckKey {
    (check.name.clone(), check.url.clone())
}

pub(super) fn review_key(comment: &Comment) -> String {
    if let Some(id) = comment.rest_node_id.as_ref().or(comment.gql_id.as_ref()) {
        return format!("id:{id}");
    }
    format!("{:?}", (&comment.author, &comment.created_at, &comment.path, comment.line, &comment.body))
}

fn fix_reviews(detail: &github::PullDetail) -> impl Iterator<Item = &Comment> {
    detail.reviews.iter()
        .chain(detail.inline.as_ref().and_then(|result| result.as_ref().ok()).into_iter().flatten())
        .filter(|comment| !comment.body.trim().is_empty())
}

impl FixSelection {
    pub(super) fn toggle(&mut self, check: Option<CheckKey>, review: Option<String>) {
        if let Some(key) = check {
            if !self.checks.remove(&key) {
                self.checks.insert(key);
            }
        }
        if let Some(key) = review {
            if !self.reviews.remove(&key) {
                self.reviews.insert(key);
            }
        }
    }

    pub(super) fn selected(&self, detail: &github::PullDetail) -> (Vec<Check>, Vec<SelectedReviewFix>) {
        let checks = detail.pull.checks.iter().filter(|check| {
            check.state == CheckState::Failed && self.checks.contains(&check_key(check))
        }).cloned().collect();
        let reviews = fix_reviews(detail).filter(|comment| self.reviews.contains(&review_key(comment)))
            .map(|comment| SelectedReviewFix {
                author: user(comment.author.as_ref()).unwrap_or("投稿者不明").into(),
                path: comment.path.clone(),
                line: comment.line,
                body: comment.body.clone(),
            }).collect();
        (checks, reviews)
    }
}

pub(in crate::root) struct FixSend {
    pub(super) pull: Option<(PullKey, FixSelection)>,
    pub(super) started: Instant,
}

impl FixSend {
    pub(in crate::root) fn log_result(&self, result: &str) {
        let (number, checks, reviews) = self.pull.as_ref().map_or((0, 0, 0), |((_, number), selection)| {
            (*number, selection.checks.len(), selection.reviews.len())
        });
        hisyocode_core::dlog::kv("github.fix", &[
            ("pr", &number.to_string()),
            ("checks", &checks.to_string()),
            ("reviews", &reviews.to_string()),
            ("result", result),
            ("ms", &self.started.elapsed().as_millis().to_string()),
        ]);
    }
}

impl RootView {
    pub(in crate::root) fn reset_github_fix_owner(&mut self) {
        if self.github.compose.as_ref().and_then(Compose::pull_number).is_some() {
            self.clear_github_compose();
        }
        self.github.fix_generation += 1;
        self.github.fix_busy = false;
        self.github.branch_fix_owner = None;
        self.github.auto_merge_confirm = None;
        self.github.stack_confirm = None;
        if self.pending_confirm.as_ref().is_some_and(|pending|
            matches!(pending.command.as_str(), AUTO_MERGE_CONFIRM | STACK_REBASE_CONFIRM | STACK_MERGE_CONFIRM))
        {
            self.pending_confirm = None;
        }
    }

    pub(in crate::root) fn open_branch_ci_fix(&mut self) -> Result<(), String> {
        self.github_project()?;
        self.palette.close();
        self.show_panel_tab(PanelTab::Pull);
        self.github.detail = None;
        self.github.refresh_now = true;
        self.github.branch_fix_owner = Some(self.selection_revision);
        Ok(())
    }

    pub(in crate::root) fn complete_github_fix_send(&mut self, batch: FixSend) {
        batch.log_result("sent");
        if let Some((key, submitted)) = batch.pull {
            if let Some(selection) = self.github.fix_selection.get_mut(&key) {
                selection.checks.retain(|check| !submitted.checks.contains(check));
                selection.reviews.retain(|review| !submitted.reviews.contains(review));
            }
        }
        self.fill.note("AI に修正を依頼しました");
    }

    fn start_github_fix(
        &mut self, repo: &Repository, batch: FixSend, send: bool,
        work: impl FnOnce() -> Option<String> + Send + 'static, cx: &mut Context<Self>,
    ) {
        if self.github.fix_busy || self.github.repo() != Some(repo) {
            return;
        }
        if self.displaying_web_plugin() || self.displaying_hermes() || self.showing_external_thread()
            || self.composer_answers_question() || (!self.new_thread.open && self.displayed_key().is_none())
        {
            self.last_error = Some("この会話には依頼文を渡せません".into());
            cx.notify();
            return;
        }
        self.github.fix_generation += 1;
        self.github.fix_busy = true;
        let generation = self.github.fix_generation;
        let repository_generation = self.github.generation;
        let revision = self.selection_revision;
        let thread = self.displayed_key();
        let project = (self.github_project().ok(), self.terminal_project().ok());
        let provider = self.new_thread.open.then(|| (self.new_thread.provider.clone(), self.new_thread.account_profile.clone()));
        let repo = repo.clone();
        cx.spawn(async move |view, cx| {
            let text = cx.background_executor().spawn(async move { work() }).await;
            let _ = view.update(cx, |root, cx| {
                if root.github.fix_generation != generation {
                    batch.log_result("discarded");
                    return;
                }
                root.github.fix_busy = false;
                if root.selection_revision != revision || root.displayed_key() != thread
                    || root.github.generation != repository_generation || root.github.repo() != Some(&repo)
                    || (root.github_project().ok(), root.terminal_project().ok()) != project
                    || root.new_thread.open.then(|| (root.new_thread.provider.clone(), root.new_thread.account_profile.clone())) != provider
                    || root.composer_answers_question()
                {
                    batch.log_result("discarded");
                } else if let Some(text) = text {
                    if send {
                        root.last_error = root.send_diff_prompt(super::super::DiffPromptBatch::GithubFix(batch), text).err();
                    } else {
                        batch.log_result("inserted");
                        root.insert_diff_prompt(text, "依頼文を入力欄へ入れました");
                        root.last_error = None;
                    }
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    pub(super) fn start_pull_fix(&mut self, key: PullKey, send: bool, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned().filter(|repo| RepoKey::from(repo) == key.0) else { return };
        let Some(Data::Pull(detail)) = self.github.cached(&Query::Pull(key.1)).and_then(|cache| cache.data.as_ref()) else { return };
        let Some(selection) = self.github.fix_selection.get(&key) else { return };
        let (checks, reviews) = selection.selected(detail);
        if checks.is_empty() && reviews.is_empty() {
            return;
        }
        let title = detail.pull.title.clone();
        let number = key.1;
        let submitted = FixSelection {
            checks: checks.iter().map(check_key).collect(),
            reviews: fix_reviews(detail).map(review_key).filter(|key| selection.reviews.contains(key)).collect(),
        };
        let batch = FixSend { pull: Some((key, submitted)), started: Instant::now() };
        let target = repo.clone();
        self.start_github_fix(&repo, batch, send, move || {
            let checks = checks.into_iter().map(|check| {
                let log_tail = github::failed_check_log(&target, &check);
                SelectedCheckFix { name: check.name, url: check.url, log_tail }
            }).collect::<Vec<_>>();
            github::format_ci_and_review_fix_prompt(number, &title, &checks, &reviews)
        }, cx);
    }

    pub(super) fn render_job_fix_actions(
        &self, repo: &Repository, run_id: u64, workflow: &str, job_id: u64, job_name: &str,
        theme: Theme, cx: &mut Context<Self>,
    ) -> Div {
        actions().children([(false, "入力欄へ入れる"), (true, "AI に渡して直す")].map(|(send, label)| {
            let (repo, workflow, job_name) = (repo.clone(), workflow.to_owned(), job_name.to_owned());
            ui::compact_button((if send { "github-job-fix-send" } else { "github-job-fix-insert" }, job_id),
                label, ButtonVariant::Secondary, false, !self.github.fix_busy, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let (target, workflow, job_name) = (repo.clone(), workflow.clone(), job_name.clone());
                    let batch = FixSend { pull: None, started: Instant::now() };
                    root.start_github_fix(&repo, batch, send, move || {
                        let log = github::failed_job_log(&target, job_id);
                        Some(github::format_failed_job_prompt(&workflow, run_id, &job_name, log.as_deref()))
                    }, cx);
                }))
        }))
    }

    pub(super) fn render_pull_fix_actions(
        &self, key: PullKey, detail: &github::PullDetail, theme: Theme, cx: &mut Context<Self>,
    ) -> Option<Div> {
        let failed = detail.pull.checks.iter().filter(|check| check.state == CheckState::Failed)
            .map(check_key).collect::<BTreeSet<_>>();
        let has_reviews = fix_reviews(detail).next().is_some();
        if failed.is_empty() && !has_reviews {
            return None;
        }
        let (checks, reviews) = self.github.fix_selection.get(&key).map_or((0, 0), |selection| {
            (selection.checks.intersection(&failed).count(),
                fix_reviews(detail).filter(|comment| selection.reviews.contains(&review_key(comment))).count())
        });
        let selected = checks + reviews > 0;
        let ready = selected && !self.github.fix_busy;
        let (all_key, clear_key) = (key.clone(), key.clone());
        let bar = actions()
                .child(ui::compact_button("github-fix-all", "失敗チェックを全選択", ButtonVariant::Ghost,
                    false, !failed.is_empty() && checks < failed.len(), theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.fix_selection.entry(all_key.clone()).or_default().checks = failed.clone();
                        cx.notify();
                    })))
                .child(ui::compact_button("github-fix-clear", "選択を外す", ButtonVariant::Ghost, false, selected, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.fix_selection.remove(&clear_key);
                        cx.notify();
                    })))
                .children([(false, "github-fix-insert", "入力欄へ入れる"), (true, "github-fix-send", "AI に渡して直す")].map(|(send, id, label)| {
                    let key = key.clone();
                    ui::compact_button(id, label, ButtonVariant::Secondary, false, ready, theme)
                        .debug_selector(move || id.into())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| root.start_pull_fix(key.clone(), send, cx)))
                }));
        Some(div().flex().flex_col().gap(theme::SP_2)
            .child(message(&format!("選択: チェック {checks} 件 / 指摘 {reviews} 件"), theme))
            .child(bar))
    }
}
