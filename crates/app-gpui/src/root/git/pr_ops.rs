use super::*;

impl RootView {
    pub(in crate::root) fn report_pr(&mut self, text: String) -> Result<(), String> {
        self.fill.note(text.clone());
        self.last_pr = Some(text);
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn create_pull_request(&mut self) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let project = self.thread_project()?;
        let title = self.palette_query();
        let draft = self.composer.draft.clone();
        self.manual_command("gh.pr.create",
            move || hisyocode_core::git::pr_open::create_in(&project, &title, &draft, &Default::default()), Self::report_pr)
    }

    pub(in crate::root) fn list_pr_stack(&mut self) -> Result<(), String> {
        let project = self.thread_project()?;
        self.manual_command("gh.pr.stack", move || {
            hisyocode_core::git::pr_open::list_stack_in(&project).map(|stacks| hisyocode_core::git::pr_open::format_stack(&stacks))
        }, Self::report_pr)
    }

    pub(in crate::root) fn show_pr_status(&mut self) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let project = self.thread_project()?;
        self.manual_command("gh.pr.status",
            move || hisyocode_core::git::pr_open::status_in(&project, None).map(|status| status.summary()),
            Self::report_pr)
    }

    pub(in crate::root) fn show_pr_logs(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.logs", move || hisyocode_core::git::pr_open::failed_logs(&cwd, None, 80), Self::report_pr)
    }

    pub(in crate::root) fn rerun_pr_checks(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.rerun", move || hisyocode_core::git::pr_open::rerun_failed(&cwd, None), Self::report_pr)
    }

    pub(in crate::root) fn watch_pr(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.watch", move || {
            let number = hisyocode_core::git::pr_open::status(&cwd, None)?.number;
            Ok((cwd, number))
        }, |root, key| {
            if root.pr_watches.contains_key(&key) {
                return Err("この PR は見張り中".into());
            }
            root.pr_watch_generation += 1;
            let (cwd, number) = key.clone();
            root.pr_watches.insert(key, refresh::WatchedPull::new(cwd, number, root.pr_watch_generation));
            root.report_pr(format!("PR #{number} を見張る"))
        })
    }

    pub(in crate::root) fn unwatch_pr(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.pr.unwatch", move || {
            let number = hisyocode_core::git::pr_open::status(&cwd, None)?.number;
            Ok((cwd, number))
        }, |root, key| {
            if root.pr_watches.remove(&key).is_none() {
                return Err("見張り中の PR がありません".into());
            }
            root.finish_review_comment(format!("PR #{} の見張りをやめました", key.1))
        })
    }

    pub(in crate::root) fn list_review_threads(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.review.threads", move || {
            let status = hisyocode_core::git::pr_open::status(&cwd, None)?;
            let threads = hisyocode_core::git::pr_open::review_threads(&cwd, status.number)?;
            let text = if threads.is_empty() { "未解決の指摘がありません".into() } else {
                threads.iter().enumerate().map(|(i, thread)| {
                    let line = thread.line.map(|n| n.to_string()).unwrap_or_default();
                    let comment = thread.comments.last().map(|(author, body)| format!("@{author}: {body}")).unwrap_or_default();
                    format!("{}. {}:{line}\n{comment}", i + 1, thread.path)
                }).collect::<Vec<_>>().join("\n\n")
            };
            Ok((cwd, threads, text))
        }, |root, (cwd, threads, text)| {
            root.last_review_threads = threads;
            root.last_review_threads_cwd = Some(cwd);
            root.report_pr(text)
        })
    }

    fn review_thread_input(&self) -> Result<(usize, String), String> {
        let raw = self.palette_query();
        let (index, body) = raw.split_once(char::is_whitespace).ok_or_else(|| "指摘番号を入力".to_string())?;
        let index = index.parse::<usize>().map_err(|_| "その番号の指摘がありません".to_string())?;
        if index == 0 || index > self.last_review_threads.len() { return Err("その番号の指摘がありません".into()); }
        Ok((index - 1, body.trim().to_string()))
    }

    pub(in crate::root) fn reply_review_thread(&mut self) -> Result<(), String> {
        let (index, body) = self.review_thread_input()?;
        if body.is_empty() { return Err("返信を入力してください".into()); }
        let cwd = self.review_threads_cwd()?;
        let id = self.last_review_threads[index].id.clone();
        self.manual_command("gh.review.reply", move || {
            if !cwd.is_dir() { return Err("先にレビュー指摘を表示してください".into()); }
            hisyocode_core::git::pr_open::reply_thread(&cwd, &id, &body)
        }, Self::finish_review_comment)
    }

    pub(in crate::root) fn resolve_review_thread(&mut self) -> Result<(), String> {
        let index = self.palette_query().parse::<usize>().map_err(|_| "その番号の指摘がありません".to_string())?;
        if index == 0 || index > self.last_review_threads.len() { return Err("その番号の指摘がありません".into()); }
        let cwd = self.review_threads_cwd()?;
        let id = self.last_review_threads[index - 1].id.clone();
        self.manual_command("gh.review.resolve", move || {
            if !cwd.is_dir() { return Err("先にレビュー指摘を表示してください".into()); }
            hisyocode_core::git::pr_open::resolve_thread(&cwd, &id)
        }, Self::finish_review_comment)
    }

    fn finish_review_comment(&mut self, text: String) -> Result<(), String> {
        self.fill.note(text);
        self.palette.close();
        Ok(())
    }

    fn review_threads_cwd(&self) -> Result<std::path::PathBuf, String> {
        self.last_review_threads_cwd.clone().ok_or_else(|| "先にレビュー指摘を表示してください".into())
    }

    pub(in crate::root) fn login_git_host(&mut self) -> Result<(), String> {
        self.start_git_login_tab(self.palette_query(), self.active_cwd())
    }

    pub(in crate::root) fn review_pull_request(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let action = hisyocode_core::git::pr_open::ReviewAction::parse(&self.palette_query())?;
        let body = self.composer.draft.clone();
        self.manual_command("gh.pr.review", move || {
            if !hisyocode_core::git::pr_open::available() {
                return Err("gh がありません".into());
            }
            hisyocode_core::git::pr_open::review(&cwd, action, &body)
        }, Self::report_pr)
    }

    pub(in crate::root) fn request_merge_pull_request(&mut self) -> Result<(), String> {
        let project = self.thread_project()?;
        let method = self.palette_query();
        self.manual_command("gh.pr.merge.prepare", move || {
            hisyocode_core::git::pr_open::status_in(&project, None).map(|status| (project, status))
        }, move |root, (project, view)| {
            root.pending_merge_project = Some(project);
            root.pending_confirm = Some(PendingConfirm {
                command: format!("merge:{method}:{}", view.head_sha),
                title: "PR をマージ".into(),
                detail: format!("PR #{}「{}」を {} へマージ\nHEAD {}", view.number, view.title, view.base_ref, &view.head_sha[..view.head_sha.len().min(7)]),
                thread_keys: Vec::new(),
            });
            root.palette.close();
            Ok(())
        })
    }

    fn report_issues(&mut self, (cwd, text): (std::path::PathBuf, String)) -> Result<(), String> {
        self.fill.note(text.clone());
        self.last_issues = Some((cwd, text));
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn list_issues(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        self.manual_command("gh.issue.list",
            move || hisyocode_core::git::issues::list(&cwd).map(|text| (cwd, text)), Self::report_issues)
    }

    pub(in crate::root) fn create_issue(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let title = self.palette_query();
        let body = self.composer.draft.clone();
        self.manual_command("gh.issue.create",
            move || hisyocode_core::git::issues::create(&cwd, &title, &body).map(|text| (cwd, text)), Self::report_issues)
    }

    pub(crate) fn project_issues(&self) -> Option<&str> {
        let (cwd, text) = self.last_issues.as_ref()?;
        (text != "完了" && self.settings_project_path().as_deref() == Some(cwd.as_path())).then_some(text)
    }
}
