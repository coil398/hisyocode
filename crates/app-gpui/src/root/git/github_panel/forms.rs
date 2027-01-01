use super::*;

impl RootView {
    fn open_pr_form(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        self.github.pr_form = true;
        if self.github.draft("pr-base").is_empty() {
            if let Some(project) = self.github.repo().map(|repo| repo.project.clone()) {
                self.run_github(
                    move || Ok(hisyocode_core::git::pr_open::default_base(&project)),
                    |root, base| {
                        if root.github.draft("pr-base").is_empty() {
                            root.github.set_draft("pr-base", base);
                        }
                    },
                    cx,
                );
            }
        }
        self.focus_github_draft("pr-title");
        self.ensure_focus_for_window(window, cx).focus(window);
        cx.notify();
    }

    fn generate_pr_draft(&mut self, cx: &mut Context<Self>) {
        let Some(home) = self.term_base.clone() else { return };
        let Some(project) = self.github.repo().map(|repo| repo.project.clone()) else { return };
        let base = self.github.draft("pr-base").trim().to_owned();
        let session = self.list.selected_session();
        let agent = session
            .map(|session| session.agent.clone())
            .filter(hisyocode_core::session::titles::supported)
            .unwrap_or(hisyocode_core::session::AgentKind::Claude);
        let native_id = session.map(|session| session.id.0.clone());
        let conversation = session.map(hisyocode_core::generate::conversation_excerpt).unwrap_or_default();
        let location = project.location.clone();
        self.run_github(
            move || {
                let mut context = hisyocode_core::git::pr_open::draft_context(&project, &base)?;
                context.conversation = conversation;
                let account = native_id
                    .and_then(|id| hisyocode_core::event_replay::load_meta(&home, &id))
                    .and_then(|meta| meta.account_profile);
                let prompt = hisyocode_core::generate::pr_draft_prompt(&context);
                let output = hisyocode_core::session::titles::TitleCli
                    .complete(&home, &agent, &location, account.as_deref(), &prompt, 90, 16 * 1024)
                    .map_err(|_| "文案を生成できませんでした".to_owned())?;
                hisyocode_core::generate::parse_pr_draft(&output).ok_or_else(|| "文案を生成できませんでした".to_owned())
            },
            |root, (title, body)| {
                root.github.set_draft("pr-title", title);
                root.github.set_draft("pr-body", body);
            },
            cx,
        );
    }

    fn submit_pr_form(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned() else { return };
        let key = RepoKey::from(&repo);
        let project = repo.project;
        let title = self.github.draft("pr-title").to_owned();
        let body = self.github.draft("pr-body").to_owned();
        let options = hisyocode_core::git::pr_open::CreateOptions {
            base: Some(self.github.draft("pr-base").to_owned()),
            draft: self.github.pr_draft,
        };
        self.run_github(
            move || hisyocode_core::git::pr_open::create_in(&project, &title, &body, &options),
            move |root, text| {
                root.github.invalidate_pulls(&key, None);
                for key in ["pr-title", "pr-body"] {
                    root.github.drafts.remove(key);
                }
                root.github.pr_form = false;
                root.github.refresh_now = true;
                root.focus_composer();
                root.fill.note(text.clone());
                root.last_pr = Some(text);
            },
            cx,
        );
    }

    pub(in crate::root) fn draft_field(
        &self,
        id: &'static str,
        key: &'static str,
        hint: &'static str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let focused = self.focus == Focus::GithubDraft && self.github.editing == Some(key);
        let multiline = matches!(key, "pr-body" | "review-body" | "review-line");
        ui::input_shell(id, focused, false, theme)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .when(multiline, |field| field.items_start().min_h(px(96.)).max_h(px(220.)).overflow_y_scroll().py(theme::SP_1_5))
            .when(!multiline, |field| field.h(theme::CONTROL_H))
            .px(theme::SP_2)
            .child(input_field(&self.text_input, InputField::GithubDraft(key), self.github.draft(key), hint, cx).flex_1().min_w_0())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |root, _: &MouseDownEvent, window, cx| {
                    root.focus_github_draft(key);
                    root.ensure_focus_for_window(window, cx).focus(window);
                    cx.notify();
                }),
            )
    }

    pub(super) fn render_pr_form(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let bar = div().flex().flex_col().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_2).flex_shrink_0().border_b_1().border_color(rgb(theme.line));
        if !self.github.pr_form {
            return bar.child(actions().child(
                ui::compact_button("github-pr-new", "PR を作る", ButtonVariant::Secondary, false, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| root.open_pr_form(window, cx))),
            ));
        }
        let draft = self.github.pr_draft;
        bar.child(self.draft_field("github-pr-title-field", "pr-title", "件名", theme, cx))
            .child(self.draft_field("github-pr-body-field", "pr-body", "本文", theme, cx))
            .child(self.draft_field("github-pr-base-field", "pr-base", "宛先ブランチ", theme, cx))
            .child(
                actions()
                    .child(
                        ui::compact_button("github-pr-draft", "ドラフト", ButtonVariant::Secondary, draft, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.github.pr_draft = !root.github.pr_draft;
                                cx.notify();
                            })),
                    )
                    .child(
                        ui::compact_button("github-pr-generate", "文案を生成", ButtonVariant::Secondary, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| root.generate_pr_draft(cx))),
                    )
                    .child(
                        ui::compact_button("github-pr-submit", "作成", ButtonVariant::Primary, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| root.submit_pr_form(cx))),
                    )
                    .child(
                        ui::compact_button("github-pr-cancel", "閉じる", ButtonVariant::Ghost, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.github.pr_form = false;
                                root.focus_composer();
                                cx.notify();
                            })),
                    ),
            )
    }

    pub(super) fn thread_links(&self) -> Vec<hisyocode_core::git::prlink::PrLink> {
        self.list
            .selected_session()
            .and_then(|session| self.sidebar.store.threads.get(&self.thread_anchor(&hisyocode_core::threads::ThreadKey::of(session))))
            .map(|meta| meta.links.clone())
            .unwrap_or_default()
    }

    pub(super) fn toggle_thread_link(&mut self, link: hisyocode_core::git::prlink::PrLink, cx: &mut Context<Self>) {
        let Some(key) = self.list.selected_session().map(hisyocode_core::threads::ThreadKey::of).map(|key| self.thread_anchor(&key)) else { return };
        if self.thread_links().iter().any(|item| item.url == link.url) {
            self.sidebar.unlink_item(key, &link.url);
        } else {
            self.sidebar.link_item(key, link);
            self.apply_closed_pr_action();
        }
        cx.notify();
    }

    pub(in crate::root) fn render_thread_links(&self, theme: Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.thread_links()
            .into_iter()
            .enumerate()
            .map(|(index, link)| {
                use hisyocode_core::git::prlink::{LinkKind, PrState};
                let issue = link.kind == LinkKind::Issue;
                let label = format!("{} #{}", if issue { "Issue" } else { "PR" }, link.number);
                let state = match link.state {
                    PrState::Open => "オープン",
                    PrState::Merged => "マージ",
                    PrState::Closed => "クローズ",
                };
                let tooltip = match &link.title {
                    Some(title) => format!("{title}（{state}）"),
                    None => state.to_owned(),
                };
                let number = link.number;
                let url = link.url.clone();
                let item = if issue {
                    LinkItem::github("Issue", number, link.title.as_deref().unwrap_or_default(), link.url.clone())
                } else {
                    LinkItem::github("PR", number, link.title.as_deref().unwrap_or_default(), link.url.clone())
                };
                let open = toolbar_button(("github-thread-link", index), &label, &tooltip, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.close_thread_info();
                        root.show_panel_tab(if issue { PanelTab::Issue } else { PanelTab::Pull });
                        root.show_github_detail(if issue { Query::Issue(number) } else { Query::Pull(number) }, cx);
                    }));
                div()
                    .flex()
                    .items_center()
                    .child(with_link_actions(open, item, true, cx))
                    .child(
                        ui::icon_close_button(("github-thread-unlink", index), "外す", theme).on_click(
                            cx.listener(move |root, _: &ClickEvent, _, cx| {
                                if let Some(key) = root.list.selected_session().map(hisyocode_core::threads::ThreadKey::of) {
                                    root.sidebar.unlink_item(key, &url);
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .into_any_element()
            })
            .collect()
    }

    pub(super) fn clear_github_compose(&mut self) {
        if self.focus == Focus::GithubDraft && self.github.editing == Some("compose") {
            self.focus_composer();
        }
        self.github.clear_compose();
    }

    pub(super) fn begin_compose(&mut self, compose: Compose, window: &mut gpui::Window, cx: &mut Context<Self>) {
        self.github.clear_compose();
        self.github.compose = Some(compose);
        self.github.compose_selection = self.selection_revision;
        self.focus_github_draft("compose");
        self.ensure_focus_for_window(window, cx).focus(window);
        cx.notify();
    }

    fn finish_github_edit(&mut self, sent: Option<Compose>, note: &str) {
        if sent.is_some() && self.github.compose == sent {
            self.github.clear_compose();
        }
        self.github.refresh_now = true;
        self.focus_composer();
        self.fill.note(note);
    }

    pub(super) fn submit_compose(&mut self, cx: &mut Context<Self>) {
        let Some(compose) = self.github.compose.clone() else { return };
        let Some(repo) = self.github.repo().cloned() else { return };
        if let Some(number) = compose.pull_number() {
            self.submit_pull_edit(repo, number, compose, cx);
            return;
        }
        let text = self.github.draft("compose").trim().to_owned();
        let sent = Some(compose.clone());
        let (number, edit, note) = match compose {
            Compose::IssueComment(number) => (number, github::IssueEdit::Comment(text), "コメントしました"),
            Compose::IssueLabels(number) => {
                let (add, remove) = github::split_changes(&text);
                (number, github::IssueEdit::Labels { add, remove }, "ラベルを変更しました")
            }
            Compose::IssueAssignees(number) => {
                let (add, remove) = github::split_changes(&text);
                (number, github::IssueEdit::Assignees { add, remove }, "担当を変更しました")
            }
            Compose::PullReviewers(_) | Compose::PullLabels(_) => unreachable!(),
        };
        self.run_github(
            move || github::edit_issue(&repo, number, &edit),
            move |root, ()| root.finish_github_edit(sent, note),
            cx,
        );
    }

    fn submit_pull_edit(&mut self, repo: Repository, number: u64, compose: Compose, cx: &mut Context<Self>) {
        let text = self.github.draft("compose").to_owned();
        let (add, remove) = github::split_changes(&text);
        let (edit, note) = match compose {
            Compose::PullReviewers(_) => (
                github::PullEdit { add_reviewers: add, remove_reviewers: remove, ..Default::default() },
                "レビュアーを更新しました",
            ),
            Compose::PullLabels(_) => (
                github::PullEdit { add_labels: add, remove_labels: remove, ..Default::default() },
                "ラベルを更新しました",
            ),
            _ => unreachable!(),
        };
        let key = RepoKey::from(&repo);
        let revision = self.github_compose_revision();
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move { github::edit_pull(&repo, number, &edit) }).await;
            let _ = view.update(cx, |root, cx| {
                root.finish_pull_edit((key, number), revision, &text, note, result);
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn github_compose_revision(&self) -> (u64, usize, usize) {
        (self.selection_revision, self.github.generation, self.github.compose_revision)
    }

    pub(super) fn finish_pull_edit(
        &mut self, (key, number): PullKey, revision: (u64, usize, usize), text: &str, note: &str, result: Result<(), String>,
    ) {
        let active = self.github_compose_revision() == revision
            && self.github.detail == Some(Query::Pull(number))
            && self.panel_tab() == Some(PanelTab::Pull)
            && self.github.repo().is_some_and(|repo| RepoKey::from(repo) == key);
        match result {
            Ok(()) => {
                self.github.invalidate_pulls(&key, Some(number));
                if active {
                    self.last_error = None;
                    if self.github.draft("compose") == text {
                        self.clear_github_compose();
                    }
                    self.fill.note(note);
                }
            }
            Err(error) => self.last_error = Some(error)
        }
    }

    pub(super) fn set_issue_state(&mut self, number: u64, close: bool, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned() else { return };
        let edit = if close { github::IssueEdit::Close } else { github::IssueEdit::Reopen };
        let note = if close { "Issue を閉じました" } else { "Issue を開き直しました" };
        self.run_github(
            move || github::edit_issue(&repo, number, &edit),
            move |root, ()| root.finish_github_edit(None, note),
            cx,
        );
    }

    /// 入力欄と送信ボタン。詳細画面の下に置く。
    pub(super) fn render_compose(&self, theme: Theme, cx: &mut Context<Self>) -> Option<Div> {
        let compose = self.github.compose.as_ref()?;
        if compose.pull_number().is_some() != matches!(self.github.detail, Some(Query::Pull(_))) {
            return None;
        }
        Some(
            div()
                .flex()
                .items_center()
                .gap(theme::SP_1_5)
                .child(div().flex_1().min_w_0().child(
                    self.draft_field("github-compose-field", "compose", compose.hint(), theme, cx),
                ))
                .child(
                    ui::compact_button(
                        "github-compose-submit",
                        if compose.pull_number().is_some() { "保存" } else { "送信" },
                        ButtonVariant::Secondary,
                        false,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.submit_compose(cx);
                    })),
                ),
        )
    }

    pub(in crate::root) fn github_draft(&mut self, project: &ProjectDirectory, draft: String) -> Result<(), String> {
        if self.new_thread.open
            && (!self.composer.draft.is_empty() || !self.composer.attachments.is_empty())
        {
            return Err("新規スレッドに下書きがあります".into());
        }
        let location = self
            .live
            .locations
            .iter()
            .position(|location| location == &project.location)
            .or_else(|| {
                cfg!(unix)
                    .then(|| {
                        self.live
                            .locations
                            .iter()
                            .position(|location| *location == Location::Native)
                    })
                    .flatten()
            })
            .ok_or("この作業場所が見つかりません")?;
        let workspace = self
            .current_workspace()
            .filter(|workspace| {
                Self::local_project(workspace.folder.as_ref(), workspace.location.clone()).as_ref()
                    == Ok(project)
            })
            .map(|workspace| workspace.id);
        self.open_new_thread()?;
        let location = self.live.locations[location].clone();
        self.set_fresh_location(None, location);
        self.set_fresh_folder(project.cwd.to_string_lossy().into_owned());
        self.new_thread.workspace = workspace;
        self.composer.set_draft(draft);
        Ok(())
    }

    pub(super) fn start_pull_thread(&mut self, project: ProjectDirectory, draft: String, cx: &mut Context<Self>) {
        let selection = self.selection_revision;
        self.run_github(
            move || github::main_checkout(&project),
            move |root, project| {
                if root.selection_revision == selection {
                    root.last_error = root.open_pull_draft(&project, draft).err();
                }
            },
            cx,
        );
    }

    fn open_pull_draft(&mut self, project: &ProjectDirectory, draft: String) -> Result<(), String> {
        self.github_draft(project, draft)?;
        self.new_thread.worktree = Some(false);
        self.new_thread.worktree_base = None;
        self.new_thread.worktree_branch = None;
        Ok(())
    }

    pub(in crate::root) fn start_worktree_thread(
        &mut self,
        project: ProjectDirectory,
        start: impl FnOnce() -> Result<github::WorktreeStart, String> + Send + 'static,
        draft: String,
        cx: &mut Context<Self>,
    ) {
        self.run_github(
            start,
            move |root, start| match root.github_draft(&project, draft) {
                Ok(()) => {
                    root.new_thread.worktree = Some(true);
                    root.new_thread.worktree_base = Some(start.base);
                    root.new_thread.worktree_branch = Some(start.branch);
                }
                Err(error) => root.last_error = Some(error),
            },
            cx,
        );
    }
}
