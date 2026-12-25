use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{AnyElement, ClickEvent, Context, MouseButton};
use hisyocode_core::{
    agent::{Availability, TurnOptions, location::{HostOs, windows_view}},
    model_catalog::ModelCatalog,
    multimodel::{self, FanoutEntry, FanoutGroup, FanoutStore, FanoutTarget, FanoutTargetsReq},
    project_git::{self, DiffScope, FileDiff},
    session::{PermissionMode, TurnItem},
};

use super::*;
use super::project_terminal::ProjectTarget;
use crate::{live::AgentClient, theme, ui};
use hisyocode_server::agent_rpc::RemoteDirectory;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Destination {
    pub(super) location: Location,
    pub(super) remote: Option<String>,
}

struct FanoutDialog {
    target: FanoutTarget,
    targets: Vec<FanoutTarget>,
    use_worktree: bool,
}

#[derive(Default)]
pub(super) struct FanoutUi {
    dialog: Option<FanoutDialog>,
    compare: Option<String>,
    store: FanoutStore,
    load: Option<refresh::ThreadJob<FanoutStore>>,
    diff: Option<ComparisonCache>,
    select: Option<(u64, ThreadKey, Option<String>)>,
    columns_scroll: gpui::ScrollHandle,
}

impl FanoutUi {
    pub(super) fn launch_route(&self, key: &ThreadKey) -> Option<&hisyocode_core::links::Route> {
        self.store.group_for_key(key)?.entries.iter()
            .find(|entry| entry.key.as_ref() == Some(key))?.launch_route.as_ref()
    }
}

struct ComparisonCache {
    group: String,
    rows: Vec<ComparisonRow>,
    job: Option<refresh::ThreadJob<Vec<ComparisonRow>>>,
    last_started: Option<Instant>,
}

struct ComparisonRow {
    reply: Option<String>,
    diff: Option<Result<Vec<ChangedFile>, String>>,
}

struct ChangedFile {
    path: PathBuf,
    added: usize,
    removed: usize,
}

struct FanoutSend {
    id: String,
    prompt: String,
    images: Vec<PathBuf>,
    cwd: PathBuf,
    source_location: Location,
    project_source: Option<ThreadKey>,
    project: Option<hisyocode_core::agent::ProjectLaunch>,
    home: PathBuf,
    targets: Vec<FanoutTarget>,
    use_worktree: bool,
    permission: PermissionMode,
    account: Option<(String, Location, String)>,
    account_source: Option<(String, Location, String)>,
    local: Arc<dyn AgentClient>,
    remotes: BTreeMap<String, (Arc<dyn AgentClient>, String, hisyocode_core::links::Route)>,
}

fn send_targets(send: FanoutSend) -> FanoutGroup {
    let started = Instant::now();
    let created_at = hisyocode_core::storage::now_ms();
    let prefix = hisyocode_core::generate::branch_prefix(&send.home);
    hisyocode_core::dlog::kv(
        "fanout.start",
        &[
            ("group", &send.id),
            ("targets", &send.targets.len().to_string()),
            ("worktree", &send.use_worktree.to_string()),
        ],
    );
    let (base_rev, mut entries) = multimodel::plan_targets(FanoutTargetsReq {
        targets: &send.targets,
        prompt: &send.prompt,
        source_cwd: &send.cwd,
        source_location: &send.source_location,
        home: &send.home,
        branch_prefix: &prefix,
        use_worktree: send.use_worktree,
    });
    let account = send.account.or_else(|| {
        let (provider, location, id) = send.account_source?;
        let thread = hisyocode_core::event_replay::thread_id_for(&send.home, &id)?;
        let profile = hisyocode_core::event_replay::load_meta(&send.home, &thread)?.account_profile?;
        Some((provider, location, profile))
    });
    let project = send.project.or_else(|| send.project_source.as_ref()
        .and_then(|key| hisyocode_core::agent_projects::launch_for_thread(&send.home, key)));
    for (target, entry) in send.targets.iter().zip(&mut entries) {
        if entry.error.is_none() {
            let result = (|| {
                let client = match &target.remote {
                    Some(id) => {
                        let (client, name, route) = send.remotes.get(id).ok_or("他の PC につながりませんでした")?;
                        entry.launch_computer = Some(name.clone());
                        entry.launch_route = Some(route.clone());
                        client
                    }
                    None => &send.local,
                };
                let provider = ProviderId(target.provider.clone());
                let declared = hisyocode_core::mode_filter::declared_for(provider.as_str());
                let allowed = hisyocode_core::mode_filter::allowed(declared.as_deref());
                let permission = allowed
                    .into_iter()
                    .find(|mode| *mode == send.permission)
                    .unwrap_or(PermissionMode::Supervised);
                let account_profile = account
                    .as_ref()
                    .filter(|(id, location, _)| {
                        target.remote.is_none() && id == &target.provider && location == &target.location
                    })
                    .map(|(_, _, profile)| profile.clone());
                let params = StartParams {
                    project: if target.remote.is_none() { project.clone() } else { None },
                    side_session: false,
                    account_profile,
                    cwd: entry.cwd.clone(),
                    model: target.model.clone(),
                    location: target.location.clone(),
                    permission_mode: permission.clone(),
                    effort: target.effort.clone(),
                    additional_folders: Vec::new(),
                    initial_prompt: None,
                    resume_native_id: None,
                    fork_from_native_id: None,
                    service_tier: None,
                };
                let thread = client.start(&provider, params)?;
                entry.key = Some(ThreadKey(match &target.remote {
                    Some(id) => format!("@{id}:{}", thread.0),
                    None => {
                        let prefix = match hisyocode_core::provider_switch::agent_kind(&target.provider) {
                            AgentKind::Other(name) => format!("other:{}", name.to_lowercase()),
                            agent => agent.runtime_name().to_owned(),
                        };
                        format!("{prefix}/{}", thread.0)
                    }
                }));
                if target.remote.is_some() {
                    client.send_prompt(&thread, &LivePanel::prompt_parts(&send.prompt, &send.images))
                } else {
                    LivePanel::send_input_with_options(
                        client.as_ref(),
                        &thread,
                        &send.prompt,
                        &send.images,
                        &TurnOptions::default(),
                    )
                }
            })();
            entry.error = result.err();
        }
        hisyocode_core::dlog::kv(
            "fanout.target",
            &[
                ("group", &send.id),
                ("provider", &entry.provider),
                ("result", if entry.error.is_some() { "failed" } else { "ok" }),
            ],
        );
    }
    let failed = entries.iter().filter(|entry| entry.error.is_some()).count();
    hisyocode_core::dlog::kv(
        "fanout.done",
        &[
            ("group", &send.id),
            ("failed", &failed.to_string()),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    FanoutGroup {
        id: send.id,
        prompt: send.prompt,
        created_at,
        base_rev,
        source_cwd: send.cwd,
        entries,
    }
}

impl RootView {
    fn fanout_default_target(&self) -> FanoutTarget {
        let provider = self.composer_provider().or_else(|| self.live.selected_provider_id());
        FanoutTarget {
            provider: provider.map_or_else(String::new, |id| id.0),
            model: self
                .composer
                .model
                .clone()
                .or_else(|| (!self.live.model.trim().is_empty()).then(|| self.live.model.clone())),
            effort: self.chosen_effort(),
            location: self.composer_location(),
            remote: self.composer_remote().map(|remote| remote.remote.id.clone()),
        }
    }

    fn parsed_fanout_targets(&self, raw: &str) -> Vec<FanoutTarget> {
        let default = self.fanout_default_target();
        multimodel::parse_targets(raw, &default.provider, &default.location, default.remote.as_deref())
    }

    pub(super) fn fanout(&mut self) -> Result<(), String> {
        let targets = if self.fanout_models.trim().is_empty() {
            vec![self.fanout_default_target()]
        } else {
            self.parsed_fanout_targets(&self.fanout_models)
        };
        self.submit_fanout(
            targets,
            hisyocode_core::extra::get().auto_worktree && self.desktop_services,
        )
    }

    pub(crate) fn set_fanout_text(&mut self, raw: &str) -> Result<(), String> {
        let targets = self.parsed_fanout_targets(raw);
        if targets.is_empty() {
            return Err("送り先がありません".into());
        }
        self.fanout_models = raw.to_owned();
        let names: Vec<_> = targets
            .iter()
            .map(|target| {
                let provider = crate::live::provider_label(&target.provider);
                target
                    .model
                    .as_deref()
                    .map_or_else(|| provider.to_owned(), |model| format!("{provider} {model}"))
            })
            .collect();
        self.fill.note(format!("送り先を選びました。{}", names.join("、")));
        Ok(())
    }

    pub(super) fn open_fanout_dialog(&mut self) {
        let mut target = self.fanout_default_target();
        if target.provider.is_empty() {
            let at = Destination {
                location: target.location.clone(),
                remote: target.remote.clone(),
            };
            if let Some(provider) = self.fanout_providers(&at).into_iter().next() {
                target.provider = provider;
            }
        }
        let mut targets = self.parsed_fanout_targets(&self.fanout_models);
        if targets.is_empty() && !target.provider.is_empty() {
            targets.push(target.clone());
        }
        let use_worktree = self.fanout_worktree_default();
        self.focus_composer();
        self.fanout_ui.dialog = Some(FanoutDialog {
            target,
            targets,
            use_worktree,
        });
    }

    pub(super) fn fanout_model_remote_id(&self) -> Option<&str> {
        self.fanout_ui.dialog.as_ref()?.target.remote.as_deref()
    }

    pub(super) fn fanout_modal_open(&self) -> bool {
        self.fanout_ui.dialog.is_some() || self.fanout_ui.compare.is_some()
    }

    pub(super) fn close_fanout_modal(&mut self) {
        self.fanout_ui.dialog = None;
        self.fanout_ui.compare = None;
        self.focus_composer();
    }

    fn fanout_cwd(&self) -> Option<PathBuf> {
        self.selected_remote()
            .and_then(|(panel, thread)| panel.session(thread)?.cwd.clone())
            .or_else(|| self.active_cwd())
    }

    fn fanout_worktree_default(&self) -> bool {
        let Some(cwd) = self.active_cwd().filter(|_| self.composer_remote().is_none()) else {
            return false;
        };
        let Ok(project) = ProjectDirectory::new(&cwd, self.composer_location()) else {
            return false;
        };
        if matches!(&self.project_git.project, Some(ProjectTarget::Local(git_project))
            if git_project.location == project.location)
            && self.project_git.branches.as_ref().is_some_and(|branches| project.cwd.starts_with(&branches.root))
        {
            return true;
        }
        let path = match (&project.location, HostOs::current()) {
            (Location::Wsl { distro }, HostOs::Windows) => {
                let Ok(path) = windows_view(&project.cwd.to_string_lossy(), distro) else {
                    return false;
                };
                PathBuf::from(path)
            }
            _ => project.cwd,
        };
        path.ancestors().any(|parent| parent.join(".git").exists())
    }

    fn submit_fanout(&mut self, targets: Vec<FanoutTarget>, use_worktree: bool) -> Result<(), String> {
        self.composer.message().map_err(|_| "依頼文がありません")?;
        let cwd = self.fanout_cwd().ok_or("作業フォルダを選んでください")?;
        if targets.is_empty() || targets.iter().any(|target| target.provider.is_empty()) {
            return Err("送り先を選んでください".into());
        }
        let origin = self.displayed_key();
        let revision = self.selection_revision;
        let fresh = self.new_thread.open;
        let draft = self.composer.draft.clone();
        let attachments = self.composer.attachments.clone();
        let prompt = self.composer.prompt_text();
        let default = self.fanout_default_target();
        let source_location = default.location;
        let home = self.refresh_home();
        let store_path = self.desktop_services.then(|| FanoutStore::path(&home));
        let supports_account =
            default.remote.is_none() && hisyocode_core::account_profiles::supported(&default.provider);
        let (account, account_source) = if supports_account && fresh {
            (
                self.new_thread
                    .account_profile
                    .clone()
                    .map(|profile| (default.provider, source_location.clone(), profile)),
                None,
            )
        } else if supports_account {
            (
                None,
                self.list.selected_session()
                    .map(|session| (default.provider, source_location.clone(), session.id.0.clone())),
            )
        } else {
            (None, None)
        };
        let project_source = origin.as_ref().and_then(|key| self.sidebar_session(key)).map(|session| {
            self.live.thread_info(&session.id.0).map(ThreadKey::of_agent)
                .or_else(|| hisyocode_core::event_replay::thread_id_for(&home, &session.id.0)
                    .map(|thread| ThreadKey::with_id(session, &thread)))
                .unwrap_or_else(|| ThreadKey::of(session))
        });
        let send = FanoutSend {
            // 並べて始めるスレッドは、どれも調整役にしない。
            project: self.fresh_project_launch().filter(|_| fresh)
                .map(|project| hisyocode_core::agent::ProjectLaunch { coordinator: false, ..project }),
            project_source,
            id: uuid::Uuid::new_v4().to_string(),
            prompt,
            images: self.composer.image_paths(),
            cwd,
            source_location,
            home,
            targets,
            use_worktree,
            account,
            account_source,
            permission: self.current_permission(),
            local: self.live.client(),
            remotes: self
                .remotes
                .iter()
                .filter_map(|remote| {
                    Some((
                        remote.remote.id.clone(),
                        (Arc::new(remote.agent()) as Arc<dyn AgentClient>, remote.remote.name.clone(), remote.connected_route()?.clone()),
                    ))
                })
                .collect(),
        };
        self.close_fanout_modal();
        self.serial_command(
            "thread.fanout",
            move || {
                let group = send_targets(send);
                let stored = store_path.map(|path| {
                    let mut store = FanoutStore::load(&path)?;
                    store.insert(group.clone());
                    store.save_atomic(&path)?;
                    Ok::<_, String>(store)
                });
                Ok((group, stored))
            },
            move |root, result| {
                let (group, stored) = result?;
                for entry in &group.entries {
                    if let (Some(key), Some(route)) = (entry.key.as_ref(), entry.launch_route.as_ref()) {
                        root.record_remote_launch_route(key.clone(), Some(route.clone()));
                    }
                }
                let first = group.entries.iter().find(|entry| entry.error.is_none()).cloned();
                let mut notice = failure_notice(&group);
                match stored {
                    Some(Ok(store)) => {
                        root.fanout_ui.load = None;
                        root.fanout_ui.store = store;
                    }
                    other => {
                        root.fanout_ui.store.insert(group);
                        if let Some(Err(error)) = other {
                            let save = format!("比較グループを保存できませんでした。{error}");
                            notice =
                                Some(notice.map_or_else(|| save.clone(), |notice| format!("{notice}\n{save}")));
                        }
                    }
                }
                if let Some(first) = first {
                    if root.selection_revision == revision
                        && root.displayed_key() == origin
                        && root.new_thread.open == fresh
                        && root.composer.draft == draft
                        && root.composer.attachments == attachments
                    {
                        root.composer.take_sent()?;
                        root.reset_composer_input();
                    }
                    if !root.desktop_services {
                        root.live.refresh();
                    }
                    if let Some(key) = first.key {
                        root.fanout_ui.select = Some((revision, key, notice));
                        root.finish_fanout_selection();
                    }
                } else {
                    root.report_fanout_notice(notice);
                }
                Ok(())
            },
        )
    }

    fn report_fanout_notice(&mut self, notice: Option<String>) {
        if let Some(notice) = notice {
            self.fill.announce_error(&notice);
            self.last_error = Some(notice);
        }
    }

    pub(super) fn start_fanout_store(&mut self, home: &Path) {
        let path = FanoutStore::path(home);
        self.fanout_ui.load = refresh::ThreadJob::spawn("fanout.load", move || FanoutStore::load(&path))
            .map_err(|error| {
                self.report_fanout_notice(Some(format!("比較グループを読み込めませんでした。{error}")))
            })
            .ok();
    }

    pub(super) fn drive_fanout(&mut self, cx: &mut Context<Self>) {
        if let Some(result) = self.fanout_ui.load.as_ref().and_then(poll) {
            self.fanout_ui.load = None;
            match result {
                Ok(mut store) => {
                    for group in std::mem::take(&mut self.fanout_ui.store.groups).into_iter().rev() {
                        store.insert(group);
                    }
                    self.fanout_ui.store = store;
                }
                Err(error) => {
                    self.report_fanout_notice(Some(format!("比較グループを読み込めませんでした。{error}")))
                }
            }
            cx.notify();
        }
        if self.finish_fanout_selection() {
            cx.notify();
        }
        self.drive_fanout_comparison(cx);
    }

    fn finish_fanout_selection(&mut self) -> bool {
        let Some((expected, key, notice)) = self.fanout_ui.select.take() else {
            return false;
        };
        if self.selection_revision != expected || self.open_fanout_entry(&key, false) {
            self.report_fanout_notice(notice);
            true
        } else {
            self.fanout_ui.select = Some((expected, key, notice));
            false
        }
    }

    fn open_fanout_entry(&mut self, key: &ThreadKey, diff: bool) -> bool {
        if let Some((remote_id, thread)) = remote_key(key) {
            if !self.remotes.iter().any(|remote| remote.remote.id == remote_id) {
                return false;
            }
            self.select_remote(remote_id.to_owned(), ThreadId(thread.to_owned()));
        } else if self.list.index_of(key).is_some() {
            self.select_key(key);
        } else if !self.desktop_services {
            let Some(index) = self.live.threads.iter().position(|thread| thread.thread_id.0 == local_thread_id(key)) else {
                return false;
            };
            self.live.select_thread(index);
        } else {
            return false;
        }
        self.close_fanout_modal();
        self.show_conversation();
        if diff {
            let base = self.fanout_ui.store.group_for_key(key).and_then(|group| {
                let entry = group.entries.iter().find(|entry| entry.key.as_ref() == Some(key))?;
                (entry.remote.is_none() && entry.branch.is_some())
                    .then(|| group.base_rev.clone())
                    .flatten()
            });
            if let Err(error) = self.open_fanout_diff(base) {
                self.report_fanout_notice(Some(error));
            }
        }
        true
    }

    fn fanout_group(&self) -> Option<&FanoutGroup> {
        self.fanout_ui.store.group_for_key(&self.displayed_key()?)
    }

    pub(super) fn open_fanout_comparison(&mut self) -> Result<(), String> {
        let id = self.fanout_group().ok_or("まとめた会話がありません")?.id.clone();
        self.focus_composer();
        self.fanout_ui.compare = Some(id);
        if let Some(cache) = &mut self.fanout_ui.diff {
            cache.last_started = None;
        }
        Ok(())
    }

    fn drive_fanout_comparison(&mut self, cx: &mut Context<Self>) {
        let comparing = self.fanout_ui.compare.is_some();
        let group = match &self.fanout_ui.compare {
            Some(id) => self.fanout_ui.store.groups.iter().find(|group| &group.id == id),
            None => self.displayed_key().and_then(|key| self.fanout_ui.store.group_for_key(&key)),
        };
        let Some(group) = group else {
            self.fanout_ui.diff = None;
            return;
        };
        let cache = self.fanout_ui.diff.get_or_insert_with(|| ComparisonCache::new(group.id.clone()));
        if cache.group != group.id {
            *cache = ComparisonCache::new(group.id.clone());
        }
        if let Some(result) = cache.job.as_ref().and_then(poll) {
            cache.job = None;
            match result {
                Ok(rows) => cache.rows = rows,
                Err(error) => self.report_fanout_notice(Some(error)),
            }
            cx.notify();
            return;
        }
        let interval = Duration::from_secs(if comparing { 3 } else { 10 });
        if cache.job.is_some() || cache.last_started.is_some_and(|last| last.elapsed() < interval) {
            return;
        }
        cache.last_started = Some(Instant::now());
        let entries = group.entries.clone();
        let base_rev = group.base_rev.clone();
        let replay_ids: Vec<_> = entries
            .iter()
            .map(|entry| {
                entry.key.as_ref()
                    .filter(|key| {
                        comparing
                            && entry.remote.is_none()
                            && self.sidebar_session(key).and_then(latest_reply).is_none()
                    })
                    .map(|key| local_thread_id(key).to_owned())
            })
            .collect();
        let home = self.refresh_home();
        let supervisor = self.live.supervisor_handle();
        let remotes: BTreeMap<_, _> = self
            .remotes
            .iter()
            .filter(|remote| remote.connected())
            .map(|remote| (remote.remote.id.clone(), remote.agent()))
            .collect();
        let job = refresh::ThreadJob::spawn("fanout.compare", move || {
            Ok(entries
                .iter()
                .zip(replay_ids)
                .map(|(entry, replay_id)| {
                    let reply = replay_id.and_then(|id| {
                        hisyocode_core::event_replay::replay_with_supervisor(&home, &id, supervisor.as_ref())
                            .ok()
                            .and_then(|session| latest_reply(&session).map(str::to_owned))
                    });
                    let diff = entry.key.as_ref().map(|_| {
                        let files = match entry.remote.as_ref() {
                            Some(id) => remote_files(remotes.get(id), entry),
                            None => local_files(entry, base_rev.as_deref()),
                        };
                        files.map(|files| {
                            files
                                .into_iter()
                                .map(|file| ChangedFile {
                                    path: file.path,
                                    added: file.added,
                                    removed: file.removed,
                                })
                                .collect()
                        })
                    });
                    ComparisonRow { reply, diff }
                })
                .collect())
        });
        match job {
            Ok(job) => self.fanout_ui.diff.as_mut().unwrap().job = Some(job),
            Err(error) => self.report_fanout_notice(Some(error)),
        }
    }
}

impl ComparisonCache {
    fn new(group: String) -> Self {
        Self {
            group,
            rows: Vec::new(),
            job: None,
            last_started: None,
        }
    }
}

fn poll<T>(job: &refresh::ThreadJob<T>) -> Option<Result<T, String>> {
    match job.0.try_recv() {
        Ok(result) => Some(result),
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("処理結果を受け取れませんでした".into())),
    }
}

fn remote_key(key: &ThreadKey) -> Option<(&str, &str)> {
    key.0.strip_prefix('@')?.rsplit_once(':')
}

fn local_thread_id(key: &ThreadKey) -> &str {
    key.0.split_once('/').map_or(key.0.as_str(), |(_, id)| id)
}

fn local_files(entry: &FanoutEntry, base: Option<&str>) -> Result<Vec<FileDiff>, String> {
    let directory = ProjectDirectory::new(&entry.cwd, entry.location.clone())?;
    let scope = match base.filter(|_| entry.branch.is_some()) {
        Some(base) => DiffScope::Turn {
            turn: 0,
            from_commit: base.into(),
            to_commit: None,
        },
        None => DiffScope::Working,
    };
    project_git::load_scoped_diff(&directory, &scope)
}

fn remote_files(agent: Option<&RemoteAgent>, entry: &FanoutEntry) -> Result<Vec<FileDiff>, String> {
    let agent = agent.ok_or("他の PC につながりませんでした")?;
    let dir = RemoteDirectory {
        cwd: entry.cwd.clone(),
        location: entry.location.clone(),
    };
    let diff = agent
        .project_git(&dir, true, &[])?
        .and_then(|refresh| refresh.diff)
        .ok_or("Git リポジトリがありません")??;
    Ok(diff.files)
}

fn latest_reply(session: &Session) -> Option<&str> {
    session
        .turns
        .iter()
        .rev()
        .flat_map(|turn| turn.items.iter().rev())
        .find_map(|item| match item {
            TurnItem::AssistantMessage { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
}

fn failure_notice(group: &FanoutGroup) -> Option<String> {
    let failures: Vec<_> = group
        .entries
        .iter()
        .filter_map(|entry| {
            let error = entry.error.as_ref()?;
            Some(format!(
                "{}（{}） {}",
                crate::live::provider_label(&entry.provider),
                entry.model.as_deref().unwrap_or("既定モデル"),
                error
            ))
        })
        .collect();
    (!failures.is_empty())
        .then(|| format!("{} 件に送信できませんでした。\n{}", failures.len(), failures.join("\n")))
}

impl RootView {
    pub(super) fn fanout_catalog(&self, at: &Destination) -> &ModelCatalog {
        at.remote
            .as_ref()
            .and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id))
            .map_or(&self.models, |panel| &panel.models)
    }

    pub(super) fn fanout_providers(&self, at: &Destination) -> Vec<String> {
        let providers = at
            .remote
            .as_ref()
            .and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id))
            .map_or(&self.live.providers, |panel| &panel.panel.providers);
        let catalog = self.fanout_catalog(at);
        let mut ids = BTreeSet::new();
        for provider in providers {
            if let Availability::Ready { version } = &provider.availability {
                let matches = match &at.location {
                    Location::Native => !version.starts_with("wsl:"),
                    Location::Wsl { distro } => version.strip_prefix("wsl:") == Some(distro),
                };
                if matches {
                    ids.insert(provider.id.0.clone());
                }
            }
        }
        for entry in &catalog.entries {
            if entry.location == at.location
                && entry.failure.is_none()
                && entry.state != hisyocode_core::model_catalog::ModelState::Loading
            {
                let id = entry.provider.to_ascii_lowercase();
                ids.insert(if id == "antigravity" { "agy".into() } else { id });
            }
        }
        ids.into_iter().collect()
    }

    pub(super) fn fanout_locations(&self) -> Vec<Destination> {
        let mut locations = vec![Destination {
            location: Location::Native,
            remote: None,
        }];
        locations.extend(
            self.live
                .locations
                .iter()
                .filter(|location| **location != Location::Native)
                .cloned()
                .map(|location| Destination { location, remote: None }),
        );
        for remote in &self.remotes {
            let id = Some(remote.remote.id.clone());
            locations.push(Destination {
                location: Location::Native,
                remote: id.clone(),
            });
            locations.extend(
                remote
                    .panel
                    .locations
                    .iter()
                    .filter(|location| **location != Location::Native)
                    .cloned()
                    .map(|location| Destination {
                        location,
                        remote: id.clone(),
                    }),
            );
        }
        locations
    }

    pub(super) fn fanout_location_label(&self, location: &Location, remote: Option<&str>) -> String {
        match remote {
            Some(id) => self.remotes.iter().find(|panel| panel.remote.id == id).map_or_else(
                || match location {
                    Location::Native => id.to_owned(),
                    Location::Wsl { distro } => format!("{id} · WSL {distro}"),
                },
                |panel| panel.destination_label(location, self.fill.prefs.language),
            ),
            None => crate::live::location_label(location),
        }
    }

    pub(super) fn render_fanout_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.fanout_ui.dialog.as_ref()?;
        let theme = Theme::current();
        let at = Destination {
            location: dialog.target.location.clone(),
            remote: dialog.target.remote.clone(),
        };
        let providers = self.fanout_providers(&at);
        let models = self.fanout_catalog(&at).get(&dialog.target.provider, &at.location);
        let prompt = (!self.composer_secret()).then(|| self.composer.message().ok()).flatten();
        let can_add = !dialog.target.provider.is_empty()
            && !dialog.targets.iter().any(|target| same_target(target, &dialog.target));
        let has_folder = self.fanout_cwd().is_some();
        let can_send = prompt.is_some() && has_folder && !dialog.targets.is_empty();
        let group = |label, options: AnyElement| {
            div().flex().flex_col().gap_1().child(ui::section_heading(label, theme)).child(options)
        };
        Some(
            fanout_overlay("fanout-dialog", cx)
                .child(
                    ui::modal_surface(theme)
                        .id("fanout-dialog-body")
                        .occlude()
                        .w(theme::SHEET_W + theme::SHEET_W / 3.)
                        .max_w(gpui::relative(0.94))
                        .max_h(gpui::relative(0.92))
                        .p(theme::SP_4)
                        .gap_3()
                        .child(
                            div()
                                .text_size(theme::TEXT_BASE)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child("複数の AI にまとめて送る"),
                        )
                        .child(
                            div()
                                .id("fanout-builder")
                                .flex()
                                .flex_col()
                                .gap_3()
                                .min_h_0()
                                .overflow_y_scroll()
                                .child(group(
                                    "依頼文",
                                    div()
                                        .id("fanout-prompt")
                                        .max_h(px(104.))
                                        .overflow_y_scroll()
                                        .child(prompt.unwrap_or_else(|| "入力欄に依頼を書いてください".into()))
                                        .into_any_element(),
                                ))
                                .child(group(
                                    "実行場所",
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .children(self.fanout_locations().into_iter().enumerate().map(
                                            |(index, destination)| {
                                                let selected = destination == at;
                                                let label = self.fanout_location_label(
                                                    &destination.location,
                                                    destination.remote.as_deref(),
                                                );
                                                let connected = destination.remote.as_ref().is_none_or(|id| {
                                                    self.remotes.iter().any(|remote| remote.remote.id == *id && remote.connected())
                                                });
                                                ui::compact_button(("fanout-location", index), label, ButtonVariant::Secondary, selected, connected, theme)
                                                    .when(connected, |choice| choice.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                        let providers = root.fanout_providers(&destination);
                                                        if let Some(dialog) = &mut root.fanout_ui.dialog {
                                                            dialog.target.location = destination.location.clone();
                                                            dialog.target.remote = destination.remote.clone();
                                                            dialog.target.model = None;
                                                            dialog.target.effort = None;
                                                            if !providers.contains(&dialog.target.provider) {
                                                                dialog.target.provider = providers
                                                                    .into_iter()
                                                                    .next()
                                                                    .unwrap_or_default();
                                                            }
                                                        }
                                                        cx.notify();
                                                    })))
                                            },
                                        ))
                                        .children(self.remotes.iter().filter_map(|remote| {
                                            let routes = self.destination_route_buttons(&remote.remote.id, cx)?;
                                            Some(div().flex().w_full().flex_col().child(remote.remote.name.clone()).child(routes))
                                        }))
                                        .into_any_element(),
                                ))
                                .child(group(
                                    "プロバイダー",
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .when(providers.is_empty(), |row| {
                                            row.child("選べるプロバイダーがありません")
                                        })
                                        .children(providers.into_iter().enumerate().map(|(index, provider)| {
                                            fanout_option(
                                                ("fanout-provider", index),
                                                crate::live::provider_label(&provider).to_owned(),
                                                provider == dialog.target.provider,
                                                theme,
                                            )
                                            .on_click(cx.listener(
                                                move |root, _: &ClickEvent, _, cx| {
                                                    if let Some(dialog) = &mut root.fanout_ui.dialog {
                                                        dialog.target.provider = provider.clone();
                                                        dialog.target.model = None;
                                                        dialog.target.effort = None;
                                                    }
                                                    cx.notify();
                                                },
                                            ))
                                        }))
                                        .into_any_element(),
                                ))
                                .child(group(
                                    "モデル",
                                    div()
                                        .id("fanout-models")
                                        .max_h(px(150.))
                                        .overflow_y_scroll()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .children(
                                            std::iter::once((None, "既定モデル"))
                                                .chain(models.into_iter().flat_map(|list| {
                                                    list.models.iter().map(|model| {
                                                        (Some(model.id.clone()), model.display_name())
                                                    })
                                                }))
                                                .enumerate()
                                                .map(|(index, (model, label))| {
                                                    fanout_option(
                                                        ("fanout-model", index),
                                                        label.to_owned(),
                                                        model == dialog.target.model,
                                                        theme,
                                                    )
                                                    .on_click(
                                                        cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                            if let Some(dialog) = &mut root.fanout_ui.dialog {
                                                                dialog.target.model = model.clone();
                                                                dialog.target.effort = None;
                                                            }
                                                            cx.notify();
                                                        }),
                                                    )
                                                }),
                                        )
                                        .into_any_element(),
                                ))
                                .child(
                                    div().flex().justify_end().child(
                                        ui::button_shell(
                                            "fanout-add-target",
                                            ButtonVariant::Secondary,
                                            false,
                                            can_add,
                                            theme,
                                        )
                                        .debug_selector(|| "fanout-add-target".into())
                                        .child("追加")
                                        .when(can_add, |button| {
                                            button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                                if let Some(dialog) = &mut root.fanout_ui.dialog {
                                                    if !dialog
                                                        .targets
                                                        .iter()
                                                        .any(|target| same_target(target, &dialog.target))
                                                    {
                                                        dialog.targets.push(dialog.target.clone());
                                                    }
                                                }
                                                cx.notify();
                                            }))
                                        }),
                                    ),
                                )
                                .child(group(
                                    "送り先",
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .when(dialog.targets.is_empty(), |list| {
                                            list.child("送り先を追加してください")
                                        })
                                        .children(dialog.targets.iter().enumerate().map(|(index, target)| {
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(self.fanout_identity(
                                                    &target.provider,
                                                    target.model.as_deref(),
                                                    &target.location,
                                                    target.remote.as_deref(),
                                                    None,
                                                ))
                                                .child(
                                                    ui::button_shell(
                                                        ("fanout-remove", index),
                                                        ButtonVariant::Ghost,
                                                        false,
                                                        true,
                                                        theme,
                                                    )
                                                    .child("×")
                                                    .tooltip(theme::tooltip("送り先を削除"))
                                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                        if let Some(dialog) = &mut root.fanout_ui.dialog {
                                                            if index < dialog.targets.len() {
                                                                dialog.targets.remove(index);
                                                            }
                                                        }
                                                        cx.notify();
                                                    })),
                                                )
                                        }))
                                        .into_any_element(),
                                ))
                                .child(
                                    ui::menu_row(
                                        "fanout-worktree",
                                        None,
                                        "独立した worktree で作業",
                                        dialog.use_worktree,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "fanout-worktree".into())
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            if let Some(dialog) = &mut root.fanout_ui.dialog {
                                                dialog.use_worktree = !dialog.use_worktree;
                                            }
                                            cx.notify();
                                        },
                                    )),
                                ),
                        )
                        .when(!has_folder, |body| body.child("作業フォルダを選んでください"))
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    ui::button_shell("fanout-cancel", ButtonVariant::Ghost, false, true, theme)
                                        .debug_selector(|| "fanout-cancel".into())
                                        .child("キャンセル")
                                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                            root.close_fanout_modal();
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    ui::button_shell(
                                        "fanout-submit",
                                        ButtonVariant::Primary,
                                        false,
                                        can_send,
                                        theme,
                                    )
                                    .debug_selector(|| "fanout-submit".into())
                                    .child("まとめて送る")
                                    .when(can_send, |button| {
                                        button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                            if let Some(dialog) = &root.fanout_ui.dialog {
                                                let result = root
                                                    .submit_fanout(dialog.targets.clone(), dialog.use_worktree);
                                                if let Err(error) = result {
                                                    root.report_fanout_notice(Some(error));
                                                }
                                            }
                                            cx.notify();
                                        }))
                                    }),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    fn fanout_identity(
        &self,
        provider: &str,
        model: Option<&str>,
        location: &Location,
        remote: Option<&str>,
        launch: Option<(&str, &hisyocode_core::links::Route)>,
    ) -> gpui::Div {
        let at = Destination {
            location: location.clone(),
            remote: remote.map(str::to_owned),
        };
        let model = model.map_or("既定モデル", |id| {
            self.fanout_catalog(&at).display_name(provider, location, id)
        });
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .children(ui::provider_logo(provider, theme::SP_4))
            .child(crate::live::provider_label(provider).to_owned())
            .child(model.to_owned())
            .child(match launch {
                Some((name, route)) => format!("{} · {}",
                    RemotePanel::location_label_for(name, location), route.display(self.fill.prefs.language)),
                None => self.fanout_location_label(location, remote),
            })
    }

    fn fanout_entry_status(&self, entry: &FanoutEntry) -> String {
        if entry.error.is_some() {
            return "送信失敗".into();
        }
        let Some(key) = &entry.key else {
            return "会話がありません".into();
        };
        if let Some((remote_id, thread)) = remote_key(key) {
            return self
                .remotes
                .iter()
                .find(|panel| panel.remote.id == remote_id && panel.connected())
                .map_or_else(
                    || "接続がありません".into(),
                    |panel| panel.thread_status(&ThreadId(thread.to_owned())).text(),
                );
        }
        self.sidebar_session(key)
            .map(|session| self.local_row_status(session))
            .or_else(|| self.live.thread_info(local_thread_id(key)).map(|thread| self.live.thread_status(thread)))
            .map_or_else(|| "会話がありません".into(), |status| status.text())
    }

    fn fanout_entry_model<'a>(&'a self, entry: &'a FanoutEntry) -> Option<&'a str> {
        entry
            .model
            .as_deref()
            .or_else(|| self.sidebar_session(entry.key.as_ref()?)?.model.model.as_deref())
    }

    fn fanout_rows(&self, group: &FanoutGroup) -> &[ComparisonRow] {
        self.fanout_ui
            .diff
            .as_ref()
            .filter(|cache| cache.group == group.id)
            .map_or(&[], |cache| cache.rows.as_slice())
    }

    pub(super) fn render_fanout_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let group = self.fanout_group()?;
        let theme = Theme::current();
        let selected = self.displayed_key();
        let rows = self.fanout_rows(group);
        Some(
            div()
                .id("fanout-compare-bar")
                .debug_selector(|| "fanout-compare-bar".into())
                .flex()
                .items_center()
                .gap_2()
                .px(theme::SP_3)
                .py(theme::SP_1)
                .min_w_0()
                .child(
                    div().id("fanout-chips").flex().gap_1().flex_1().min_w_0().overflow_x_scroll().children(
                        group.entries.iter().enumerate().map(|(index, entry)| {
                            let key = entry.key.clone();
                            let active = key.is_some() && key == selected;
                            let summary = rows.get(index).and_then(|row| row.diff.as_ref()).map(diff_summary);
                            ui::button_shell(
                                ("fanout-chip", index),
                                ButtonVariant::Secondary,
                                active,
                                key.is_some(),
                                theme,
                            )
                            .debug_selector(move || format!("fanout-chip-{index}"))
                            .flex_shrink_0()
                            .gap_2()
                            .child(self.fanout_identity(
                                &entry.provider,
                                self.fanout_entry_model(entry),
                                &entry.location,
                                entry.remote.as_deref(),
                                entry.launch_computer.as_deref().zip(entry.launch_route.as_ref()),
                            ))
                            .child(self.fanout_entry_status(entry))
                            .children(summary)
                            .when_some(key, |button, key| button.on_click(fanout_open(cx, key, false)))
                        }),
                    ),
                )
                .when_some(selected, |bar, key| {
                    bar.child(
                        ui::button_shell("fanout-bar-diff", ButtonVariant::Ghost, false, true, theme)
                            .child("差分を見る")
                            .on_click(fanout_open(cx, key, true)),
                    )
                })
                .child(
                    ui::button_shell("fanout-open-comparison", ButtonVariant::Ghost, false, true, theme)
                        .debug_selector(|| "fanout-open-comparison".into())
                        .child("並べて比べる")
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            let result = root.open_fanout_comparison();
                            root.report_fanout_notice(result.err());
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_fanout_comparison(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.fanout_ui.compare.as_ref()?;
        let group = self.fanout_ui.store.groups.iter().find(|group| &group.id == id)?;
        let rows = self.fanout_rows(group);
        let theme = Theme::current();
        let count = group.entries.len() as f32;
        let columns_width = theme::RIGHT_PANEL_W_MIN * count + theme::SP_3 * (count - 1.);
        Some(
            fanout_overlay("fanout-compare-modal", cx)
                .child(
                    ui::modal_surface(theme)
                        .id("fanout-compare-body")
                        .occlude()
                        .w(gpui::relative(0.94))
                        .h(gpui::relative(0.86))
                        .p(theme::SP_4)
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(theme::TEXT_BASE)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("まとめた会話を見比べる"),
                                )
                                .child(
                                    ui::button_shell(
                                        "fanout-compare-close",
                                        ButtonVariant::Ghost,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .child("閉じる")
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            root.close_fanout_modal();
                                            cx.notify();
                                        },
                                    )),
                                ),
                        )
                        .child({
                            let mut columns = div()
                                .id("fanout-columns")
                                .flex()
                                .gap(theme::SP_3)
                                .flex_1()
                                .min_h_0()
                                .overflow_x_scroll()
                                .track_scroll(&self.fanout_ui.columns_scroll)
                                .children(group.entries.iter().enumerate().map(|(index, entry)| {
                                    let key = entry.key.clone();
                                    let row = rows.get(index);
                                    let reply = key
                                        .as_ref()
                                        .and_then(|key| self.sidebar_session(key))
                                        .and_then(latest_reply)
                                        .or_else(|| row.and_then(|row| row.reply.as_deref()));
                                    div()
                                        .id(("fanout-column", index))
                                        .debug_selector(move || format!("fanout-column-{index}"))
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_w(theme::RIGHT_PANEL_W_MIN)
                                        .min_h_0()
                                        .gap_2()
                                        .child(self.fanout_identity(
                                            &entry.provider,
                                            self.fanout_entry_model(entry),
                                            &entry.location,
                                            entry.remote.as_deref(),
                                            entry.launch_computer.as_deref().zip(entry.launch_route.as_ref()),
                                        ))
                                        .child(self.fanout_entry_status(entry))
                                        .children(entry.branch.clone())
                                        .children(entry.error.as_deref().map(|error| {
                                            hisyocode_core::i18n::format_error(self.fill.prefs.language, error)
                                        }))
                                        .child(ui::section_heading("最新の返答", theme))
                                        .child(
                                            div()
                                                .id(("fanout-reply", index))
                                                .flex_1()
                                                .min_h_0()
                                                .overflow_y_scroll()
                                                .child(reply.unwrap_or("返答はありません").to_owned()),
                                        )
                                        .child(ui::section_heading("変更ファイル", theme))
                                        .child(
                                            div()
                                                .id(("fanout-files", index))
                                                .flex_1()
                                                .min_h_0()
                                                .overflow_y_scroll()
                                                .children(render_fanout_files(
                                                    row.and_then(|row| row.diff.as_ref()),
                                                    key.is_some(),
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap_1()
                                                .child(
                                                    ui::button_shell(
                                                        ("fanout-open", index),
                                                        ButtonVariant::Secondary,
                                                        false,
                                                        key.is_some(),
                                                        theme,
                                                    )
                                                    .debug_selector(move || format!("fanout-open-{index}"))
                                                    .child("会話を開く")
                                                    .when_some(key.clone(), |button, key| {
                                                        button.on_click(fanout_open(cx, key, false))
                                                    }),
                                                )
                                                .child(
                                                    ui::button_shell(
                                                        ("fanout-diff", index),
                                                        ButtonVariant::Ghost,
                                                        false,
                                                        key.is_some(),
                                                        theme,
                                                    )
                                                    .debug_selector(move || format!("fanout-diff-{index}"))
                                                    .child("差分を見る")
                                                    .when_some(key, |button, key| {
                                                        button.on_click(fanout_open(cx, key, true))
                                                    }),
                                                ),
                                        )
                                }));
                            columns.style().restrict_scroll_to_axis = Some(true);
                            columns
                        })
                        .child(ui::HorizontalScrollbarRow::new(
                            "fanout-columns-bar", self.fanout_ui.columns_scroll.clone(), div().w(columns_width), theme,
                        )),
                )
                .into_any_element(),
        )
    }
}

fn same_target(left: &FanoutTarget, right: &FanoutTarget) -> bool {
    left.provider == right.provider
        && left.model == right.model
        && left.location == right.location
        && left.remote == right.remote
}

fn fanout_option(
    id: impl Into<gpui::ElementId>,
    label: String,
    active: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    ui::button_shell(
        id,
        if active {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Ghost
        },
        active,
        true,
        theme,
    )
    .child(label)
}

fn fanout_overlay(id: &'static str, cx: &mut Context<RootView>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.into())
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            ui::scrim("fanout-scrim", Theme::current()).absolute().inset_0().occlude().on_mouse_down(
                MouseButton::Left,
                cx.listener(|root, _, _, cx| {
                    root.close_fanout_modal();
                    cx.notify();
                }),
            ),
        )
}

fn fanout_open(
    cx: &mut Context<RootView>,
    key: ThreadKey,
    diff: bool,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let root = cx.weak_entity();
    move |_, window, cx| {
        let _ = root.update(cx, |root, cx| {
            if !root.open_fanout_entry(&key, diff) {
                root.report_fanout_notice(Some("会話を開けませんでした".into()));
            } else {
                root.ensure_focus(cx).focus(window);
            }
            cx.notify();
        });
    }
}

fn diff_summary(result: &Result<Vec<ChangedFile>, String>) -> String {
    match result {
        Ok(files) => format!(
            "{}ファイル +{} -{}",
            files.len(),
            files.iter().map(|file| file.added).sum::<usize>(),
            files.iter().map(|file| file.removed).sum::<usize>()
        ),
        Err(_) => "差分を読み込めませんでした".into(),
    }
}

fn render_fanout_files(diff: Option<&Result<Vec<ChangedFile>, String>>, has_thread: bool) -> Vec<gpui::Div> {
    match diff {
        Some(Ok(files)) if !files.is_empty() => files
            .iter()
            .map(|file| div().child(format!("{}  +{} -{}", file.path.display(), file.added, file.removed)))
            .collect(),
        Some(Err(error)) => vec![div().child(format!("差分を読み込めませんでした。{error}"))],
        Some(Ok(_)) | None if !has_thread || diff.is_some() => {
            vec![div().child("変更ファイルはありません")]
        }
        _ => vec![div().child("差分を読み込んでいます")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase, ThreadEvent};
    use hisyocode_core::event_replay::{self, ThreadMeta};

    fn fake(provider: &str) -> Arc<dyn AgentClient> {
        let mut script = FakeScript::new(format!("fake-{provider}"));
        script.provider_id = Some(provider.into());
        Arc::new(crate::live::LocalAgent::new(vec![Arc::new(FakeAdapter::new(script))]))
    }

    #[test]
    fn remote_fanout_records_launch_computer_and_route_and_keeps_successes() {
        let folder = tempfile::tempdir().unwrap();
        let local = fake("claude");
        let remote = fake("opencode");
        let route = hisyocode_core::links::Route::direct("http://100.64.0.1:17475".into());
        let targets = [
            multimodel::parse_targets("claude:opus", "claude", &Location::Native, None),
            multimodel::parse_targets("codex", "claude", &Location::Native, Some("missing")),
            multimodel::parse_targets("opencode:model", "claude", &Location::Native, Some("lab")),
        ]
        .concat();
        let group = send_targets(FanoutSend {
            project_source: None,
            project: None,
            id: "mixed".into(),
            prompt: "README を直す".into(),
            images: Vec::new(),
            cwd: folder.path().into(),
            source_location: Location::Native,
            home: folder.path().into(),
            targets,
            use_worktree: false,
            permission: PermissionMode::Auto,
            account: None,
            account_source: None,
            local: local.clone(),
            remotes: BTreeMap::from([("lab".into(), (remote.clone(), "Lab".into(), route.clone()))]),
        });
        assert_eq!(group.entries.len(), 3);
        let local_thread = ThreadId(local_thread_id(group.entries[0].key.as_ref().unwrap()).to_owned());
        assert!(group.entries[0].error.is_none());
        assert!(group.entries[1].error.is_some() && group.entries[1].key.is_none());
        let (_, thread) = remote_key(group.entries[2].key.as_ref().unwrap()).unwrap();
        let remote_thread = ThreadId(thread.into());
        assert!(group.entries[2].error.is_none());
        assert_eq!(group.entries[2].launch_computer.as_deref(), Some("Lab"));
        assert_eq!(group.entries[2].launch_route.as_ref(), Some(&route));

        let key = group.entries[2].key.as_ref().unwrap();
        let path = folder.path().join("fanout.json");
        let mut store = FanoutStore::default();
        store.insert(group.clone());
        store.save_atomic(&path).unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.fanout_ui.store = FanoutStore::load(&path).unwrap();
        assert_eq!(root.remote_launch_route(key), Some(&route));

        for (client, thread, provider, model, mode) in [
            (local, local_thread, "claude", "opus", PermissionMode::Auto),
            (remote, remote_thread, "opencode", "model", PermissionMode::Supervised),
        ] {
            let supervisor = client.supervisor_handle().unwrap();
            let (id, params, _) = supervisor.start_meta(&thread).unwrap();
            assert_eq!(id.as_str(), provider);
            assert_eq!(params.model.as_deref(), Some(model));
            assert_eq!(params.location, Location::Native);
            assert_eq!(params.cwd, folder.path());
            assert_eq!(params.permission_mode, mode);
            let info = client.list().unwrap().into_iter().find(|info| info.thread_id == thread).unwrap();
            assert_eq!(info.prompt_title.as_deref(), Some(group.prompt.as_str()));
        }
        assert!(failure_notice(&group).unwrap().contains("1 件に送信できませんでした"));
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn fanout_send_inherits_account_and_opens_local_comparison(cx: &mut gpui::TestAppContext) {
        const PROMPT: &str = "README を直す";
        let folder = tempfile::tempdir().unwrap();
        let cwd = folder.path().to_path_buf();
        let origin = ThreadId("h-fanout-source".into());
        event_replay::persist(&cwd, &ThreadEvent {
            thread_id: origin.clone(),
            seq: 1,
            at_ms: 1,
            event: AgentEvent::Started { native_session_id: "existing-claude".into(), model: "opus".into() },
        }, None).unwrap();
        event_replay::save_meta(&cwd, &ThreadMeta {
            side_session: false,
            account_profile: Some("work".into()),
            thread_id: origin.0.clone(),
            agent: "claude".into(),
            cwd: Some(cwd.to_string_lossy().into_owned()),
            location: Some(Location::Native),
            title: None,
            native_session_id: Some("existing-claude".into()),
            model: Some("opus".into()),
            parent: None,
        }).unwrap();
        let adapters = ["claude", "codex"].into_iter().map(|provider| {
            let mut script = FakeScript::new(format!("fake-{provider}"));
            script.provider_id = Some(provider.into());
            script.rules.push(FakeRule {
                text: PROMPT.into(),
                events: vec![AgentEvent::Item {
                    turn_id: "send".into(),
                    item_id: "reply".into(),
                    phase: ItemPhase::Completed,
                    kind: ItemKind::AgentMessage,
                    text: format!("{provider} の返答"),
                    exit_code: None,
                    outcome: None,
                }],
            });
            Arc::new(FakeAdapter::new(script)) as Arc<dyn hisyocode_core::agent::Adapter>
        }).collect();
        let local = crate::live::LocalAgent::new(adapters);
        let supervisor = local.supervisor_handle().unwrap();
        event_replay::persist_supervised(cwd.clone(), &supervisor);
        let (replied, replies) = std::sync::mpsc::channel();
        supervisor.subscribe(Arc::new(move |event| {
            if matches!(event.event, AgentEvent::Item { kind: ItemKind::AgentMessage, .. }) {
                let _ = replied.send(event.thread_id.clone());
            }
        }));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.load_phone_test_home(cwd.clone());
            root.live = LivePanel::new(Box::new(local));
            root.select_key(&ThreadKey(format!("claude/{}", origin.0)));
            root.composer.draft = PROMPT.into();
            root
        });
        let [first_key, second_key] = view.update(cx, |root, cx| {
            root.desktop_services = true;
            let targets = root.parsed_fanout_targets("claude:opus, codex");
            root.submit_fanout(targets, false).unwrap();
            let (_, work) = root.manual_jobs.pop_front().unwrap();
            work().unwrap()(root).unwrap();
            assert!(root.fanout_ui.select.is_some());
            assert_eq!(root.displayed_key(), Some(ThreadKey(format!("claude/{}", origin.0))));

            let replied: BTreeSet<_> = (0..2)
                .map(|_| replies.recv_timeout(Duration::from_secs(5)).unwrap().0)
                .collect();
            let entries = &root.fanout_ui.store.groups[0].entries;
            let keys = std::array::from_fn(|index| {
                let entry = &entries[index];
                let key = entry.key.clone().unwrap();
                let id = local_thread_id(&key);
                assert!(replied.contains(id));
                let (_, params, _) = supervisor.start_meta(&ThreadId(id.to_owned())).unwrap();
                assert_eq!(params.account_profile.as_deref(), (index == 0).then_some("work"));
                let session = session_list::load_thread(&cwd, id, Some(&supervisor)).unwrap();
                assert_eq!(ThreadKey::of(&session), key);
                assert!(latest_reply(&session).is_some());
                root.list.push(session);
                key
            });
            root.drive_fanout(cx);
            assert_eq!(root.displayed_key().as_ref(), Some(&keys[0]));
            assert!(root.fanout_ui.select.is_none());
            assert_eq!(root.fanout_ui.store.group_for_key(&keys[0]).unwrap().prompt, PROMPT);
            root.desktop_services = false;
            cx.notify();
            keys
        });
        cx.simulate_resize(gpui::size(px(1500.), px(960.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("fanout-compare-bar").is_some());
        click(cx, "fanout-chip-1");
        view.update(cx, |root, _| assert_eq!(root.displayed_key(), Some(second_key.clone())));
        click(cx, "fanout-open-comparison");
        assert!(cx.debug_bounds("fanout-compare-modal").is_some());
        let left = cx.debug_bounds("fanout-column-0").unwrap();
        let right = cx.debug_bounds("fanout-column-1").unwrap();
        assert!(left.origin.x < right.origin.x);
        view.update(cx, |root, cx| {
            let second = root.list.index_of(&second_key).unwrap();
            root.list.sessions[second].turns.clear();
            root.fanout_ui.diff = None;
            root.drive_fanout_comparison(cx);
            let cache = root.fanout_ui.diff.as_mut().unwrap();
            let rows = cache.job.take().unwrap().0.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            assert!(rows[0].reply.is_none());
            assert_eq!(rows[1].reply.as_deref(), Some("codex の返答"));
            cache.rows = rows;
        });
        click(cx, "fanout-diff-0");
        view.update(cx, |root, _| {
            assert!(!root.fanout_modal_open());
            assert_eq!(root.displayed_key(), Some(first_key));
            assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        });
    }

    #[test]
    fn fanout_pending_selection_yields_to_user_navigation() {
        let source = super::super::test_session("source", "元の会話", TurnStatus::Completed);
        let other = super::super::test_session("other", "別の会話", TurnStatus::Completed);
        let sent = super::super::test_session("sent", "送り先", TurnStatus::Completed);
        let source_key = ThreadKey::of(&source);
        let other_key = ThreadKey::of(&other);
        let sent_key = ThreadKey::of(&sent);
        let mut root = RootView::with_sessions(vec![source, other]);
        root.select_key(&source_key);
        root.fanout_ui.select = Some((root.selection_revision, sent_key, None));
        assert!(!root.finish_fanout_selection());
        root.select_key(&other_key);
        root.list.push(sent);
        assert!(root.finish_fanout_selection());
        assert!(root.fanout_ui.select.is_none());
        assert_eq!(root.displayed_key(), Some(other_key));
    }

    #[test]
    fn fanout_worktree_defaults_to_git_folders_including_subdirectories() {
        let folder = tempfile::tempdir().unwrap();
        let nested = folder.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let mut root = RootView::new();
        root.new_thread.open = true;
        root.new_thread.cwd = nested.to_string_lossy().into_owned();
        root.open_fanout_dialog();
        assert!(!root.fanout_ui.dialog.as_ref().unwrap().use_worktree);

        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(folder.path())
            .status().unwrap();
        assert!(status.success());
        root.open_fanout_dialog();
        assert!(root.fanout_ui.dialog.as_ref().unwrap().use_worktree);
    }

    #[gpui::test]
    fn fanout_comparison_columns_scroll_sideways_with_a_bar(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.fanout_ui.store.groups.push(FanoutGroup {
                id: "wide".into(), prompt: "直す".into(), created_at: 1, base_rev: None, source_cwd: "/work".into(),
                entries: (0..6).map(|index| FanoutEntry {
                    launch_computer: None, launch_route: None, key: None, provider: "claude".into(), model: None,
                    location: Location::Native, remote: None, cwd: "/work".into(), branch: None,
                    error: Some(format!("起動できませんでした {index}")),
                }).collect(),
            });
            root.fanout_ui.compare = Some("wide".into());
            root
        });
        cx.simulate_resize(gpui::size(px(1000.), px(700.)));
        crate::ui::scroll_tests::draw(cx);
        let columns = view.read_with(cx, |root, _| root.fanout_ui.columns_scroll.clone());
        let first = cx.debug_bounds("fanout-column-0").unwrap();
        crate::ui::scroll_tests::wheel(cx, first.center(), 0., -50.);
        assert_eq!(columns.offset().x, px(0.), "a vertical wheel does not move the columns");
        crate::ui::scroll_tests::wheel(cx, first.center(), -50., 0.);
        assert_eq!(cx.debug_bounds("fanout-column-0").unwrap().left(), first.left() - px(50.));
        crate::ui::scroll_tests::assert_bar_row_drags(cx, "fanout-columns-bar", "fanout-column-0", "fanout-column-5");
    }

    #[gpui::test]
    fn fanout_empty_draft_dialog_can_close_with_escape(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.live = LivePanel::fake(FakeScript::new("empty"));
            root
        });
        view.update(cx, |root, cx| {
            root.dispatch("thread.fanoutDialog").unwrap();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("fanout-dialog").is_some());
        click(cx, "fanout-submit");
        assert!(cx.debug_bounds("fanout-dialog").is_some());
        cx.simulate_keystrokes("escape");
        view.update(cx, |root, _| assert!(!root.fanout_modal_open()));
    }
}
