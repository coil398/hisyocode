use super::*;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};

use hisyocode_core::desktop::announce::TurnNotice;
use hisyocode_core::event_replay::{ArchivedHooks, History, TurnStub};
use hisyocode_core::{git::diff_comments, secretary::extra, project::project_meta, settings::settings_layers, session::titles};
use hisyocode_core::usage::usage_history::{ThreadBreakdown, ThreadUsage};

mod background;
mod owned_history;
mod owned_watch;
mod send_jobs;
mod state_writer;

use background::{ScheduleJob, TitleJob};
#[cfg(test)]
use background::deliver_pr_events;
pub(super) use background::{WatchedPull, git_status};
use owned_history::WindowedHistory;
use owned_watch::{release_replay, OWNED_HISTORY_CACHE, OwnedHistories, OwnedUpdate, OwnedWatcher};

fn warm_usage_projection(
    histories: &Arc<Mutex<OwnedHistories>>,
    home: &Path,
    id: &str,
) -> Option<(Session, ThreadUsage)> {
    let replay = histories.lock().unwrap().entries.get(id)?.replay.clone();
    let mut replay_guard = replay.lock().unwrap();
    let result = if replay_guard.history.as_ref().is_some_and(History::is_loaded) {
        replay_guard.refresh(home, id).ok()
            .filter(|history| history.is_complete())
            .map(|history| (history.summary_raw().0, history.thread_usage()))
    } else {
        None
    };
    release_replay(histories, id, replay_guard);
    result
}
#[cfg(test)]
use owned_watch::{owned_load_logged, HistoryStamp, OwnedReplay, OwnedResults, PendingOwnedReplay};
pub(super) use send_jobs::{PendingQueueSend, ThreadJob};
#[cfg(test)]
pub(super) use send_jobs::wait_agent_jobs;
pub(super) use state_writer::StateWriter;

static DETAIL_USAGE_TASK: std::sync::LazyLock<gpui::TaskLabel> = std::sync::LazyLock::new(gpui::TaskLabel::new);

#[derive(PartialEq)]
struct ThreadUsageDisplay {
    key: ThreadKey,
    breakdown: Option<Arc<ThreadBreakdown>>,
    compact_threshold: Option<u64>,
}

#[derive(Default)]
pub(super) struct RefreshState {
    pub(super) owned_previews: BTreeMap<ThreadKey, Session>,
    owned_watcher: Option<OwnedWatcher>,
    owned_start: Option<ThreadJob<Result<OwnedWatcher, SessionList>>>,
    first_list_paint: Option<std::time::Instant>,
    pub revision: u64,
    pub(super) reconnecting: BTreeMap<ThreadKey, ThreadJob<ResumeAttempt>>,
    pub(super) waiting_for_wsl: BTreeMap<ThreadKey, String>,
    wsl_checks: BTreeMap<String, ThreadJob<bool>>,
    pub(super) last_connection_selection: Option<ThreadKey>,
    pub(super) home: Option<PathBuf>,
    pub(super) detail_busy: bool,
    pub(super) detail: Option<(ThreadKey, u64)>,
    pub(super) recent_message_preview: Option<(ThreadKey, Option<session_list::RecentMessagePreview>)>,
    detail_source_revision: u64,
    detail_failed: Option<(ThreadKey, u64)>,
    usage_busy: bool,
    usage_loaded: Option<(ThreadKey, u64)>,
    usage_has_rates: bool,
    replay_usage: Option<(ThreadKey, u64, Arc<ThreadUsage>)>,
    history: Option<Arc<WindowedHistory>>,
    recent_details: Vec<Arc<WindowedHistory>>,
    /// Hook items outside the retained turns, kept only while a panel lists them.
    hooks: Option<(ThreadKey, ArchivedHooks)>,
    window: Range<usize>,
    /// The window currently shown; the next load keeps it resident so a reversed scroll finds it loaded.
    retain: Range<usize>,
    window_follows_tail: bool,
    history_selected: bool,
    history_selection_revision: u64,
    palette_history: Option<(u64, u64, u64)>,
    prices: Arc<Mutex<crate::usage_pricing::PriceMemo>>,
    remote_prices: Arc<Mutex<crate::usage_pricing::PriceMemo>>,
    remote_price_busy: bool,
    pub remote_usage: Option<(ThreadKey, Arc<ThreadBreakdown>)>,
    usage_display: Option<ThreadUsageDisplay>,
    agy_usage_checked: Option<std::time::Instant>,
    thresholds: Arc<Mutex<Thresholds>>,
    frame_busy: bool,
    picker_prefs_loading: bool,
    frame_started: Option<Instant>,
    pub frame: FrameData,
    project_revision: u64,
    live_busy: bool,
    title_job: Option<TitleJob>,
    title_requests: BTreeSet<ThreadKey>,
    pub(super) initial_provider_unchecked: BTreeSet<ThreadKey>,
    pub(super) initial_provider_pending: BTreeSet<ThreadKey>,
    pub(super) initial_provider_job: Option<ThreadJob<Vec<(ThreadKey, Session)>>>,
    title_retry: BTreeMap<(String, Option<String>), Instant>,
    branch_checked: BTreeSet<ThreadKey>,
    branch_renaming: bool,
    pub(super) live_select: Option<ThreadId>,
    schedule_loading: bool,
    schedule_running: Vec<ScheduleJob>,
    pub(super) git_busy: bool,
    pub(super) queue_sending: BTreeMap<ThreadKey, PendingQueueSend>,
    pub(super) awaiting_codex_turns: BTreeSet<ThreadKey>,
    queue_flush_skips: BTreeMap<ThreadKey, (String, &'static str)>,
    pub(super) agent_job_wakeup: Option<AgentJobWakeup>,
}

pub(super) struct AgentJobWakeup(Arc<super::terminal_worker::Wakeup>);

impl AgentJobWakeup {
    pub(super) fn new(wakeup: Arc<super::terminal_worker::Wakeup>) -> Self {
        Self(wakeup)
    }

    pub(super) fn handle(&self) -> Arc<super::terminal_worker::Wakeup> {
        self.0.clone()
    }
}

impl Drop for AgentJobWakeup {
    fn drop(&mut self) {
        self.0.signal(true);
    }
}

impl RefreshState {
    pub(super) fn usage_reader(&self) -> impl Fn(&Path, &str) -> Option<(Session, ThreadUsage)> + 'static {
        let histories = self.owned_watcher.as_ref().map(|watcher| watcher.histories.clone());
        move |home, id| histories.as_ref().and_then(|histories| warm_usage_projection(histories, home, id))
    }

    pub(super) fn agent_job_wakeup(&self) -> Option<Arc<super::terminal_worker::Wakeup>> {
        self.agent_job_wakeup.as_ref().map(AgentJobWakeup::handle)
    }
}

type Thresholds = BTreeMap<(Option<PathBuf>, String), Option<u64>>;

fn acp_lost_turn(session: &Session) -> bool {
    session.turns.last().is_some_and(|turn| {
        (turn.status == TurnStatus::Interrupted && turn.completed_at.is_none())
            || matches!(turn.status, TurnStatus::Failed(_)) && turn.items.iter().any(|item| {
                matches!(item, TurnItem::Error { message, .. } if message == "timeout")
            })
    })
}

#[derive(Default, PartialEq)]
pub(crate) struct FrameData {
    pub features: extra::Features,
    pub resolved: Option<settings_layers::Resolved>,
    title_enabled: BTreeMap<Option<PathBuf>, bool>,
    pub projects: project_meta::Store,
    pub comment_cwd: Option<PathBuf>,
    pub comments: Vec<diff_comments::DiffComment>,
    pub repo_roots: Option<(PathBuf, Vec<PathBuf>)>,
    pub key_bindings: keys::UserKeys,
    pub settings: crate::settings::PanelData,
    pub model_prefs: Option<(u64, Arc<ModelPrefs>)>,
    pub default_permission: Option<hisyocode_core::session::PermissionMode>,
    pub defaults: hisyocode_core::providers::defaults::Defaults,
    pub accounts: BTreeMap<String, Vec<String>>,
    phone_settings_revision: u64,
    shared_settings: Option<SharedSettings>,
}

#[derive(PartialEq)]
struct SharedSettings {
    prefs: hisyocode_core::ui_prefs::UiPrefs,
    plugins: hisyocode_core::settings::sidebar_plugins::SidebarPluginsConfig,
    hermes: hisyocode_core::hermes::Config,
    providers: hisyocode_core::project::project_providers::ProjectProviders,
}

impl RootView {

    fn settings_request(&self) -> Option<crate::settings::PanelRequest> {
        if !self.settings.open {
            return None;
        }
        let page = self.settings.page();
        Some(crate::settings::PanelRequest {
            generation: self.settings.data_generation,
            page,
            cwd: self.settings_project_path(),
            repo_config_cwd: (page == crate::settings::Page::Project).then(|| self.project_repo_config_path()).flatten(),
            action_project: (page == crate::settings::Page::Project).then(|| self.action_project().ok()).flatten(),
            share_url: (page == crate::settings::Page::Connection)
                .then(|| self.settings.phone_url()).flatten(),
            data_revision: if page == crate::settings::Page::Data {
                (0, self.usage_page.data_revision, self.models.revision)
            } else if page == crate::settings::Page::Connection {
                let (phones, pcs) = self.settings.connection_revision();
                (phones, pcs, 0)
            } else {
                (0, 0, 0)
            },
        })
    }

    pub(super) fn sync_settings_data(&mut self, cx: &mut Context<Self>) {
        let panel = self.settings_request();
        let reload_panel = panel.is_some() && self.refresh.frame.settings.request != panel;
        let needs_model_prefs = self.refresh.frame.model_prefs.as_ref().is_none_or(|(generation, _)| {
            *generation != self.settings.data_generation
        });
        if needs_model_prefs && self.composer_menu == Some(ComposerMenu::Model) && !self.refresh.picker_prefs_loading {
            self.refresh.picker_prefs_loading = true;
            let generation = self.settings.data_generation;
            let home = self.refresh.home.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            cx.spawn(async move |this, cx| {
                let prefs = cx.background_executor().spawn(async move {
                    let _span = hisyocode_core::dlog::slow("settings.model_prefs.load");
                    Arc::new(hisyocode_core::providers::model_prefs::load_from(&home))
                }).await;
                let _ = this.update(cx, |root, cx| {
                    root.refresh.picker_prefs_loading = false;
                    if generation == root.settings.data_generation {
                        root.refresh.frame.model_prefs = Some((generation, prefs));
                    }
                    cx.notify();
                });
            }).detach();
        }
        let reload_models = needs_model_prefs && self.project_assignments.is_some();
        if reload_panel || reload_models || self.refresh.frame.default_permission.is_none() && (self.empty_composer() || self.new_thread.open) {
            self.refresh_frame(cx);
        }
    }

    pub(super) fn sync_phone_settings(&mut self, cx: &mut Context<Self>) {
        if self.desktop_services && self.refresh.frame.phone_settings_revision != hisyocode_core::settings_catalog::phone_revision() {
            self.refresh_frame(cx);
        }
    }

    pub(super) fn request_frame_refresh(&mut self) {
        self.refresh.frame_started = None;
    }

    pub(super) fn refresh_frame_periodically(&mut self, active: bool, cx: &mut Context<Self>) {
        let interval = match (active, self.settings.open || self.project_board.is_some()) {
            (true, true) => Duration::from_secs(2),
            (true, false) => Duration::from_secs(30),
            (false, _) => Duration::from_secs(60),
        };
        let now = cx.background_executor().now();
        if self.refresh.frame_started.is_none_or(|started| now - started >= interval)
            || self.refresh.frame.comment_cwd != self.diff_comment_cwd().ok()
            || self.refresh.frame.repo_roots.as_ref().map(|(cwd, _)| cwd) != self.project_repo_config_path().as_ref()
        {
            self.refresh_frame(cx);
        }
    }

    pub(crate) fn refresh_frame(&mut self, cx: &mut Context<Self>) {
        if self.refresh.frame_busy {
            return;
        }
        self.refresh.frame_busy = true;
        self.refresh.frame_started = Some(cx.background_executor().now());
        let home = self
            .refresh
            .home
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let cwd = self.active_cwd();
        let compact_cwd = self.settings_project_path();
        let compact_projects: BTreeSet<_> = self.list.sessions.iter()
            .filter(|session| session.context.is_some())
            .filter_map(|session| {
                let thread = self.live.thread_info(&session.id.0)?;
                (!thread.status.is_exited()).then(|| Self::auto_compact_project(session, thread))
            })
            .collect();
        let title_folders: BTreeSet<_> = self.title_candidates()
            .map(|(session, _)| session.cwd.clone()).collect();
        let comment_cwd = self.diff_comment_cwd().ok();
        let repo_config = self.project_repo_config_path();
        let comment_home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let comments_revision = self.project_git.comments_revision;
        let request = self.settings_request();
        let wants_models = request.is_some() || self.project_assignments.is_some();
        let prefs_generation = self.settings.data_generation;
        let show_accounts = request.as_ref().is_some_and(|request| request.page == crate::settings::Page::Providers);
        let desktop_services = self.desktop_services;
        let usage = request.as_ref().filter(|request| request.page == crate::settings::Page::Data)
            .map(|_| (self.settings_usage_input(), self.models.clone()));
        let qr = request.as_ref().and_then(|request| self.refresh.frame.settings.cached_qr(request));
        let measured = request.as_ref().and_then(|request| self.refresh.frame.settings.cached_measurements(request));
        let prior_links = self.refresh.frame.settings.links.clone();
        let prior_accounts = self.refresh.frame.accounts.clone();
        let project_revision = self.refresh.project_revision;
        let agent_projects_revision = self.agent_projects_revision;
        let memory_request = self.project_memory_request();
        let selection_revision = self.selection_revision;
        let writes = self.state_writer.as_ref().map(StateWriter::file_revision);
        let saved = self.state_writer.as_ref().and_then(StateWriter::after_pending_files);
        cx.spawn(async move |this, cx| {
            let (mut frame, compact_projects, agent_projects, project_memory, deepseek) = cx
                .background_executor()
                .spawn(async move {
                    if let Some(saved) = saved {
                        let _ = saved.recv();
                    }
                    let _span = hisyocode_core::dlog::slow("settings.refresh");
                    let phone_settings_revision = hisyocode_core::settings_catalog::phone_revision();
                    let shared_settings = desktop_services.then(|| SharedSettings {
                        prefs: hisyocode_core::ui_prefs::load(&home),
                        plugins: hisyocode_core::settings::sidebar_plugins::load_config(&home),
                        hermes: hisyocode_core::hermes::Config::load(&home),
                        providers: hisyocode_core::project::project_providers::ProjectProviders::load(&home),
                    });
                    let mut resolved = settings_layers::resolve_in(&home, cwd.as_deref());
                    let compact_projects: BTreeMap<_, _> = compact_projects.into_iter().map(|project| {
                        let enabled = if project == cwd {
                            resolved.auto_compact.value
                        } else {
                            settings_layers::resolve_in(&home, project.as_deref()).auto_compact.value
                        };
                        (project, enabled)
                    }).collect();
                    if let Some(path) = compact_cwd.as_deref().filter(|path| Some(*path) != cwd.as_deref()) {
                        resolved.auto_compact = settings_layers::resolve_in(&home, Some(path)).auto_compact;
                    }
                    let mut features = extra::get_in(&home);
                    resolved.apply_to(&mut features);
                    let title_enabled = title_folders.into_iter().map(|folder| {
                        let enabled = if folder == cwd {
                            resolved.auto_title.value
                        } else {
                            settings_layers::resolve_in(&home, folder.as_deref()).auto_title.value
                        };
                        (folder, enabled)
                    }).collect();
                    let projects = project_meta::load(&home);
                    let comments = comment_cwd
                        .as_deref()
                        .map(|cwd| diff_comments::list(&comment_home, cwd))
                        .unwrap_or_default();
                    let defaults = hisyocode_core::providers::defaults::load(&home);
                    let accounts = if show_accounts {
                        hisyocode_core::settings_catalog::PROVIDERS.into_iter()
                            .filter(|id| hisyocode_core::providers::account_profiles::supported(id))
                            .map(|id| {
                                let names = hisyocode_core::providers::account_profiles::names(&home, id).unwrap_or_else(|error| {
                                    hisyocode_core::dlog::err("settings.accounts", &error);
                                    prior_accounts.get(id).cloned().unwrap_or_default()
                                });
                                (id.to_owned(), names)
                            }).collect()
                    } else { BTreeMap::new() };
                    let default_permission = defaults.permission_mode();
                    let model_prefs = wants_models.then(|| {
                        let _span = hisyocode_core::dlog::slow("settings.model_prefs.load");
                        (prefs_generation, Arc::new(hisyocode_core::providers::model_prefs::load_from(&home)))
                    });
                    let deepseek = request.is_some().then(|| crate::settings::Settings::load_deepseek_config(&home));
                    let settings = request.zip(model_prefs.as_ref()).map_or_else(Default::default, |(request, (_, prefs))| {
                        let summary = usage.map_or_else(String::new, |(input, models)| {
                            let _span = hisyocode_core::dlog::slow("settings.usage");
                            input.load(&models)
                        });
                        crate::settings::PanelData::load(&home, request, prefs.clone(), summary, qr, measured, prior_links)
                    });
                    let project_memory = memory_request.map(|(project, revision)| {
                        let memory = hisyocode_core::agent_projects::memory::load(&home, &project);
                        (project, revision, memory)
                    });
                    (FrameData {
                        features,
                        resolved: Some(resolved),
                        title_enabled,
                        projects,
                        comment_cwd,
                        comments,
                        repo_roots: repo_config.map(|cwd| {
                            let roots = hisyocode_core::project::project_repos::configured_roots(&cwd);
                            (cwd, roots)
                        }),
                        key_bindings: keys::load(&home),
                        settings,
                        model_prefs,
                        default_permission: Some(default_permission),
                        defaults,
                        accounts,
                        phone_settings_revision,
                        shared_settings,
                    }, compact_projects, projects::Projects::load(&home), project_memory, deepseek)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.refresh.frame_busy = false;
                if root.state_writer.as_ref().map(StateWriter::file_revision) != writes {
                    return;
                }
                root.auto_compact_background(&compact_projects, frame.features.auto_compact_threshold, cx);
                if root.selection_revision != selection_revision {
                    return;
                }
                if root.refresh.project_revision != project_revision {
                    frame.projects = std::mem::take(&mut root.refresh.frame.projects);
                }
                if root.project_git.comments_revision != comments_revision
                    || root.diff_comment_cwd().ok() != frame.comment_cwd
                {
                    frame.comment_cwd = root.refresh.frame.comment_cwd.clone();
                    frame.comments = std::mem::take(&mut root.refresh.frame.comments);
                }
                let current = root.settings_request();
                let same_view = match (&frame.settings.request, &current) {
                    (Some(loaded), Some(current)) => loaded.same_view(current),
                    (loaded, current) => loaded == current,
                };
                if !same_view {
                    frame.settings = std::mem::take(&mut root.refresh.frame.settings);
                }
                let mut shared_changed = false;
                if let Some(shared) = frame.shared_settings.take() {
                    shared_changed = root.plugins.config != shared.plugins || root.providers != shared.providers;
                    if root.refresh.frame.phone_settings_revision != frame.phone_settings_revision {
                        let old_awake = root.fill.prefs.keep_awake;
                        let old_sound = root.fill.prefs.notify_sound.clone();
                        let old_motion = root.fill.prefs.reduced_motion;
                        let old_language = root.fill.prefs.language;
                        let old_detail = root.fill.prefs.transcript_detail;
                        let old_closed_pr = root.fill.prefs.closed_pr_action;
                        let old_finish_archive = root.fill.prefs.finish_archive;
                        let fonts_changed = root.fill.prefs.body_font != shared.prefs.body_font
                            || root.fill.prefs.code_font != shared.prefs.code_font;
                        shared_changed |= hisyocode_core::settings_catalog::sync_mcp_ui_prefs(
                            &mut root.fill.prefs, &shared.prefs,
                        );
                        if old_language != root.fill.prefs.language {
                            root.refresh_language(cx);
                        }
                        if old_finish_archive != root.fill.prefs.finish_archive {
                            root.finish_archive.clear();
                            root.settings.finish_archive_key.clear();
                        }
                        if old_closed_pr != root.fill.prefs.closed_pr_action {
                            root.apply_closed_pr_action();
                        }
                        root.fill.sync_screen_reader_setting();
                        if old_detail != root.fill.prefs.transcript_detail {
                            root.reset_transcript_expansions();
                        }
                        if old_sound != root.fill.prefs.notify_sound {
                            hisyocode_core::desktop::notify::set_sound(&root.fill.prefs.notify_sound);
                        }
                        if old_awake != root.fill.prefs.keep_awake {
                            root.sync_keep_awake();
                        }
                        if old_motion != root.fill.prefs.reduced_motion {
                            let system = cx.try_global::<crate::theme::MotionPreference>()
                                .is_some_and(|preference| preference.system);
                            cx.set_global(crate::theme::MotionPreference {
                                system, setting: root.fill.prefs.reduced_motion,
                            });
                        }
                        if fonts_changed {
                            crate::theme::remeasure_text_rows(&root.detail_list, 1.);
                        }
                    } else {
                        shared_changed |= root.fill.prefs.show_working != shared.prefs.show_working;
                        root.fill.prefs.show_working = shared.prefs.show_working;
                    }
                    root.apply_shared_plugin_config(shared.plugins);
                    shared_changed |= root.reload_hermes(shared.hermes);
                    root.providers = shared.providers;
                }
                let agent_projects_changed = agent_projects_revision == root.agent_projects_revision
                    && agent_projects.as_ref().is_ok_and(|loaded| loaded != root.agent_projects.as_ref());
                if agent_projects_revision == root.agent_projects_revision {
                    match agent_projects {
                        Ok(_) if !agent_projects_changed => {}
                        loaded => root.apply_agent_projects(loaded),
                    }
                }
                let previous = &root.refresh.frame;
                if prefs_generation != root.settings.data_generation {
                    frame.default_permission = previous.default_permission.clone();
                }
                if frame.model_prefs.as_ref().is_none_or(|(generation, prefs)| {
                    *generation != root.settings.data_generation
                        || previous.model_prefs.as_ref().is_some_and(|(old, value)| old == generation && value == prefs)
                }) {
                    frame.model_prefs = previous.model_prefs.clone();
                }
                let deepseek_changed = prefs_generation == root.settings.data_generation
                    && deepseek.is_some_and(|(config, key_status)| {
                        let changed = root.settings.deepseek_config != config
                            || root.settings.deepseek_key_status != key_status;
                        root.settings.deepseek_config = config;
                        root.settings.deepseek_key_status = key_status;
                        changed
                    });
                let changed = agent_projects_changed || shared_changed || *previous != frame;
                let memory_changed = project_memory.is_some_and(|(project, revision, loaded)| {
                    root.apply_project_memory(&project, revision, loaded)
                });
                root.refresh.frame = frame;
                let features = &root.refresh.frame.features;
                root.sidebar.auto_settle_enabled = features.auto_settle;
                root.sidebar.auto_archive = hisyocode_core::threads::AutoArchivePolicy {
                    enabled: features.auto_archive,
                    idle_hours: features.auto_archive_hours,
                };
                if features.auto_archive {
                    root.sidebar.sync_clock();
                    root.auto_archive_threads();
                }
                if changed {
                    root.refresh_suggestions();
                }
                if changed || memory_changed || deepseek_changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

}

impl RefreshState {
    pub(super) fn update_project(&mut self, meta: project_meta::ProjectMeta) {
        let projects = &mut self.frame.projects.projects;
        if let Some(row) = projects.iter_mut().find(|row| row.path == meta.path) {
            *row = meta;
        } else {
            projects.push(meta);
        }
        self.project_revision += 1;
    }

    pub(super) fn progress_for(&self, key: &ThreadKey) -> Option<&TurnProgress> {
        self.history.as_ref().filter(|history| &history.key == key)?.progress.as_ref()
    }

    pub fn usage_for(&self, key: &ThreadKey) -> Option<&Arc<ThreadBreakdown>> {
        self.usage_display.as_ref().filter(|usage| &usage.key == key)?.breakdown.as_ref()
    }

    pub fn compact_threshold_for(&self, key: &ThreadKey) -> Option<u64> {
        self.usage_display.as_ref().filter(|usage| &usage.key == key)?.compact_threshold
    }
}

#[cfg(test)]
mod queue_tests;

#[cfg(test)]
mod owned_watch_tests;
