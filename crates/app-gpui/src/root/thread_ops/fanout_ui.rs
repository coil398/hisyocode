use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{AnyElement, ClickEvent, Context, MouseButton};
use hisyocode_core::{
    agent::{Availability, TurnOptions, location::{HostOs, windows_view}},
    providers::model_catalog::ModelCatalog,
    providers::multimodel::{self, FanoutEntry, FanoutGroup, FanoutStore, FanoutTarget, FanoutTargetsReq},
    git::project_git::{self, DiffScope, FileDiff},
    session::{PermissionMode, TurnItem},
};

use super::*;
use super::project_terminal::ProjectTarget;
use crate::{live::AgentClient, theme, ui};
use hisyocode_server::rpc::agent_rpc::RemoteDirectory;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::root) struct Destination {
    pub(in crate::root) location: Location,
    pub(in crate::root) remote: Option<String>,
}

struct FanoutDialog {
    target: FanoutTarget,
    targets: Vec<FanoutTarget>,
    use_worktree: bool,
}

#[derive(Default)]
pub(in crate::root) struct FanoutUi {
    dialog: Option<FanoutDialog>,
    compare: Option<String>,
    store: FanoutStore,
    load: Option<refresh::ThreadJob<FanoutStore>>,
    diff: Option<ComparisonCache>,
    select: Option<(u64, ThreadKey, Option<String>)>,
    columns_scroll: gpui::ScrollHandle,
}

impl FanoutUi {
    pub(in crate::root) fn launch_route(&self, key: &ThreadKey) -> Option<&hisyocode_core::text::links::Route> {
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
    remotes: BTreeMap<String, (Arc<dyn AgentClient>, String, hisyocode_core::text::links::Route)>,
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
                let declared = hisyocode_core::providers::mode_filter::declared_for(provider.as_str());
                let allowed = hisyocode_core::providers::mode_filter::allowed(declared.as_deref());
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
                        let prefix = match hisyocode_core::providers::provider_switch::agent_kind(&target.provider) {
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

    pub(in crate::root) fn fanout(&mut self) -> Result<(), String> {
        let targets = if self.fanout_models.trim().is_empty() {
            vec![self.fanout_default_target()]
        } else {
            self.parsed_fanout_targets(&self.fanout_models)
        };
        self.submit_fanout(
            targets,
            hisyocode_core::secretary::extra::get().auto_worktree && self.desktop_services,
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

    pub(in crate::root) fn open_fanout_dialog(&mut self) {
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

    pub(in crate::root) fn fanout_model_remote_id(&self) -> Option<&str> {
        self.fanout_ui.dialog.as_ref()?.target.remote.as_deref()
    }

    pub(in crate::root) fn fanout_modal_open(&self) -> bool {
        self.fanout_ui.dialog.is_some() || self.fanout_ui.compare.is_some()
    }

    pub(in crate::root) fn close_fanout_modal(&mut self) {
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
            default.remote.is_none() && hisyocode_core::providers::account_profiles::supported(&default.provider);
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

    pub(in crate::root) fn start_fanout_store(&mut self, home: &Path) {
        let path = FanoutStore::path(home);
        self.fanout_ui.load = refresh::ThreadJob::spawn("fanout.load", move || FanoutStore::load(&path))
            .map_err(|error| {
                self.report_fanout_notice(Some(format!("比較グループを読み込めませんでした。{error}")))
            })
            .ok();
    }

    pub(in crate::root) fn drive_fanout(&mut self, cx: &mut Context<Self>) {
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

    pub(in crate::root) fn open_fanout_comparison(&mut self) -> Result<(), String> {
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
    pub(in crate::root) fn fanout_catalog(&self, at: &Destination) -> &ModelCatalog {
        at.remote
            .as_ref()
            .and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id))
            .map_or(&self.models, |panel| &panel.models)
    }

    pub(in crate::root) fn fanout_providers(&self, at: &Destination) -> Vec<String> {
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
                && entry.state != hisyocode_core::providers::model_catalog::ModelState::Loading
            {
                let id = entry.provider.to_ascii_lowercase();
                ids.insert(if id == "antigravity" { "agy".into() } else { id });
            }
        }
        ids.into_iter().collect()
    }

    pub(in crate::root) fn fanout_locations(&self) -> Vec<Destination> {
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

    pub(in crate::root) fn fanout_location_label(&self, location: &Location, remote: Option<&str>) -> String {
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

    pub(in crate::root) fn render_fanout_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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
        launch: Option<(&str, &hisyocode_core::text::links::Route)>,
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

    pub(in crate::root) fn render_fanout_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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

    pub(in crate::root) fn render_fanout_comparison(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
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
mod tests;
