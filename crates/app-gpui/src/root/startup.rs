use super::*;

impl RootView {
    pub fn new() -> Self {
        Self::with_sessions(Vec::new())
    }

    pub fn with_sessions(sessions: Vec<Session>) -> Self {
        let fill = crate::fill::FillState::load();
        Self::with_startup(sessions, fill, Settings::new())
    }

    pub(super) fn with_startup(sessions: Vec<Session>, fill: crate::fill::FillState, settings: Settings) -> Self {
        let mut composer = Composer::new();
        let usage_tab = match fill.prefs.usage_tab {
            hisyocode_core::ui_prefs::UsageTab::Trend => usage_view::Tab::Trend,
            hisyocode_core::ui_prefs::UsageTab::Breakdown => usage_view::Tab::Breakdown,
            hisyocode_core::ui_prefs::UsageTab::Limits => usage_view::Tab::Limits,
        };
        if fill.prefs.prefer_steer {
            composer.send_mode = "steer".into();
        }
        Self {
            conversations: Default::default(),
            session_grid: Default::default(),
            per_thread_revision: BTreeMap::new(),
            companion: None,
            provider_switch: Default::default(),
            fork_dialog: None,
            transfer_dialog: None,
            delegate_dialog: None,
            work_splits: work_split_ui::WorkSplits::default(),
            remote_delegations: Vec::new(),
            delegation_watches: BTreeMap::new(),
            delegation_stop_revisions: BTreeMap::new(),
            delegation_cancellations: BTreeMap::new(),
            fork_dialog_thread: None,
            rollback_dialog: None,
            rollback_dialog_thread: None,
            rollback_preview_generation: 0,
            turn_spinner: None,
            live_durations: None,
            title: hisyocode_core::app_name().into(),
            version: hisyocode_core::version().into(),
            list: SessionList::new(sessions),
            live: LivePanel::empty(),
            remotes: Vec::new(),
            remote_selected: None,
            hermes: hermes::HermesPanel::new(),
            plugins: plugins_ui::PluginsPanel::new(),
            remote_jobs: VecDeque::new(),
            remote_send_queues: BTreeMap::new(),
            remote_sending: BTreeSet::new(),
            send_job_context: None,
            archived_worktrees: BTreeMap::new(),
            archived_worktree_previews: BTreeMap::new(),
            worktree_checks: mpsc::channel(),
            deferred_worktree_archives: BTreeMap::new(),
            pending_archive_checks: VecDeque::new(),
            local_jobs: Vec::new(),
            manual_jobs: VecDeque::new(),
            manual_job_busy: false,
            selection_revision: 0,
            thread_drafts: Default::default(),
            pending_action_project: None,
            pending_merge_project: None,
            pending_child_worktree: None,
            sending_threads: BTreeMap::new(),
            queued_local_sends: BTreeMap::new(),
            recent_sent_prompts: BTreeMap::new(),
            pending_prompts: BTreeMap::new(),
            next_pending_prompt: 0,
            reveal_pending_prompt: None,
            failed_send_drafts: BTreeMap::new(),
            approval_answers: BTreeMap::new(),
            input_answers: BTreeMap::new(),
            input_choices: BTreeMap::new(),
            secret_question: None,
            remote_busy: false,
            composer,
            composer_menu: None,
            picker: Picker::default(),
            folder_anchor: Default::default(),
            turn_options: BTreeMap::new(),
            launched_efforts: BTreeMap::new(),
            fresh_starting: false,
            fresh_reservations: BTreeMap::new(),
            fresh_launches: BTreeMap::new(),
            models: ModelCatalog::default(),
            thread_actions_open: false,
            guest: guest_ui::GuestUi::default(),
            thread_info_open: false,
            thread_info_items_open: false,
            thread_info_card_wide: false,
            thread_info_animation_started: None,
            thread_info_animation_revision: 0,
            context_gauge_hovered: false,
            thread_submenu: None,
            sidebar_context: None,
            unread: unread::Unread::default(),
            context_menu: None,
            palette: Palette::new(),
            palette_scroll: gpui::ScrollHandle::new(),
            slash_scroll: gpui::ScrollHandle::new(),
            slash_highlight: 0,
            slash_draft: String::new(),
            mention_index: None,
            hash_mention_dismissed: None,
            palette_shortcuts: BTreeMap::new(),
            sidebar: Sidebar::empty(),
            app_update: app_update::AppUpdate::default(),
            workspaces: Default::default(),
            selected_repos: Default::default(),
            recent_folders: Default::default(),
            workspace_editor: None,
            project_editor: None,
            project_memory: None,
            project_assignments: None,
            project_board: None,
            project_thread_picker: None,
            project_board_starts: BTreeSet::new(),
            project_memory_revision: 0,
            agent_projects: Default::default(),
            agent_projects_revision: 0,
            session_groups: Default::default(),
            session_group_editor: None,
            session_group_picker: None,
            workspace_error: None,
            open_children: BTreeMap::new(),
            focus: Focus::Composer,
            marked: Vec::new(),
            last_error: None,
            last_worktree_setup_failure: None,
            thread_errors: BTreeMap::new(),
            expanded_error: None,
            login_terminals: BTreeMap::new(),
            pending_login: None,
            terminal_workers: TerminalWorkers::default(),
            active_login_terminal: None,
            project_terminals: ProjectTerminals::default(),
            project_files: ProjectFiles::default(),
            right_panel: RightPanel::default(),
            github: github_panel::GithubPanel::default(),
            discovered_slash: None,
            term_base: None,
            terminal_history: None,
            new_thread: FreshThread::default(),
            plan: plan_panel::PlanPanel::default(),
            settings,
            thread_accounts: BTreeMap::new(),
            limit_fallback: BTreeMap::new(),
            limit_fallback_busy: false,
            voice: voice::VoiceState::default(),
            voice_conversation: voice_conversation_ui::VoiceConversation::default(),
            usage_page: usage_view::UsagePage::with_tab(usage_tab),
            resources: Default::default(),
            ops: Default::default(),
            fanout_models: String::new(),
            fanout_ui: fanout_ui::FanoutUi::default(),
            child_controls: child_controls_ui::ChildControlsUi::default(),
            export_dest: None,
            last_export: None,
            last_thread_export: None,
            desktop_services: false,
            provisional_owned: BTreeMap::new(),
            detail_scroll: gpui::ScrollHandle::new(),
            detail_row_tops: Vec::new(),
            detail_list: gpui::ListState::new(0, gpui::ListAlignment::Bottom, TRANSCRIPT_OVERDRAW),
            detail_list_widths: None,
            detail_rows: Default::default(),
            presented_transcript: None,
            transcript_entrances: BTreeMap::new(),
            transcript_switch: None,
            detail_row_stamps: Vec::new(),
            detail_list_key: None,
            detail_list_drawn: None,
            window_regions: None,
            region_notify_mask: None,
            sidebar_inputs: None,
            sidebar_layout_cache: None,
            sidebar_order_saving: false,
            sidebar_request: None,
            sidebar_task: None,
            turn_progress_cache: Default::default(),
            fill_panel_cache: Default::default(),
            detail_list_hit: None,
            sidebar_scroll: gpui::ScrollHandle::new(),
            keyboard_navigation: false,
            list_stop_focused: false,
            sidebar_filter: SidebarFilter::default(),
            sidebar_menu: None,
            thread_rename: None,
            thread_history: Vec::new(),
            history_pos: 0,
            history_navigating: false,
            sidebar_folds: Default::default(),
            sidebar_rows_seen: Default::default(),
            sidebar_drag: None,
            reveal_sidebar_selection: std::cell::Cell::new(false),
            reveal_sidebar_archive: std::cell::Cell::new(false),
            detail_follow: DetailFollow::default(),
            follow_work_log: false,
            refresh: RefreshState::default(),
            focus_handle: None,
            text_input: TextInput::default(),
            side: SideSession::default(),
            find: FindBar::default(),
            list_mode: ListMode::Status,
            message_jump: None,
            conversation_preview: None,
            conversation_preview_version: 0,
            conversation_preview_images_to_drop: Vec::new(),
            markdown_cache: Default::default(),
            queue: QueueStore::default(),
            started_at_ms: hisyocode_core::sys::now_ms(),
            auto_resume_finished: BTreeSet::new(),
            auto_resume_queue_head: BTreeMap::new(),
            external_resume_queue_head: BTreeMap::new(),
            queue_selected: None,
            queue_editing: None,
            queue_collapsed: BTreeSet::new(),
            queue_send_now_item: BTreeMap::new(),
            queue_explicit_front: BTreeSet::new(),
            queue_interrupt_item: BTreeMap::new(),
            last_copied: None,
            state_writer: None,
            thread_controls: BTreeMap::new(),
            providers: hisyocode_core::project::project_providers::ProjectProviders::default(),
            providers_dir: None,
            git_status: None,
            project_git: project_git::ProjectGit::default(),
            git_status_cwd: None,
            git_status_at: 0,
            pending_open: None,
            pending_open_frames: 0,
            pending_deep_link: None,
            file_tabs: BTreeMap::new(),
            file_drafts: FileDrafts::default(),
            file_preview_image: None,
            preview_loading: Default::default(),
            lightbox: None,
            annotation: None,
            attachment_jobs: Default::default(),
            window_picker: None,
            app_control: app_control_ui::AppControlUi::default(),
            last_action: None,
            running_actions: BTreeMap::new(),
            last_pr: None,
            pr_watches: BTreeMap::new(),
            deferred_pr_actions: BTreeSet::new(),
            finish_archive: Default::default(),
            pr_watch_generation: 0,
            last_review_threads: Vec::new(),
            last_review_threads_cwd: None,
            repo_message: None,
            last_issues: None,
            last_probes: None,
            last_schedule: None,
            schedule_ui: schedule_ui::ScheduleUi::default(),
            provider_config: None,
            provider_config_generation: 0,
            automation_ui: automation_ui::AutomationUi::default(),
            last_prune: None,
            last_service: None,
            suggestions: Vec::new(),
            expanded_tools: BTreeSet::new(),
            work_logs: BTreeMap::new(),
            expanded_reasoning: BTreeSet::new(),
            tool_expansion_thread: None,
            pending_confirm: None,
            pending_storage_plan: None,
            storage_freed: None,
            auto_compacted: BTreeSet::new(),
            last_rollback: None,
            last_compact: None,
            fill,
        }
    }
}

pub fn open_urls(cx: &mut App, urls: &mut Vec<String>) {
    if urls.is_empty() {
        return;
    }
    let Some(handle) = cx.active_window().into_iter().chain(cx.windows())
        .find_map(|window| window.downcast::<TurnSpinnerWindow>()) else { return };
    let _ = handle.update(cx, |shell, window, cx| {
        cx.activate(true);
        window.activate_window();
        shell.root.update(cx, |root, cx| {
            for raw in urls.drain(..) {
                let error = root.open_deep_link(&raw).err();
                root.report_deep_link_error(error);
            }
            cx.notify();
        });
    });
}

pub fn open(cx: &mut App, cwd: Option<String>, urls: Rc<RefCell<Vec<String>>>) {
    #[cfg(feature = "bench")]
    bench::start_sampling(cx);
    hisyocode_core::dlog::start_background_writer();
    let monitor = ui_diagnostics::Monitor::start();
    let started = std::time::Instant::now();
    let started_at = hisyocode_core::sys::now_ms();
    let load = cx.background_executor().spawn(async move {
        let _span = hisyocode_core::dlog::slow("startup.settings");
        use hisyocode_core::{hermes::Config, project::project_meta, project::project_providers::ProjectProviders, settings::sidebar_plugins};
        use hisyocode_core::project::workspaces::{RecentFolders, Workspaces};
        let home = hisyocode_core::sys::home_dir();
        if let Err(error) = hisyocode_core::automation::background_keys::migrate(&home) {
            hisyocode_core::dlog::err("background_keys.migrate", &error);
        }
        let background_view = links::load_background_view(&home).and_then(|id| {
            let meta = hisyocode_core::event_replay::load_meta(&home, &id)?;
            Some(ThreadKey::for_runtime(&meta.agent, &id))
        });
        let pairing_file = crate::settings::default_pairing_file();
        let (theme, lan_ips, connection) = Settings::startup_preferences(&pairing_file);
        StartupData {
            fill: crate::fill::FillState::load(), pairing_file, theme, lan_ips, connection,
            remotes: links::remotes(), background_view,
            sidebar: Sidebar::load_from(home.clone()),
            project_terminals: ProjectTerminals::load(&home), workspaces: Workspaces::load(&home),
            agent_projects: projects::Projects::load(&home),
            session_groups: hisyocode_core::project::session_groups::SessionGroups::load(&home),
            remote_delegations: delegate::remote_delegations(&home).map(|links| {
                let native_ids = child_controls_ui::saved_delegation_native_ids(&home, &links);
                (links, native_ids)
            }),
            recent_folders: RecentFolders::load(&home), hermes: Config::load(&home),
            plugins: sidebar_plugins::load_descriptors(&home, plugin_host::builtins()), plugin_config: sidebar_plugins::load_config(&home),
            projects: project_meta::load(&home), queue: QueueStore::load(&home),
            providers: ProjectProviders::load(&home), live: LivePanel::desktop(),
            unread: unread::Unread::new(unread::ThreadReads::load(&home), started_at),
            features: hisyocode_core::secretary::extra::get_in(&home),
            archived_worktrees: worktrees::list_archived_worktrees(&home), home,
        }
    });
    cx.spawn(async move |cx| {
        let startup = load.await;
        let _ = cx.update(|cx| {
            open_window(cx, startup, monitor, started, started_at, cwd);
            let mut pending = std::mem::take(&mut *urls.borrow_mut());
            open_urls(cx, &mut pending);
            if !pending.is_empty() {
                urls.borrow_mut().splice(0..0, pending);
            }
        });
    }).detach();
}

pub(super) struct StartupData {
    pub(super) archived_worktrees: Vec<ArchivedWorktree>,
    pub(super) home: std::path::PathBuf,
    pub(super) fill: crate::fill::FillState,
    pub(super) pairing_file: std::path::PathBuf,
    pub(super) theme: (crate::settings::ThemeMode, ThemePreset),
    pub(super) lan_ips: Vec<String>,
    pub(super) connection: crate::settings::ConnectionPreferences,
    pub(super) remotes: Result<Vec<Remote>, String>,
    pub(super) background_view: Option<ThreadKey>,
    pub(super) sidebar: Sidebar,
    pub(super) project_terminals: ProjectTerminals,
    pub(super) workspaces: Result<hisyocode_core::project::workspaces::Workspaces, String>,
    pub(super) agent_projects: Result<projects::Projects, String>,
    pub(super) session_groups: Result<hisyocode_core::project::session_groups::SessionGroups, String>,
    pub(super) remote_delegations: Result<(Vec<delegate::RemoteDelegation>, BTreeMap<String, String>), String>,
    pub(super) recent_folders: Result<hisyocode_core::project::workspaces::RecentFolders, String>,
    pub(super) hermes: hisyocode_core::hermes::Config,
    pub(super) plugins: Vec<hisyocode_core::settings::sidebar_plugins::PluginDescriptor>,
    pub(super) plugin_config: hisyocode_core::settings::sidebar_plugins::SidebarPluginsConfig,
    pub(super) projects: hisyocode_core::project::project_meta::Store,
    pub(super) queue: Result<QueueStore, &'static str>,
    pub(super) providers: hisyocode_core::project::project_providers::ProjectProviders,
    pub(super) live: LivePanel,
    pub(super) unread: unread::Unread,
    pub(super) features: hisyocode_core::secretary::extra::Features,
}

pub(super) fn open_window(cx: &mut App, startup: StartupData, monitor: Arc<ui_diagnostics::Monitor>, started: Instant, started_at_ms: u64, cwd: Option<String>) {
    let _span = ui_diagnostics::span("startup");
    #[cfg(target_os = "macos")]
    crate::app_menu::apply_language(startup.fill.prefs.language, cx);
    let bounds = Bounds::centered(None, size(px(960.0), px(720.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(720.0), px(480.0))),
        titlebar: Some(TitlebarOptions {
            title: Some(hisyocode_core::app_name().into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    #[cfg(feature = "bench")]
    let options = bench::window_options(options, cx);
    cx.open_window(
        options,
        move |window, cx| {
            cx.set_global(Theme::current());
            hisyocode_core::desktop::notify::set_sound(&startup.fill.prefs.notify_sound);
            cx.set_global(crate::theme::MotionPreference {
                system: false,
                setting: startup.fill.prefs.reduced_motion,
            });
            let root = cx.new(|cx| {
                let mut settings = Settings::from_startup(
                    startup.pairing_file,
                    startup.theme,
                    startup.lan_ips,
                    startup.connection,
                );
                settings.apply_system_theme(window, cx);
                let mut root = RootView::with_startup(Vec::new(), startup.fill, settings);
                root.started_at_ms = started_at_ms;
                root.focus_handle = Some(cx.focus_handle());
                if let Some(handle) = root.focus_handle.as_ref() {
                    handle.focus(window);
                }
                match startup.remotes {
                    Ok(remotes) => root.set_remotes(remotes),
                    Err(error) => root.last_error = Some(error),
                }
                if let Some(key) = startup.background_view {
                    root.pending_deep_link = Some((DeepLink::Thread(key), Instant::now() + Duration::from_secs(30)));
                }
                root.sidebar = startup.sidebar;
                root.sidebar.collapsed = root.fill.sidebar.collapsed;
                root.sidebar.sort = root.fill.sidebar.sort;
                let home = startup.home;
                root.project_terminals = startup.project_terminals;
                root.term_base = Some(home.clone());
                root.reload_archived_worktrees(startup.archived_worktrees);
                root.ops.load_resume(&home);
                root.unread = startup.unread;
                root.unread.focused = window.is_window_active();
                cx.observe_window_appearance(window, |root: &mut RootView, window, cx| {
                    root.settings.apply_system_theme(window, cx);
                    cx.notify();
                })
                .detach();
                cx.observe_window_activation(window, |root: &mut RootView, window, cx| {
                    root.sync_unread_visibility(window);
                    if window.is_window_active() {
                        root.ops.quit_when_idle = false;
                        root.refresh_system_motion(cx);
                        root.refresh_frame(cx);
                    }
                    cx.notify();
                }).detach();
                root.refresh_system_motion(cx);
                root.apply_workspaces(startup.workspaces, startup.recent_folders);
                root.apply_agent_projects(startup.agent_projects);
                root.apply_session_groups(startup.session_groups);
                root.start_hermes(startup.hermes, cx);
                root.apply_plugins(&home, startup.plugins, startup.plugin_config);
                cx.on_app_quit(|root, cx| {
                    root.save_desktop_view();
                    if let Some(controller) = root.app_control.controller.take() {
                        controller.shutdown();
                    }
                    let drafts = root.flush_conversation_drafts(cx);
                    root.settings.shutdown_serve();
                    let webview = root.plugins.webview.borrow_mut().shutdown(cx);
                    let lsp_pool = root.right_panel.lsp.backend.pool_if_running().cloned();
                    let state = root.state_writer.take();
                    let sidebar = root.sidebar.take_writer();
                    let mut speech = std::mem::take(&mut root.fill.screen_reader);
                    let saves = cx.background_executor().spawn(async move {
                        drop(drafts);
                        drop(state);
                        drop(sidebar);
                        hisyocode_core::dlog::flush();
                        speech.stop();
                    });
                    async move {
                        if let Some(pool) = lsp_pool {
                            pool.stop_all().await;
                        }
                        webview.await;
                        saves.await;
                    }
                })
                .detach();
                root.refresh.frame.projects = startup.projects;
                root.refresh.frame.features = startup.features;
                root.start_loaded_state_writer(home.clone(), startup.queue);
                root.start_draft_store(&home);
                root.start_file_draft_store(&home, cx);
                root.start_fanout_store(&home);
                match startup.remote_delegations {
                    Ok((links, native_ids)) => root.load_delegation_links(links, native_ids),
                    Err(error) => hisyocode_core::dlog::err("delegate.links.load", &error),
                }
                root.providers = startup.providers;
                root.providers_dir = Some(home.clone());
                root.settings.restore_page(&root.fill.prefs.settings_page);
                Theme::set_light(root.settings.light);
                Theme::set_preset(root.settings.theme_preset);
                cx.set_global(Theme::current());
                root.pending_open = cwd.map(std::path::PathBuf::from).or_else(|| {
                    let value = std::env::var_os("HISYOCODE_OPEN_CWD").map(std::path::PathBuf::from);
                    unsafe { std::env::remove_var("HISYOCODE_OPEN_CWD") };
                    value
                });
                root.sidebar.start_background_saves();
                root.start_browser_automation(&home);
                root.start_desktop_services(startup.live, cx);
                root.app_control.controller = Some(hisyocode_core::desktop::app_control::register_desktop(&home));
                if let Some(supervisor) = root.live.supervisor_handle() {
                    root.settings.restore_connection(supervisor.handle());
                    root.start_resource_sampler(supervisor, cx);
                }
                root.start_owned_list(home.clone(), started);
                root.start_native_plugins(&home, cx);
                model_catalog::request_refresh(false);
                root.models = model_catalog::snapshot(None).unwrap_or_default();
                start_refresh_tick(window, cx);
                start_terminal_tick(&mut root, window, monitor, cx);
                root
            });
            let shell = cx.new(|cx| TurnSpinnerWindow::new(root, cx));
            #[cfg(feature = "bench")]
            bench::attach(&shell, window, cx);
            shell
        },
    )
    .unwrap();
}

pub(super) fn observe_main_window_close(window: &mut Window, cx: &mut Context<RootView>) {
    let closing = cx.weak_entity();
    window.on_window_should_close(cx, move |window, cx| {
        let hold = closing.update(cx, |root, cx| {
            root.flush_file_drafts();
            let hold = root.hold_for_work();
            if !hold {
                if let Some(controller) = root.app_control.controller.take() {
                    controller.shutdown();
                }
                root.sync_file_preview_image(false, window, cx);
            }
            hold
        }).unwrap_or(false);
        if hold {
            window.minimize_window();
        }
        !hold
    });
}

/// App の借用中は更新できないだけなので、次の回でやり直す。
fn tick_app_busy(error: &gpui::private::anyhow::Error, tick: &str) -> bool {
    if error.downcast_ref::<std::cell::BorrowMutError>().is_some() {
        hisyocode_core::dlog::err("ui.tick.busy", &format!("{tick}: {error}"));
        true
    } else {
        false
    }
}

/// バックグラウンドの更新結果を受け取る。
pub(super) fn start_refresh_tick(window: &mut Window, cx: &mut Context<RootView>) {
    let started = cx.background_executor().now();
    let handle = window.window_handle();
    observe_main_window_close(window, cx);
    cx.spawn_in(window, async move |this, cx| {
        let mut ticks: u64 = 0;
        loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(REFRESH_TICK_MS))
                .await;
            ticks = ticks.wrapping_add(1);
            if let Err(error) = this.update_in(cx, |root, window, cx| {
                let _span = ui_diagnostics::span("refresh.tick");
                if !root.desktop_services {
                    return;
                }
                root.flush_file_drafts();
                root.refresh_app_control_ui(cx);
                {
                    let _span = ui_diagnostics::span("refresh.tick.ops");
                    root.refresh_resources(cx);
                    root.sync_keep_awake();
                    root.drive_ops(cx);
                    root.open_unread_notification(handle, cx);
                    let models = {
                        let _span = ui_diagnostics::span("model_catalog.snapshot");
                        model_catalog::snapshot(Some(root.models.revision))
                    };
                    if let Some(models) = models {
                        root.models = models;
                        cx.notify();
                    }
                    root.drive_app_update(cx);
                }
                let previous_minute = root.sidebar.now_ms / 60_000;
                let toast_was_visible = root.sidebar.visible_toast().is_some();
                root.sidebar.sync_clock();
                if toast_was_visible && root.sidebar.visible_toast().is_none() {
                    cx.notify();
                }
                if root.sidebar.now_ms / 60_000 != previous_minute
                    && (root.unread.focused && (root.usage_page.showing_limits()
                        || root.thread_limits_can_appear() && root.thread_header_data().limits.is_some())
                        || root.transcript_session().is_some_and(|session| {
                            root.auto_resume_banner(&ThreadKey::of(session), session).is_some()
                        }))
                {
                    cx.notify();
                }
                {
                    let _span = ui_diagnostics::span("refresh.tick.owned");
                    root.poll_owned_list(cx);
                }
                root.sync_side_owner();
                {
                    let _span = ui_diagnostics::span("refresh.tick.sidebar");
                    if root.sidebar.absorb_disk() {
                        root.palette.invalidate_search();
                        cx.notify();
                    }
                }
                {
                    let _span = ui_diagnostics::span("refresh.tick.side_session");
                    if root.drive_side_session() {
                        cx.notify();
                    }
                }
                {
                    let _span = ui_diagnostics::span("refresh.tick.thread_titles");
                    root.drive_thread_titles(cx);
                }
                {
                    let _span = ui_diagnostics::span("refresh.tick.reconnect");
                    root.drive_selected_reconnect(cx);
                }
                {
                    let _span = ui_diagnostics::span("refresh.tick.detail");
                    root.refresh_detail(cx);
                }
                root.sync_provider_switch(Some(cx));
                root.drive_fanout(cx);
                if root.finish_thread_controls() {
                    cx.notify();
                }
                let active = {
                    let _span = ui_diagnostics::span("refresh.tick.limits");
                    root.drive_limit_fallback();
                    if root.poll_voice() | root.poll_voice_conversation() {
                        cx.notify();
                    }
                    let active = root.unread.focused;
                    root.refresh_limits(active, cx);
                    active
                };
                root.poll_schedule_jobs(cx);
                root.poll_automation(cx);
                {
                    let _span = ui_diagnostics::span("refresh.tick.live");
                    root.flush_queue_background(cx);
                    if root.finish_archive.has_waiting() {
                        root.recheck_finish_archive(cx);
                    }
                    if root.poll_child_prompt_jobs() | root.flush_remote_child_queue()
                        | root.drive_delegation_watches() | root.drive_pending_remote_stops()
                        | root.drive_work_splits_background(cx)
                    {
                        cx.notify();
                    }
                    if ticks % 2 == 0 || root.live.threads.iter().any(|thread| !thread.status.is_exited()) {
                        root.refresh_live(cx);
                    }
                }
                {
                    let _span = ui_diagnostics::span("refresh.tick.remotes");
                    root.drive_remotes(started, cx);
                    root.drive_github_stacks(cx);
                    root.prune_approval_answers();
                    root.drop_closed_secret_input();
                    root.drive_hermes(cx);
                    root.resolve_pending_deep_link(cx);
                    if root.sync_webview_nav_updates() | root.sync_web_unread(cx) | root.sync_development_preview() {
                        cx.notify();
                    }
                }
                if root.sync_browser_automation() {
                    cx.notify();
                }
                crate::webview::WebViewHost::schedule(&root.plugins.webview, cx.weak_entity(), window, cx);
                if !cfg!(test) && root.settings.lan {
                    crate::settings::poll_listen_ips(root, cx);
                    if root.settings.is_running() {
                        crate::settings::mcp_settings::poll_tailnet(root, cx);
                    }
                }
                if root.settings.is_running() {
                    root.settings.mcp.pending = root.settings.mcp.auth.pending(std::time::SystemTime::now()).into_iter().next();
                }
                let actions = root.running_actions.len();
                root.running_actions.retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
                if root.running_actions.len() != actions && root.panel_tab() == Some(PanelTab::Browser) {
                    root.notify_right_panel(cx);
                }
                if active {
                    if ticks % 2 == 0 {
                        root.refresh_usage(cx);
                    }
                    root.refresh_remote_usage(cx);
                    if !root.settings.open && !root.usage_page.open {
                        let _span = ui_diagnostics::span("refresh.tick.git");
                        if !root.new_thread.open {
                            root.refresh_git_background(cx);
                        }
                        root.sync_project_git(cx);
                        root.sync_browser_ports(cx);
                        root.sync_agy_subagents(cx);
                        root.sync_agy_swarm(cx);
                        root.sync_shell_subagents(cx);
                    }
                    root.sync_lsp_panel(cx);
                    let _span = ui_diagnostics::span("refresh.tick.github");
                    root.sync_github(cx);
                }
                if ticks == 1 || ticks % 10 == 0 {
                    use hisyocode_server::phone::phone_sidebar::{DesktopSettings, ProviderSettingStatus, UsageSettingStatus};
                    let providers = root.settings.provider_status.iter().filter_map(|(_, _, status)| status.as_ref()).map(|status| ProviderSettingStatus {
                        provider: status.provider.clone(), location: status.location.clone(),
                        installed: status.installed, version: status.version.clone(), auth: status.auth,
                    }).collect();
                    let mut running_servers = BTreeMap::new();
                    for (project, _) in root.running_actions.keys() {
                        if let Some(project) = project {
                            *running_servers.entry(project.clone()).or_insert(0usize) += 1;
                        }
                    }
                    let usage = root.saved_usage_summary().map(|summary| UsageSettingStatus {
                        tokens: summary.total.token_count(), cost_usd: summary.total.cost,
                        estimated: summary.total.estimated,
                    });
                    let custom_themes = crate::custom_theme::all().into_iter()
                        .map(|preset| preset.label().to_owned()).collect();
                    root.settings.phone_sidebar.publish_settings(DesktopSettings {
                        providers, resources: root.mcp_resource_status(), usage, custom_themes, running_servers,
                    });
                }
                if ticks % 10 == 0 {
                    root.refresh_schedule_background(cx);
                }
                {
                    let _span = ui_diagnostics::span("refresh.tick.github");
                    root.refresh_pr_watches(ticks, cx);
                    root.refresh_frame_periodically(active, cx);
                }
                root.sync_window_title(window);
            }) {
                if tick_app_busy(&error, "refresh") {
                    continue;
                }
                break;
            }
        }
    }).detach();
}

pub(super) fn start_terminal_wakeup(root: &mut RootView, cx: &mut Context<RootView>) {
    let wakeup = root.terminal_workers.enable_wakeup();
    cx.spawn(async move |this, cx| {
        while wakeup.wait().await {
            if this.update(cx, |root, cx| {
                if root.apply_terminal_updates(cx) {
                    cx.notify();
                }
            }).is_err() {
                break;
            }
        }
    }).detach();
}

pub(super) fn start_agent_job_wakeup(root: &mut RootView, cx: &mut Context<RootView>) {
    let wakeup = Arc::new(terminal_worker::Wakeup::default());
    root.refresh.agent_job_wakeup = Some(refresh::AgentJobWakeup::new(wakeup.clone()));
    // The first send can return before the supervisor has applied TurnStarted.
    let (notify_turn, turns) = mpsc::channel();
    let subscription = root.live.supervisor_handle().map(|supervisor| {
        let wake = wakeup.clone();
        let gap = notify_turn.clone();
        let gap_wake = wakeup.clone();
        let id = supervisor.subscribe_with_gap(Arc::new(move |event| {
            use hisyocode_core::agent::{AgentEvent, TurnOutcome};
            let completed = match event.event {
                AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. } => true,
                AgentEvent::TurnStarted { .. } | AgentEvent::Error { fatal: true, .. }
                | AgentEvent::Exited { .. } => false,
                _ => return,
            };
            let _ = notify_turn.send(Some((event.thread_id.clone(), completed)));
            wake.signal(false);
        }), Arc::new(move |_| {
            let _ = gap.send(None);
            gap_wake.signal(false);
        }));
        (supervisor, id)
    });
    cx.spawn(async move |this, cx| {
        while wakeup.wait().await {
            if this.update(cx, |root, cx| {
                let mut turn_changed = false;
                for event in turns.try_iter() {
                    turn_changed |= root.observe_codex_turn(event);
                }
                let jobs = root.poll_agent_jobs();
                root.poll_state_save(cx);
                if jobs {
                    root.refresh_live(cx);
                }
                if jobs || turn_changed {
                    cx.notify();
                }
            }).is_err() {
                break;
            }
        }
        if let Some((supervisor, id)) = subscription {
            supervisor.unsubscribe(id);
        }
    }).detach();
}

pub(super) fn start_terminal_tick(root: &mut RootView, window: &mut Window, monitor: std::sync::Arc<ui_diagnostics::Monitor>, cx: &mut Context<RootView>) {
    start_terminal_wakeup(root, cx);
    start_agent_job_wakeup(root, cx);
    cx.spawn_in(window, async move |this, cx| {
        let _monitor = monitor;
        let mut interval = Duration::from_millis(40);
        loop {
            cx.background_executor().timer(interval).await;
            let next = match this.update(cx, |root, cx| {
                ui_diagnostics::beat();
                let _span = ui_diagnostics::span("terminal.tick");
                if root.initial_list_pending() {
                    root.poll_owned_list(cx);
                }
                root.drive_manual_jobs(cx);
                root.sync_phone_settings(cx);
                root.drive_local_jobs(cx);
                if root.pending_confirm.is_none() && !root.pending_archive_checks.is_empty() {
                    if let Err(error) = root.show_next_archive_check() {
                        root.last_error = Some(error);
                    }
                    cx.notify();
                }
                if let Some((archived, finished)) = root.sidebar.poll_auto_placement() {
                    root.finish_auto_archive(&archived);
                    root.finish_reply_archives(&finished);
                    cx.notify();
                }
                if root.poll_agent_jobs() {
                    root.refresh_live(cx);
                    cx.notify();
                }
                root.drive_worktree_checks();
                root.poll_state_save(cx);
                root.poll_guest_replies(Instant::now(), cx);
                if root.settings.poll_server() {
                    cx.notify();
                }
                if root.settings.poll_phone(Instant::now()) | root.unread.phone_changed() | root.apply_phone_sidebar_edits() {
                    cx.notify();
                }
                root.request_terminal_frames();
                root.poll_project_git();
                if root.poll_project_files() {
                    root.notify_right_panel(cx);
                }
                let terminal_visible = !root.settings.open && !root.usage_page.open && root.project_terminal_open();
                if root.unread.focused && terminal_visible {
                    Duration::from_millis(40)
                } else {
                    Duration::from_millis(200)
                }
            }) {
                Ok(next) => next,
                Err(error) if tick_app_busy(&error, "terminal") => continue,
                Err(_) => break,
            };
            interval = next;
        }
    }).detach();
}
