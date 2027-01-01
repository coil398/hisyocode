use super::*;

#[derive(Default)]
pub(super) struct Artifacts {
    pub(super) source: Option<ArtifactQuery>,
    pub(super) generation: u64,
    pub(super) job: Option<gpui::Task<()>>,
    pub(super) rows: Vec<ArtifactRow>,
    pub(super) rows_generation: u64,
    pub(super) port_failures: u32,
}

fn port_poll_interval(consecutive_failures: u32) -> Duration {
    let secs = match consecutive_failures {
        0 => 5,
        1 => 15,
        2 => 30,
        _ => 60,
    };
    Duration::from_secs(secs)
}

pub(super) struct ArtifactQuery {
    pub(super) scope: super::super::file_preview::FileTabScope,
    pub(super) local_revision: (u64, u64),
    pub(super) remote_history: Weak<Session>,
    pub(super) git_revision: u64,
}

impl PartialEq for ArtifactQuery {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.local_revision == other.local_revision
            && Weak::ptr_eq(&self.remote_history, &other.remote_history)
            && self.git_revision == other.git_revision
    }
}

pub(super) struct ArtifactRow {
    pub(super) index: usize,
    pub(super) label: String,
    pub(super) detail: String,
    pub(super) glyph: Icon,
    pub(super) path: Option<PathBuf>,
    pub(super) thumb: Option<PathBuf>,
    pub(super) git: bool,
}

fn load_artifacts(
    session: Option<&Session>, location: Option<Location>, remote: bool,
    git: Option<(ProjectDirectory, Vec<(PathBuf, bool)>)>,
) -> Vec<ArtifactRow> {
    let _span = hisyocode_core::dlog::slow("artifacts.scan");
    let mut rows = Vec::new();
    let mut listed = BTreeSet::new();
    if let Some((session, location)) = session.zip(location) {
        for (index, (path, source)) in thread_details::artifacts(session).into_iter().enumerate() {
            let full = (!remote).then(|| {
                let full = if path.has_root() { path.clone() } else { session.cwd.as_ref()?.join(&path) };
                if full.is_absolute() && full.is_file() {
                    Some(full)
                } else {
                    ProjectDirectory::new(&full, location.clone()).ok()
                        .and_then(|project| project_files::filesystem_root(&project).ok())
                }
            }).flatten();
            if let Some(full) = &full {
                listed.insert(full.clone());
            }
            let detail = path.display().to_string();
            let label = if path.has_root() {
                path.file_name().map_or_else(|| detail.clone(), |name| name.to_string_lossy().into_owned())
            } else {
                project_files::relative_label(&path)
            };
            let glyph = match source {
                ArtifactSource::Change if !file_view::is_image(&path) => Icon::File,
                ArtifactSource::Change | ArtifactSource::Image => Icon::Image,
                ArtifactSource::Attachment => Icon::Download,
            };
            let thumb = full.as_ref().filter(|path| file_view::is_image(path) && path.is_file()).cloned();
            rows.push(ArtifactRow { index, label, detail, glyph, path: full, thumb, git: false });
        }
    }
    if let Some((project, files)) = git {
        if let Ok(root) = project_files::filesystem_root(&project) {
            for (index, (path, deleted)) in files.into_iter().enumerate() {
                if listed.contains(&root.join(&path)) {
                    continue;
                }
                let label = project_files::relative_label(&path);
                rows.push(ArtifactRow {
                    index, detail: label.clone(), label,
                    glyph: if deleted { Icon::X } else { Icon::FileDiff },
                    path: (!deleted).then_some(path), thumb: None, git: true,
                });
            }
        }
    }
    rows
}

impl RootView {
    pub(in crate::root) fn sync_browser_ports(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Browser) {
            if self.focus == Focus::BrowserAddress {
                self.focus_composer();
            }
            return;
        }
        let project = if !self.new_thread.open {
            self.panel_remote_thread().map(PanelSource::Remote)
        } else {
            None
        }.or_else(|| self.terminal_project().ok().map(PanelSource::Local));
        if self.right_panel.port_project != project {
            self.right_panel.port_project = project.clone();
            self.right_panel.port_read_at = None;
            self.right_panel.artifacts.port_failures = 0;
            self.right_panel.ports = Latest::default();
            self.right_panel.browser_actions.clear();
        }
        let Some(project) = project else { return };
        let interval = port_poll_interval(self.right_panel.artifacts.port_failures);
        if self.right_panel.port_reading
            || self
                .right_panel
                .port_read_at
                .is_some_and(|at| at.elapsed() < interval)
        {
            return;
        }
        self.right_panel.port_reading = true;
        let remote = match &project {
            PanelSource::Remote(source) => self.remotes.iter().find(|remote| remote.owns(source))
                .map(|remote| remote.project_ports(source)),
            PanelSource::Local(_) => None,
        };
        let pids: Vec<_> = match &project {
            PanelSource::Local(project) => self.running_actions.iter()
                .filter(|((cwd, _), _)| cwd.as_deref() == Some(project.cwd.as_path()))
                .map(|(_, child)| child.id())
                .collect(),
            PanelSource::Remote(_) => Vec::new(),
        };
        cx.spawn(async move |view, cx| {
            let queried = project.clone();
            let (ports, actions) = cx
                .background_executor()
                .spawn(async move {
                    let actions = match &queried {
                        PanelSource::Local(project) => project_actions::config_root(project)
                            .map(|cwd| project_actions::load(&cwd).actions.into_iter()
                                .map(|action| (cwd.clone(), action)).collect()),
                        PanelSource::Remote(_) => Ok(Vec::new()),
                    };
                    let ports = match queried {
                        PanelSource::Local(project) => project_ports::listening(&project, &pids).map(|ports| {
                            let name = if ports.is_empty() { None } else { project_ports::worktree_name(&project) };
                            ports.into_iter().map(|port| {
                                let url = name.as_deref()
                                    .map_or_else(|| format!("http://localhost:{port}"), |name| project_ports::named_url(name, port));
                                (port, url)
                            }).collect()
                        }),
                        PanelSource::Remote(_) => remote.ok_or_else(|| "接続先が見つかりません".to_owned())
                            .and_then(|query| query.read()),
                    };
                    (ports, actions)
                })
                .await;
            let _ = view.update(cx, |root, cx| root.accept_browser_ports(&project, ports, actions, cx));
        })
        .detach();
    }

    pub(super) fn accept_browser_ports(
        &mut self, project: &PanelSource<ProjectDirectory>, ports: Result<BTreeMap<u16, String>, String>,
        actions: Result<Vec<(PathBuf, project_actions::ProjectAction)>, String>, cx: &mut Context<Self>,
    ) {
        let state = &mut self.right_panel;
        state.port_reading = false;
        if state.port_project.as_ref() != Some(project) {
            self.notify_right_panel(cx);
            return;
        }
        state.port_read_at = Some(Instant::now());
        let error = ports.as_ref().err().cloned();
        if error.is_some() {
            state.artifacts.port_failures = state.artifacts.port_failures.saturating_add(1);
        } else {
            state.artifacts.port_failures = 0;
        }
        let mut changed = state.ports.accept(ports);
        if let Some(error) = error.filter(|_| changed) {
            hisyocode_core::dlog::err("project_ports.listen", &error);
        }
        if let Ok(actions) = actions {
            changed |= state.browser_actions != actions;
            state.browser_actions = actions;
        }
        if changed {
            self.notify_right_panel(cx);
        }
    }

    fn open_browser_address(&mut self) -> Result<(), String> {
        if self.is_open_html_url(&self.right_panel.address) {
            self.open_external_url(self.right_panel.address.clone());
            return Ok(());
        }
        let url = thread_details::browser_url(&self.right_panel.address)
            .ok_or("http または https の URL を入力")?;
        self.open_external_url(url);
        Ok(())
    }

    pub(in crate::root) fn browser_address_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
        if self.focus != Focus::BrowserAddress
            || self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
        {
            return None;
        }
        match stroke {
            "enter" => {
                let url = self.right_panel.address.clone();
                Some(if self.displaying_web_plugin() { self.open_browser_address() }
                    else { self.open_development_preview(&url) })
            }
            "backspace" => {
                self.right_panel.address.pop();
                Some(Ok(()))
            }
            "escape" => {
                self.focus_composer();
                Some(Ok(()))
            }
            _ => None,
        }
    }

    pub(super) fn render_browser_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let urls = self
            .panel_session()
            .map(thread_details::thread_urls)
            .unwrap_or_default();
        let in_app = !self.displaying_web_plugin();
        let mut rows = panel_scroll("browser-links");
        if in_app && !self.right_panel.browser_actions.is_empty() {
            rows = rows.child(panel_heading(self.label("起動コマンド"), theme));
            for (index, (cwd, action)) in self.right_panel.browser_actions.iter().enumerate() {
                let running = self.running_actions.contains_key(&(Some(cwd.clone()), action.id.clone()));
                let id = action.id.clone();
                rows = rows.child(div().flex().items_center().gap(theme::SP_1)
                    .child(single_line(action.label.clone()).flex_1().min_w_0())
                    .child(preview_button(("preview-action", index), self.label(if running { "停止" } else { "起動" }), true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.toggle_preview_action(id.clone()).err();
                            root.right_panel.artifacts.port_failures = 0;
                            root.right_panel.port_read_at = None;
                            root.sync_browser_ports(cx);
                            root.notify_right_panel(cx);
                        }))));
            }
        }
        let preview_label = in_app.then(|| self.label("プレビュー"));
        rows = rows.when(!urls.is_empty(), |rows| rows.child(panel_heading("会話のリンク", theme)))
            .children(
                urls.into_iter()
                    .enumerate()
                    .map(|(index, url)| {
                        browser_link(
                            ("thread-url", index),
                            format!("browser-thread-url-{index}"),
                            url.clone(),
                            url,
                            preview_label,
                            theme,
                            cx,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
        if self.right_panel.port_project.is_some() {
            let ports = &self.right_panel.ports;
            if ports.error.is_some() {
                rows = rows.child(panel_message("ポートを確認できません", theme).debug_selector(|| "ports-error".into()));
            }
            match &ports.data {
                None if ports.unread() && self.right_panel.port_reading => {
                    rows = rows.child(panel_message("開発サーバーを確認中", theme));
                }
                Some(ports) if !ports.is_empty() => {
                    rows = rows.child(panel_heading("開発サーバー", theme)).children(
                        ports
                            .iter()
                            .map(|(port, url)| {
                                let label = if matches!(self.right_panel.port_project, Some(PanelSource::Remote(_))) {
                                    format!("ポート {port}")
                                } else {
                                    url.clone()
                                };
                                browser_link(
                                    ("dev-port", usize::from(*port)),
                                    format!("browser-local-port-{port}"),
                                    label,
                                    url.clone(),
                                    preview_label,
                                    theme,
                                    cx,
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                }
                _ => {}
            }
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_2)
                    .mx(theme::SP_3)
                    .my(theme::SP_2)
                    .flex_shrink_0()
                    .child(
                        ui::input_shell("browser-address", self.focus == Focus::BrowserAddress, false, theme)
                            .min_w_0().flex_1().h(theme::CONTROL_H)
                            .px(theme::SP_2).flex().items_center()
                            .child(input_field(
                                &self.text_input,
                                InputField::BrowserAddress,
                                &self.right_panel.address,
                                "URL",
                                cx,
                            ))
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.focus = Focus::BrowserAddress;
                                root.ensure_focus_for_window(window, cx).focus(window);
                                root.notify_right_panel(cx);
                            })),
                    )
                    .when(in_app, |bar| bar.child(
                        preview_button("browser-preview-address", self.label("プレビュー"), true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                let url = root.right_panel.address.clone();
                                root.last_error = root.open_development_preview(&url).err();
                                root.right_panel.artifacts.port_failures = 0;
                                root.notify_right_panel(cx);
                            })),
                    ))
                    .child(
                        ui::compact_button("browser-open-address", self.label("外部で開く"), ButtonVariant::Secondary, false, true, theme)
                            .tooltip(theme::tooltip("URL を開く"))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_browser_address().err();
                                root.notify_right_panel(cx);
                            })),
                    ),
            )
            .when(in_app, |panel| panel.child(self.render_browser_controls(theme, cx)))
            .child(if self.preview_visible() { self.render_development_preview(theme, cx) }
                else { rows.into_any_element() })
            .into_any_element()
    }

    fn artifact_query(&self) -> ArtifactQuery {
        let remote = self.panel_remote().and_then(|(remote, thread)| remote.session_ref(thread));
        ArtifactQuery {
            scope: self.file_tab_scope(),
            local_revision: (self.refresh.revision, self.list.detail_revision),
            remote_history: remote.as_ref().map_or_else(Weak::new, Arc::downgrade),
            git_revision: self.project_git.files_revision,
        }
    }

    pub(in crate::root) fn sync_artifacts(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Artifacts) {
            return;
        }
        let source = self.artifact_query();
        let artifacts = &mut self.right_panel.artifacts;
        if artifacts.source.as_ref() == Some(&source) {
            return;
        }
        artifacts.generation += 1;
        let generation = artifacts.generation;
        if artifacts.source.as_ref().is_none_or(|old| old.scope != source.scope) {
            artifacts.rows.clear();
        }
        artifacts.source = Some(source);
        let remote = self.terminal_remote();
        let session = if self.new_thread.open {
            None
        } else if let Some((remote, thread)) = self.panel_remote() {
            remote.session_ref(thread)
        } else if self.displaying_web_plugin() {
            self.plugins.context_session.clone()
        } else {
            self.list.selected_snapshot()
        };
        let location = session.as_ref().map(|session| self.live.session_location(session));
        let git = self.project_git.files.data.as_ref()
            .zip(self.project_git.branches.as_ref())
            .and_then(|(files, branches)| {
                let project = self.terminal_project().ok()?;
                let repo = ProjectDirectory::new(&branches.root, project.location).ok()?;
                Some((repo, files.iter().map(|file| (file.path.clone(), file.deleted)).collect()))
            });
        self.right_panel.artifacts.job = Some(cx.spawn(async move |root, cx| {
            let rows = cx.background_executor().spawn(async move {
                load_artifacts(session.as_deref(), location, remote, git)
            }).await;
            let _ = root.update(cx, |root, cx| {
                let artifacts = &mut root.right_panel.artifacts;
                if artifacts.generation != generation {
                    return;
                }
                artifacts.rows = rows;
                artifacts.rows_generation = generation;
                artifacts.job = None;
                root.notify_right_panel(cx);
            });
        }));
    }

    pub(super) fn current_artifact_rows(&self, generation: u64) -> bool {
        self.panel_tab() == Some(PanelTab::Artifacts)
            && self.right_panel.artifacts.generation == generation
            && self.right_panel.artifacts.source.as_ref() == Some(&self.artifact_query())
    }

    pub(super) fn render_artifacts_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut list = panel_scroll("thread-artifacts");
        if self.terminal_remote() {
            list = list.child(panel_message("つないだ PC のファイルは未対応", theme));
        }
        let artifacts = &self.right_panel.artifacts;
        let generation = artifacts.rows_generation;
        let mut section = None;
        for row in &artifacts.rows {
            if section != Some(row.git) {
                section = Some(row.git);
                let label = if row.git { "作業ツリーの変更" } else { "成果物" };
                list = list.child(panel_heading(label, theme));
            }
            let id = if row.git { "git-artifact" } else { "thread-artifact" };
            let mut item = artifact_row((id, row.index), row.label.clone(), row.detail.clone(), row.glyph, row.path.is_some(), theme)
                .when_some(row.thumb.clone(), |row, path| {
                    let image = crate::transcript::image::ImageTarget::file(&path);
                    row.child(image.attach(
                        div().w_full().h(theme::SP_12 * 2.).flex_shrink_0().overflow_hidden()
                            .child(crate::transcript::image::file_thumbnail(path).size_full()),
                        cx.weak_entity(),
                    ))
                });
            if let Some(path) = row.path.clone() {
                let git = row.git;
                item = item
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if !root.current_artifact_rows(generation) {
                            return;
                        }
                        root.last_error = if git { root.open_diff_file(&path) } else { root.load_file_view(&path) }.err();
                        if !git && root.popout_open() {
                            root.sync_file_preview(cx);
                            root.notify_right_panel(cx);
                        } else {
                            cx.notify();
                        }
                    }));
            }
            list = list.child(item);
        }
        if section.is_none() && !self.terminal_remote() && self.project_git.files.unread()
            && self.project_git.branches.is_some() && self.project_git.reading
        {
            list = list.child(panel_message("確認中…", theme));
        }
        list.into_any_element()
    }
}

fn browser_link(
    id: impl Into<gpui::ElementId>,
    selector: String,
    label: String,
    url: String,
    preview_label: Option<&'static str>,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    let open = url.clone();
    let copy = url.clone();
    let preview_url = url.clone();
    let item = LinkItem::web(url.clone(), url.clone());
    let row = div().id(id)
        .debug_selector(move || selector.clone())
        .w_full().h(theme::CONTROL_H).flex_shrink_0().flex().items_center().gap(theme::SP_1)
        .child(
            single_line(label)
                .flex_1()
                .text_color(rgb(theme.fg[0]))
                .id("browser-link-url")
                .tooltip(crate::theme::tooltip(url)),
        )
        .when_some(preview_label, |row, label| row.child(
            preview_button("browser-preview", label, true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.open_development_preview(&preview_url).err();
                    root.right_panel.artifacts.port_failures = 0;
                    root.notify_right_panel(cx);
                })),
        ))
        .child(
            ui::compact_button("browser-open", "開く", ButtonVariant::Secondary, false, true, theme)
                .tooltip(theme::tooltip("システムブラウザで開く")).on_click(
                cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.open_external_url(open.clone());
                    root.notify_right_panel(cx);
                }),
            ),
        )
        .child(
            toolbar_button("browser-copy", "コピー", "URL をコピー", theme).on_click(
                cx.listener(move |root, _: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    root.fill.note("URL をコピーしました");
                    root.notify_right_panel(cx);
                }),
            ),
        );
    with_link_actions(row, item, false, cx)
}

fn artifact_row(
    id: impl Into<gpui::ElementId>,
    label: String,
    detail: String,
    glyph: Icon,
    enabled: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    ui::menu_row_shell(id, enabled, theme)
        .h_auto().min_h(theme::CONTROL_H).min_w_0()
        .flex_col().items_start()
        .tooltip(theme::tooltip(detail))
        .child(
            div().w_full().h(theme::CONTROL_H).flex_shrink_0().flex().items_center().gap(theme::SP_2)
                .child(ui::icon(glyph, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                .child(single_line(label).flex_1().min_w_0().text_color(rgb(theme.fg[0]))),
        )
}

#[cfg(test)]
mod port_backoff_tests {
    use super::*;

    #[test]
    fn port_poll_interval_backs_off_on_consecutive_errors() {
        assert_eq!(port_poll_interval(0), Duration::from_secs(5));
        assert_eq!(port_poll_interval(1), Duration::from_secs(15));
        assert_eq!(port_poll_interval(2), Duration::from_secs(30));
        assert_eq!(port_poll_interval(3), Duration::from_secs(60));
        assert_eq!(port_poll_interval(u32::MAX), Duration::from_secs(60));
    }
}
