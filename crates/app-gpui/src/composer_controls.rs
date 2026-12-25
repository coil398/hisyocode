//! 入力欄のポップオーバーと、最初の送信まで実プロセスを持たない新規スレッド。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{ScrollHandle, ScrollStrategy, UniformListScrollHandle};
use hisyocode_core::agent::{Availability, CodexSpeed, StartParams};
use hisyocode_core::model_catalog::Model;
use hisyocode_core::model_prefs::FavoriteModel;
use hisyocode_core::session::PermissionMode;
use hisyocode_core::workspaces::same_folder;

use super::*;

#[path = "composer_controls_view.rs"]
mod view;
#[path = "folder_browser.rs"]
mod folder_browser;

pub(super) use view::permission_icon;

use folder_browser::FolderBrowser;

pub(super) fn live_model_options(provider: &str) -> bool {
    matches!(provider, "codex" | "claude" | "opencode" | "agy" | "grok" | "cursor" | "devin" | "deepseek")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerMenu {
    Model,
    Approval,
    Actions,
    Overflow,
    Folder,
    WorkspaceFolders,
    Project,
    Location,
    Stashes,
}

#[derive(Default)]
pub(super) struct FreshThread {
    pub(super) account_profile: Option<String>,
    pub(super) provider_accounts: BTreeMap<String, Option<String>>,
    link_provider: bool,
    link_model: bool,
    pub(super) open: bool,
    pub(super) plan_mode: bool,
    pub(super) cwd: String,
    pub(super) workspace: Option<u64>,
    pub(super) project: Option<hisyocode_core::work_split::UuidString>,
    /// 調整役がいないプロジェクトで、普通のスレッドを選んだ。
    pub(super) ordinary: bool,
    pub(super) provider: Option<ProviderId>,
    pub(super) location: Location,
    pub(super) remote: Option<String>,
    pub(super) previous_composer: Option<Composer>,
    empty_initialized: bool,
    pub(super) waiting_default_permission: bool,
    pub(super) permission_overridden: bool,
    pub(super) worktree: Option<bool>,
    pub(super) worktree_base: Option<String>,
    pub(super) worktree_branch: Option<String>,
}

pub(super) struct FreshFollowup {
    draft: PromptStash,
    text: String,
    images: Vec<PathBuf>,
    at_ms: u64,
}

#[derive(Clone)]
struct FreshLaunchRequest {
    provider: ProviderId,
    params: StartParams,
    worktree: Option<FreshWorktree>,
    checkpoint_folders: super::CheckpointFolders,
    started: bool,
}

#[derive(Clone)]
enum FreshWorktree {
    Create { project: hisyocode_core::terminal::ProjectDirectory, branch: Option<String>, base: Option<String> },
    RetrySetup { source: hisyocode_core::terminal::ProjectDirectory, main_repo: hisyocode_core::terminal::ProjectDirectory, worktree_root: hisyocode_core::terminal::ProjectDirectory, action_target: hisyocode_core::terminal::ProjectDirectory },
}

pub(super) struct FreshLaunch {
    pub(super) preview: Session,
    pub(super) project: Option<hisyocode_core::work_split::UuidString>,
    pub(super) workspace: Option<u64>,
    coordinator: bool,
    state: FreshLaunchState,
}

enum FreshLaunchState {
    Starting,
    Sent,
    Failed {
        error: String,
        setup_failure: Option<hisyocode_core::worktrees::WorktreeSetupFailure>,
        draft: Option<PromptStash>,
        request: Box<FreshLaunchRequest>,
    },
}

impl FreshLaunch {
    pub(super) fn starting_coordinator(&self, project: &hisyocode_core::work_split::UuidString) -> bool {
        self.coordinator && self.project.as_ref() == Some(project) && matches!(self.state, FreshLaunchState::Starting)
    }

    pub(super) fn sent(&self) -> bool {
        matches!(self.state, FreshLaunchState::Sent)
    }

    pub(super) fn history_ready(&self, session: &Session) -> bool {
        session.turns.iter().flat_map(|turn| &turn.items)
            .any(|item| matches!(item, TurnItem::UserMessage { .. } | TurnItem::Attachment { .. }))
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ProviderTab {
    id: ProviderId,
    disabled: Option<String>,
    missing: bool,
    in_scope: bool,
}

#[derive(Clone)]
pub(super) struct ModelRow {
    provider: ProviderId,
    model: Model,
    favorite: bool,
    recent_rank: Option<usize>,
    recent_order_rank: Option<usize>,
}

#[derive(Clone)]
enum PickerRow {
    Group(String, bool, usize),
    Model(ModelRow),
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum PickerFocus {
    #[default]
    Search,
    Providers,
    Effort,
    Permissions,
}

#[derive(Default)]
pub(super) struct Picker {
    account_profiles: BTreeMap<String, Vec<String>>,
    presets: Vec<hisyocode_core::presets::Preset>,
    account_target: Option<AccountTarget>,
    /// Display names per provider, keyed by folder name ("" is the default account).
    account_labels: BTreeMap<String, BTreeMap<String, String>>,
    account_job: Option<gpui::Task<()>>,
    thread_account: Option<ThreadAccount>,
    account_switches: std::collections::HashMap<ThreadId, AccountSwitch>,
    tab: Option<ProviderId>,
    favorites: bool,
    location_open: bool,
    pub(super) query: String,
    pub(super) selected_all: bool,
    highlight: Option<usize>,
    expanded: BTreeSet<String>,
    focus: PickerFocus,
    effort_highlight: usize,
    permission_highlight: usize,
    slash_permission: Option<(ThreadKey, ProviderId, PermissionMode)>,
    scroll: UniformListScrollHandle,
    folder: FolderBrowser,
    workspace_folder_scroll: ScrollHandle,
    auto_favorites: bool,
    recent: bool,
    recent_order: Vec<FavoriteModel>,
    recent_order_loaded: bool,
    focus_effort_pending: bool,
    model_source: Option<ModelRowsSource>,
    input_generation: u64,
    model_job: Option<gpui::Task<()>>,
    rows: Arc<Vec<PickerRow>>,
    rows_list: Option<ShownModelList>,
    model_catalog: Option<(Option<String>, u64, Arc<ModelCatalog>)>,
}

/// Where the picker lists accounts. `session` is set for an existing local thread.
#[derive(Clone, PartialEq, Eq)]
struct AccountTarget {
    location: Location,
    session: Option<String>,
}

/// A running account change. The last account picked meanwhile runs after it.
struct AccountSwitch {
    target: Option<String>,
    next: Option<Option<String>>,
}

/// The saved account of the selected thread, read off the UI thread.
#[derive(Clone)]
struct ThreadAccount {
    thread: ThreadId,
    provider: ProviderId,
    location: Location,
    cwd: PathBuf,
    native_id: String,
    current: Option<String>,
}

#[derive(Default, PartialEq, Eq)]
struct ModelFilter {
    location: Location,
    remote: Option<String>,
    tabs: Vec<ProviderTab>,
    tab: Option<ProviderId>,
    favorites: bool,
    auto_favorites: bool,
    recent: bool,
    recent_order: Vec<FavoriteModel>,
    query: String,
    expanded: BTreeSet<String>,
}

/// モデルの行を並べている一覧。同じ一覧のうちは、計算し直しの間も前の行を見せる。
#[derive(PartialEq)]
struct ShownModelList {
    target: super::file_preview::FileTabScope,
    location: Location,
    remote: Option<String>,
    tab: Option<ProviderId>,
    favorites: bool,
    recent: bool,
}

struct ModelRowsSource {
    target: super::file_preview::FileTabScope,
    revision: u64,
    input_generation: u64,
    prefs: Arc<ModelPrefs>,
    filter: ModelFilter,
}

impl PartialEq for ModelRowsSource {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target && self.revision == other.revision
            && self.input_generation == other.input_generation && Arc::ptr_eq(&self.prefs, &other.prefs) && self.filter == other.filter
    }
}

impl ModelFilter {
    fn visible_models(&self, catalog: &ModelCatalog, tab: &ProviderTab, prefs: &ModelPrefs) -> Vec<ModelRow> {
        if tab.disabled.is_some() {
            return Vec::new();
        }
        let target = |id: &str| FavoriteModel {
            remote: self.remote.clone(),
            location: self.location.clone(),
            provider: tab.id.clone(),
            model: id.to_owned(),
        };
        let mut seen = BTreeSet::new();
        catalog.get(tab.id.as_str(), &self.location).into_iter()
            .flat_map(|entry| &entry.models)
            .filter(|model| {
                !prefs.is_catalog_model_hidden(model, target) && seen.insert(&model.id)
            })
            .map(|model| ModelRow {
                provider: tab.id.clone(),
                model: model.clone(),
                favorite: prefs.favorites.contains(&target(&model.id)),
                recent_rank: prefs.recent.iter().position(|item| item == &target(&model.id)),
                recent_order_rank: self.recent_order.iter().position(|item| item == &target(&model.id)),
            })
            .collect()
    }

    fn rows(&self, catalog: &ModelCatalog, prefs: &ModelPrefs) -> (bool, Vec<PickerRow>) {
        let _span = hisyocode_core::dlog::slow("composer.model_picker.rows");
        let visible = |tab| self.visible_models(catalog, tab, prefs);
        let favorites = self.favorites || (self.auto_favorites && !prefs.favorites.is_empty()
            && self.tabs.iter().any(|tab| visible(tab).iter().any(|row| row.favorite)));
        if !self.query.trim().is_empty() {
            let models = self.tabs.iter().flat_map(visible).collect();
            let rows = ranked_models(models, &self.query).into_iter().map(PickerRow::Model).collect();
            return (favorites, rows);
        }
        if favorites {
            let rows = self.tabs.iter().flat_map(visible).filter(|row| row.favorite)
                .map(PickerRow::Model).collect();
            return (favorites, rows);
        }
        if self.recent {
            let mut rows: Vec<_> = self.tabs.iter().flat_map(visible).filter(|row| row.recent_order_rank.is_some()).collect();
            rows.sort_by_key(|row| row.recent_order_rank.unwrap_or(usize::MAX));
            return (favorites, rows.into_iter().map(PickerRow::Model).collect());
        }
        let Some(tab) = self.tabs.iter().find(|entry| Some(&entry.id) == self.tab.as_ref()) else {
            return (favorites, Vec::new());
        };
        let mut rows = visible(tab);
        rows.sort_by_key(|row| (!row.favorite, row.recent_order_rank.unwrap_or(usize::MAX)));
        let mut groups: Vec<(String, Vec<ModelRow>)> = Vec::new();
        let mut ungrouped = Vec::new();
        for row in rows {
            if let Some(group) = model_group(&row.model, &row.provider).filter(|_| !row.favorite && row.recent_order_rank.is_none()) {
                if let Some((_, models)) = groups.iter_mut().find(|(name, _)| name == group) {
                    models.push(row);
                } else {
                    groups.push((group.to_string(), vec![row]));
                }
            } else {
                ungrouped.push(PickerRow::Model(row));
            }
        }
        for (name, models) in groups {
            let expanded = self.expanded.contains(&name);
            ungrouped.push(PickerRow::Group(name, expanded, models.len()));
            if expanded {
                ungrouped.extend(models.into_iter().map(PickerRow::Model));
            }
        }
        (favorites, ungrouped)
    }
}

fn provider_disabled(
    available: bool,
    enabled: bool,
    locked: Option<&ProviderId>,
    id: &ProviderId,
) -> Option<&'static str> {
    if locked.is_some_and(|active| active != id) {
        Some("プロバイダーの変更は新規スレッドで")
    } else if !enabled {
        Some("このフォルダでは無効")
    } else if !available {
        Some("利用できません")
    } else {
        None
    }
}

fn model_matches(model: &Model, id: &str) -> bool {
    model.matches_id(id)
}

fn model_group<'a>(model: &'a Model, provider: &ProviderId) -> Option<&'a str> {
    model.group.as_deref().or_else(|| {
        if provider.as_str() == "opencode" {
            return model.id.split_once('/').map(|(group, _)| group);
        }
        None
    })
}

// 検索語ごとに、名前・バックエンド・プロバイダー・ID のどれかに当たるかで点を付ける。
fn search_score(row: &ModelRow, query: &str) -> Option<i32> {
    let name = row.model.name.to_lowercase();
    if query == name.split_whitespace().collect::<Vec<_>>().join(" ") {
        return Some(-1000);
    }
    let provider = row.provider.as_str();
    let backend = model_group(&row.model, &row.provider);
    let mut fields = vec![name.clone()];
    fields.extend(backend.map(str::to_lowercase));
    fields.extend([
        provider.to_lowercase(),
        crate::live::provider_label(provider).to_lowercase(),
        format!("{name} {} {provider}", backend.unwrap_or("")),
        row.model.id.to_lowercase(),
    ]);
    fields.extend(row.model.resolved_id.as_deref().map(str::to_lowercase));
    let mut total = 1;
    for word in query.split_whitespace() {
        let score = fields
            .iter()
            .enumerate()
            .filter_map(|(index, field)| {
                let rank = if field == word {
                    0
                } else if field.starts_with(word) {
                    2
                } else if field
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|part| part.starts_with(word))
                {
                    4
                } else if field.contains(word) {
                    6
                } else if word.chars().count() >= 3 {
                    let mut chars = field.chars();
                    if !word.chars().all(|ch| chars.any(|value| value == ch)) {
                        return None;
                    }
                    100
                } else {
                    return None;
                };
                Some(index as i32 * 10 + rank)
            })
            .min()?;
        total += score;
    }
    Some(total)
}

fn ranked_models(rows: Vec<ModelRow>, query: &str) -> Vec<ModelRow> {
    let query = query
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if query.is_empty() {
        return rows;
    }
    let mut matches: Vec<_> = rows
        .into_iter()
        .filter_map(|row| Some((search_score(&row, &query)?, row)))
        .collect();
    matches.sort_by_key(|(score, row)| (
        *score,
        if row.favorite { 0 } else if row.recent_order_rank.is_some() { 1 } else { 2 },
        row.recent_order_rank.unwrap_or(usize::MAX),
    ));
    matches.into_iter().map(|(_, row)| row).collect()
}

pub(super) fn ranked_catalog_models(
    catalog: &ModelCatalog,
    location: &Location,
    provider: &ProviderId,
    prefs: &ModelPrefs,
    query: &str,
) -> Vec<Model> {
    let filter = ModelFilter { location: location.clone(), ..Default::default() };
    let tab = ProviderTab { id: provider.clone(), disabled: None, missing: false, in_scope: true };
    ranked_models(filter.visible_models(catalog, &tab, prefs), query)
        .into_iter().map(|row| row.model).collect()
}

fn jump_row(rows: &[PickerRow], number: usize) -> Option<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| matches!(row, PickerRow::Model(_)))
        .nth(number.checked_sub(1)?)
        .map(|(index, _)| index)
}

fn adjacent_provider(
    tabs: &[ProviderTab],
    current: Option<&ProviderId>,
    forward: bool,
) -> Option<ProviderId> {
    let tabs: Vec<_> = std::iter::once(None)
        .chain(
            tabs.iter()
                .filter(|tab| tab.disabled.is_none())
                .map(|tab| Some(&tab.id)),
        )
        .collect();
    let index = tabs.iter().position(|tab| *tab == current);
    let len = tabs.len();
    let next = index.map_or(if forward { 0 } else { len - 1 }, |index| {
        (index + if forward { 1 } else { len - 1 }) % len
    });
    tabs[next].cloned()
}

#[derive(PartialEq, Eq)]
pub(super) struct AttachmentTarget {
    scope: super::file_preview::FileTabScope,
    location: Location,
    remote: Option<String>,
    epoch: u64,
    queue_edit: Option<String>,
}

#[derive(Default)]
pub(super) struct AttachmentJobs {
    target: Option<AttachmentTarget>,
    next_id: u64,
    pending: std::collections::VecDeque<(u64, Option<AttachmentResult>)>,
    deferred_send: Option<(&'static str, String, Option<super::conversation_windows::ApprovalTarget>)>,
}

#[derive(Default)]
struct AttachmentResult {
    attachments: Vec<Attachment>,
    error: Option<String>,
    clear_error: bool,
    /// 失敗したときに入力欄へ入れる文。
    insert_on_error: Option<String>,
    #[cfg(windows)]
    fallback: Option<(String, String)>,
}

impl AttachmentResult {
    fn picker_error(error: impl std::fmt::Display) -> Self {
        Self { error: Some(format!("ファイルを選べませんでした\n{error}")), ..Self::default() }
    }
}

impl AttachmentJobs {
    pub(super) fn has_deferred_send(&self) -> bool {
        self.deferred_send.is_some()
    }

    fn reset(&mut self) {
        self.target = None;
        self.pending.clear();
        self.deferred_send = None;
    }

    fn begin(&mut self, target: AttachmentTarget) -> u64 {
        if self.target.as_ref() != Some(&target) {
            self.reset();
            self.target = Some(target);
        }
        self.next_id += 1;
        self.pending.push_back((self.next_id, None));
        self.next_id
    }

    fn finish(&mut self, id: u64, target: &AttachmentTarget, result: AttachmentResult) -> Vec<AttachmentResult> {
        if self.target.as_ref() != Some(target) {
            return Vec::new();
        }
        let Some((_, slot)) = self.pending.iter_mut().find(|(pending, _)| *pending == id) else {
            return Vec::new();
        };
        *slot = Some(result);
        let mut ready = Vec::new();
        while self.pending.front().is_some_and(|(_, slot)| slot.is_some()) {
            if let Some((_, Some(result))) = self.pending.pop_front() {
                ready.push(result);
            }
        }
        ready
    }
}

impl RootView {
    pub(super) fn attachment_target(&self) -> AttachmentTarget {
        AttachmentTarget {
            scope: self.file_tab_scope(),
            location: self.composer_location(),
            remote: self.composer_remote().map(|remote| remote.remote.id.clone()),
            epoch: self.composer.attachment_epoch,
            queue_edit: self.queue_editing.as_ref().map(|edit| edit.id.clone()),
        }
    }

    pub(super) fn sync_composer_attachments(&mut self) {
        if self.attachment_jobs.target.is_some()
            && self.attachment_jobs.target.as_ref() != Some(&self.attachment_target())
        {
            self.attachment_jobs.reset();
        }
    }

    pub(super) fn defer_send_for_attachments(&mut self, command: &'static str) -> bool {
        self.defer_send_for_attachments_to(command, None)
    }

    pub(super) fn defer_send_for_attachments_to(
        &mut self, command: &'static str, target: Option<super::conversation_windows::ApprovalTarget>,
    ) -> bool {
        self.sync_composer_attachments();
        if self.attachment_jobs.pending.is_empty() {
            return false;
        }
        self.attachment_jobs.deferred_send = Some((command, self.composer.draft.clone(), target));
        true
    }

    fn apply_attachment_job(&mut self, id: u64, result: AttachmentResult) {
        let target = self.attachment_target();
        for result in self.attachment_jobs.finish(id, &target, result) {
            let AttachmentResult { attachments, error, clear_error, insert_on_error, #[cfg(windows)] fallback } = result;
            for attachment in attachments {
                self.composer.apply_attachment(attachment);
            }
            if error.is_some() {
                self.attachment_jobs.deferred_send = None;
                if let Some(text) = insert_on_error {
                    self.insert_input(InputField::Composer, &text);
                }
            }
            if error.is_some() || clear_error {
                self.last_error = error;
            }
            #[cfg(windows)]
            if let Some((_, text)) = fallback.filter(|(draft, _)| *draft == self.composer.draft) {
                self.paste_composer_text(&text);
            }
        }
        if self.attachment_jobs.pending.is_empty() {
            self.attachment_jobs.target = None;
            if let Some((command, _, target)) = self.attachment_jobs.deferred_send.take()
                .filter(|(_, draft, _)| *draft == self.composer.draft)
            {
                if self.companion.is_some() {
                    self.queue_companion_send(target);
                } else {
                    let _ = self.dispatch(command);
                }
            }
        }
    }

    fn check_attachment_paths(paths: Vec<PathBuf>, images_supported: bool, dropped: bool) -> AttachmentResult {
        let _span = hisyocode_core::dlog::slow("composer.attach.paths");
        let mut result = AttachmentResult { clear_error: dropped, ..Default::default() };
        for path in paths.iter() {
            match Attachment::read(path, images_supported) {
                Ok(attachment) => result.attachments.push(attachment),
                Err(error) => result.error = Some(error),
            }
        }
        result
    }

    pub(crate) fn attach_dropped_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let paths = paths.to_vec();
        let images_supported = self.composer_supports_images();
        self.schedule_attachment(cx, move || Self::check_attachment_paths(paths, images_supported, true));
    }

    #[cfg(test)]
    pub(super) fn hold_test_attachment(&mut self, attachment: Attachment) -> impl FnOnce(&mut Self) {
        let id = self.attachment_jobs.begin(self.attachment_target());
        move |root| root.apply_attachment_job(id, AttachmentResult {
            attachments: vec![attachment],
            ..Default::default()
        })
    }

    pub(super) fn attach_recording(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.schedule_attachment(cx, move || {
            let result = Self::check_attachment_paths(vec![path.clone()], true, false);
            if result.attachments.is_empty() {
                let _ = std::fs::remove_file(&path);
            }
            result
        });
    }

    fn schedule_attachment(
        &mut self, cx: &mut Context<Self>, work: impl FnOnce() -> AttachmentResult + Send + 'static,
    ) {
        let target = self.attachment_target();
        let id = self.attachment_jobs.begin(target);
        cx.spawn(async move |root, cx| {
            let result = cx.background_executor().spawn(async move { work() }).await;
            let _ = root.update(cx, |root, cx| {
                root.apply_attachment_job(id, result);
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn attach_clipboard_image(&mut self, image: gpui::Image, cx: &mut Context<Self>) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let supported = self.composer_supports_images();
        self.schedule_attachment(cx, move || {
            match Attachment::save_image(&home, image.format, image.bytes, supported) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult { error: Some(error), ..Default::default() },
            }
        });
    }

    /// 貼り付けた Issue・PR の URL の件名と本文を読み、文字ファイルにして添える。読めなければ URL を文のまま入れる。
    pub(super) fn attach_link(&mut self, url: String, cx: &mut Context<Self>) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let cwd = self.active_cwd().unwrap_or_else(|| home.clone());
        let project = hisyocode_core::terminal::ProjectDirectory::new(&cwd, self.composer_location());
        self.schedule_attachment(cx, move || {
            let read = project.and_then(|project| hisyocode_core::github::read_link(&project, &url));
            match read.and_then(|link| Attachment::save_text(&home, &format!("{}.md", link.label), &link.text)) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult {
                    error: Some(format!("Issue・PR を読み込めませんでした\n{error}")),
                    insert_on_error: Some(url),
                    ..Default::default()
                },
            }
        });
    }

    /// 長い貼り付けを文字ファイルにして添える。
    pub(super) fn attach_pasted_text(&mut self, text: String, cx: &mut Context<Self>) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.schedule_attachment(cx, move || {
            match Attachment::save_text(&home, "貼り付け.txt", &text) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult { error: Some(error), insert_on_error: Some(text), ..Default::default() },
            }
        });
    }

    #[cfg(windows)]
    pub(super) fn attach_windows_clipboard_image(
        &mut self, raw: crate::windows_clipboard::RawImage, fallback: Option<String>, cx: &mut Context<Self>,
    ) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let supported = self.composer_supports_images();
        let draft = self.composer.draft.clone();
        self.schedule_attachment(cx, move || {
            let Some(bytes) = raw.into_png() else {
                return AttachmentResult { fallback: fallback.map(|text| (draft, text)), ..Default::default() };
            };
            match Attachment::save_image(&home, gpui::ImageFormat::Png, bytes, supported) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult { error: Some(error), ..Default::default() },
            }
        });
    }
}

impl RootView {
    pub(super) fn empty_composer(&self) -> bool {
        !self.new_thread.open
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
            && self.displayed_key().is_none()
            && self.live.selected_thread().is_none()
    }

    pub(super) fn new_composer(&self) -> bool { self.new_thread.open || self.empty_composer() }

    pub(super) fn sync_empty_composer(&mut self) {
        if self.empty_composer() {
            if !self.new_thread.empty_initialized { self.prepare_fresh_context(false); }
        } else {
            self.new_thread.empty_initialized = false;
        }
        if self.new_thread.waiting_default_permission {
            if let Some(permission) = self.frame_data().default_permission.clone() {
                self.new_thread.waiting_default_permission = false;
                if self.new_thread.remote.is_none()
                    && !self.new_thread.permission_overridden
                    && !self.restore_last_permission()
                    && self.composer_permissions().contains(&permission)
                {
                    self.composer.permission = permission;
                }
            }
        }
    }

    fn fresh_remote(&self) -> Option<&RemotePanel> {
        let id = self.new_thread.remote.as_deref()?;
        self.remotes.iter().find(|remote| remote.remote.id == id)
    }

    pub(crate) fn composer_remote(&self) -> Option<&RemotePanel> {
        if self.new_composer() {
            self.fresh_remote()
        } else {
            self.selected_remote().map(|(remote, _)| remote)
        }
    }

    pub(crate) fn composer_model_remote_id(&self) -> Option<&str> {
        if self.composer_menu != Some(ComposerMenu::Model) {
            return None;
        }
        self.composer_remote()
            .map(|remote| remote.remote.id.as_str())
    }

    pub(crate) fn thread_provider_location(&self) -> Option<(ProviderId, Location)> {
        if let Some((remote, id)) = self.selected_remote() {
            return remote
                .panel
                .thread_info(id.as_str())
                .map(|thread| (thread.provider.clone(), thread.location.clone()));
        }
        if let Some(session) = self.list.selected_session() {
            let location = self.live.session_location(self.active_switch_session(session));
            if let Some(pending) = self.pending_provider_switch() {
                return Some((ProviderId(pending.provider.clone()), location));
            }
            if let Some(thread) = self.live.thread_info(self.active_switch_thread_id(session)) {
                return Some((thread.provider.clone(), thread.location.clone()));
            }
            let key = ThreadKey::of(session);
            let provider = self.provider_switch.store.active_segment(&key)
                .filter(|segment| segment.key != key)
                .map_or_else(|| session.agent.runtime_name().to_owned(), |segment| segment.provider.clone());
            return Some((ProviderId(provider), location));
        }
        self.live
            .selected_thread()
            .map(|thread| (thread.provider.clone(), thread.location.clone()))
    }

    pub(crate) fn composer_location(&self) -> Location {
        if self.new_composer() {
            if let Some(workspace) = self.current_workspace() {
                return workspace.location.clone();
            }
            return self.new_thread.location.clone();
        }
        self.thread_provider_location()
            .map_or(Location::Native, |(_, location)| location)
    }

    pub(super) fn composer_location_label(&self) -> String {
        let location = self.composer_location();
        self.composer_remote().map_or_else(
            || crate::live::location_label(&location),
            |remote| remote.destination_label(&location, self.fill.prefs.language),
        )
    }

    fn composer_provider_tabs(&self) -> Vec<ProviderTab> {
        let remote = self.composer_remote();
        let panel = remote.map_or(&self.live, |remote| &remote.panel);
        let lock = (!self.new_composer() && !self.can_switch_provider())
            .then(|| self.thread_provider_location())
            .flatten()
            .map(|(provider, _)| provider);
        let project = project_label_path(&self.new_thread.cwd);
        let mut ids: Vec<_> = hisyocode_core::provider_status::providers()
            .map(|(name, kind)| {
                use hisyocode_core::provider_login::ProviderLogin;
                ProviderId(match kind {
                    ProviderLogin::Agy => "agy".into(),
                    ProviderLogin::Sakana => "sakana".into(),
                    _ => name.to_ascii_lowercase(),
                })
            })
            .collect();
        for provider in &panel.providers {
            if !ids.contains(&provider.id) {
                ids.push(provider.id.clone());
            }
        }
        if let Some(id) = &lock {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        let mut tabs: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let location = self.composer_location();
                let catalog = self.composer_catalog().get(id.as_str(), &location);
                let missing = catalog.is_some_and(|entry| entry.failure.as_deref() == Some("not_installed"));
                let available = remote.is_none_or(RemotePanel::connected) && !missing && (
                    catalog.is_some_and(|entry| entry.state != model_catalog::ModelState::Loading
                        && entry.failure.as_deref() != Some("location"))
                    || panel.providers.iter().any(|provider| {
                        if provider.id != id { return false; }
                        let Availability::Ready { version } = &provider.availability else { return false; };
                        match &location {
                            Location::Native => !version.starts_with("wsl:"),
                            Location::Wsl { distro } => version.strip_prefix("wsl:") == Some(distro),
                        }
                    })
                );
                let enabled = !self.new_composer()
                    || remote.is_some()
                    || project.is_empty()
                    || self.providers.is_enabled(&project, id.as_str());
                let disabled = if missing {
                    catalog.and_then(|entry| entry.failure_label())
                } else {
                    provider_disabled(available, enabled, lock.as_ref(), &id).map(str::to_owned)
                };
                let in_scope = enabled && !missing && lock.as_ref().is_none_or(|active| active == &id);
                ProviderTab { id, disabled, missing, in_scope }
            })
            .collect();
        tabs.sort_by_key(|tab| (tab.missing, tab.disabled.is_some()));
        tabs
    }

    pub(crate) fn composer_provider(&self) -> Option<ProviderId> {
        if !self.new_composer() {
            return self
                .thread_provider_location()
                .map(|(provider, _)| provider);
        }
        let tabs = self.composer_provider_tabs();
        let selected = tabs.iter().find(|tab| {
            tab.disabled.is_none() && Some(&tab.id) == self.new_thread.provider.as_ref()
        });
        let named_account = self.new_thread.account_profile.is_some()
            && self.new_thread.provider.as_ref().is_some_and(|id| hisyocode_core::account_profiles::supported(id.as_str()))
            && self.new_thread.remote.is_none();
        if named_account || self.new_thread.link_provider || (self.new_thread.provider.is_some() && self.composer.model.is_some()) {
            return selected.map(|tab| tab.id.clone());
        }
        selected
            .or_else(|| tabs.iter().find(|tab| tab.disabled.is_none()))
            .map(|tab| tab.id.clone())
    }

    pub(crate) fn composer_supports_images(&self) -> bool {
        if self.displaying_hermes() || self.displaying_web_plugin() { return false; }
        let panel = self.composer_remote().map_or(&self.live, |remote| &remote.panel);
        if !self.new_composer() && self.pending_provider_switch().is_none() {
            let thread = if let Some((_, id)) = self.selected_remote() {
                panel.thread_info(id.as_str())
            } else if let Some(session) = self.list.selected_session() {
                panel.thread_info(self.active_switch_thread_id(session))
            } else {
                panel.selected_thread()
            };
            if let Some(thread) = thread.filter(|thread| !thread.status.is_exited()) {
                return thread.supports_images;
            }
        }
        self.composer_provider().is_some_and(|id| {
            panel.providers.iter().any(|provider| provider.id == id && provider.capabilities.images)
        })
    }

    pub(super) fn composer_images(&self) -> Result<Vec<std::path::PathBuf>, String> {
        let images = self.composer.image_paths();
        if !images.is_empty() && !self.composer_supports_images() {
            return Err(hisyocode_core::agent::IMAGE_UNSUPPORTED.into());
        }
        Ok(images)
    }

    fn composer_catalog(&self) -> &ModelCatalog {
        self.composer_remote()
            .map_or(&self.models, |remote| &remote.models)
    }

    fn live_model_options_supported(&self) -> bool {
        self.thread_provider_location().is_some_and(|(id, _)| live_model_options(id.as_str()))
    }

    pub(super) fn composer_turn_options(&self) -> TurnOptions {
        let Some(key) = self.displayed_key() else { return TurnOptions::default(); };
        self.thread_turn_options(&key)
    }

    /// スレッドに送るときのオプション。承認方法はスレッドに保存した値を使う。
    pub(super) fn thread_turn_options(&self, key: &ThreadKey) -> TurnOptions {
        let plan_mode = self.plan_mode_for_thread(key)
            .or_else(|| self.turn_options.get(key).and_then(|options| options.plan_mode));
        let key = self.active_switch_key(key);
        let mut options = self.turn_options.get(key).cloned().unwrap_or_default();
        options.plan_mode = plan_mode;
        if let Some(meta) = self.sidebar.store.threads.get(key) {
            if !self.turn_options.contains_key(key) {
                options.model = meta.model_override.clone();
                options.effort = meta.effort.clone();
            }
            if key.0.starts_with("codex/") || self.sidebar_session(key).is_some_and(|s| s.agent.runtime_name() == "codex") {
                options.service_tier = meta.service_tier;
            }
            options.ultracode = options.ultracode.or(meta.ultracode);
        }
        if let Some(mode) = self.saved_thread_permission(key) {
            options.permission_mode = Some(mode);
        } else if options.permission_mode.is_none() {
            if self.list.index_of(key).and_then(|index| self.list.sessions.get(index))
                .is_some_and(|session| self.session_permission(session) == PermissionMode::Auto)
            {
                options.permission_mode = Some(PermissionMode::Auto);
            }
        }
        // 手元の Claude だけ。接続先の PC はその PC の設定で起動する。
        if key.0.starts_with("claude/") {
            options.auto_compact = Some(self.fill.prefs.claude_auto_compact);
        }
        options
    }

    pub(crate) fn current_model_id(&self) -> Option<String> {
        if self.new_composer() {
            return self.composer.model.clone();
        }
        if let Some(pending) = self.pending_provider_switch() {
            return pending.model.clone();
        }
        self.composer_turn_options().model.or_else(|| {
            if let Some((remote, thread)) = self.selected_remote() {
                return remote
                    .session(thread)
                    .and_then(|session| session.model.model.clone());
            }
            let session = self.list.selected_session()?;
            let active = self.active_switch_session(session);
            if std::ptr::eq(active, session) {
                let key = ThreadKey::of(session);
                if let Some(segment) = self.provider_switch.store.active_segment(&key).filter(|segment| segment.key != key) {
                    return segment.model.clone();
                }
            }
            active.model.model.clone()
        })
    }

    pub(super) fn current_model(&self) -> Option<&Model> {
        let provider = self.composer_provider()?;
        let entry = self
            .composer_catalog()
            .get(provider.as_str(), &self.composer_location())?;
        match self.current_model_id() {
            Some(id) => entry.models.iter().find(|model| model_matches(model, &id)),
            None => entry.models.iter().find(|model| model.is_default),
        }
    }

    pub(super) fn current_model_label(&self) -> Option<String> {
        if let Some(id) = self.current_model_id() {
            return Some(match self.composer_provider() {
                Some(provider) => self.composer_catalog().display_name(provider.as_str(), &self.composer_location(), &id).to_owned(),
                None => id,
            });
        }
        self.current_model().map(|model| model.display_name().to_owned())
    }

    fn effort_levels(&self) -> &[String] {
        self.current_model().map_or(&[], |model| model.efforts.as_slice())
    }

    pub(crate) fn chosen_effort(&self) -> Option<String> {
        if self.new_composer() {
            return self.composer.effort.as_ref().map(reasoning_effort_id);
        }
        if let Some(pending) = self.pending_provider_switch() {
            return pending.effort.clone();
        }
        let options = self.composer_turn_options();
        options.effort.or_else(|| {
            if options.model.is_some() {
                return None;
            }
            let session = match self.selected_remote() {
                Some((remote, id)) => remote.session(id),
                None => self.list.selected_session().map(|session| self.active_switch_session(session)),
            };
            let effort = session
                .and_then(|session| session.model.effort.as_ref())
                .map(reasoning_effort_id);
            if let Some((_, id)) = self.selected_remote() {
                return self.launched_efforts.get(&id.0).cloned().or(effort);
            }
            let id = session.map(|s| ThreadId(s.id.0.clone()))?;
            self.live
                .supervisor_handle()
                .and_then(|supervisor| supervisor.start_meta(&id))
                .and_then(|(_, params, _)| params.effort)
                .or(effort)
        })
    }

    fn current_effort(&self) -> Option<String> {
        let model = self.current_model()?;
        model.effort_or_default(self.chosen_effort().as_deref()).map(str::to_owned)
    }

    /// 送信欄のモデルで ultracode を切り替えられるか。
    pub(super) fn ultracode_available(&self) -> bool {
        self.composer_provider()
            .zip(self.current_model())
            .is_some_and(|(provider, model)| supports_ultracode(provider.as_str(), model))
    }

    pub(crate) fn chosen_ultracode(&self) -> bool {
        if self.new_composer() {
            return self.composer.ultracode;
        }
        self.composer_turn_options().ultracode.unwrap_or(false)
    }

    /// 送信欄に出す ultracode。切り替えられないモデルでは出さない。
    pub(super) fn displayed_ultracode(&self) -> bool {
        self.ultracode_available() && self.chosen_ultracode()
    }

    pub(super) fn chosen_speed(&self) -> Option<CodexSpeed> {
        if self.new_composer() {
            self.composer.service_tier.or_else(|| {
                self.new_thread.remote.is_none().then(|| CodexSpeed::from_tier_id(&self.frame_data().defaults.service_tier)).flatten()
            })
        } else {
            self.composer_turn_options().service_tier
        }
    }

    pub(super) fn toggle_or_set_fast_speed(&mut self, args: &str) -> Result<(), String> {
        let model = self.current_model().ok_or("モデルを選んでください")?;
        if model.service_tiers.is_empty() { return Err("このモデルは速度の切り替えに対応していません".into()); }
        let current = self.chosen_speed().unwrap_or(CodexSpeed::Normal);
        let next = match args.trim() {
            "" => if current == CodexSpeed::Normal {
                if model.service_tiers.contains(&CodexSpeed::Priority) { CodexSpeed::Priority }
                else if model.service_tiers.contains(&CodexSpeed::Ultrafast) { CodexSpeed::Ultrafast }
                else { return Err("このモデルは速度の切り替えに対応していません".into()); }
            } else { CodexSpeed::Normal },
            "normal" | "off" => CodexSpeed::Normal,
            "fast" | "on" => CodexSpeed::Priority,
            "ultrafast" => CodexSpeed::Ultrafast,
            _ => return Err("速度は normal / fast / ultrafast から選んでください".into()),
        };
        if next != CodexSpeed::Normal && !model.service_tiers.contains(&next) { return Err("この速度はこのモデルで使えません".into()); }
        if self.new_composer() { self.composer.service_tier = Some(next); }
        else if let Some(key) = self.displayed_key() {
            self.save_thread_speed(self.active_switch_key(&key).clone(), next);
        }
        if self.new_composer() { self.remember_fresh_choice(); }
        self.fill.note(match next { CodexSpeed::Normal => "速度を通常にしました", CodexSpeed::Ultrafast => "速度を超高速にしました", _ => "速度を高速にしました" });
        Ok(())
    }

    fn fresh_speed(&self) -> Option<CodexSpeed> {
        if self.composer_provider()?.as_str() != "codex" { return None }
        let model = self.current_model()?;
        if model.service_tiers.is_empty() { return None }
        Some(self.chosen_speed().filter(|speed| model.service_tiers.contains(speed)).unwrap_or(CodexSpeed::Normal))
    }

    fn save_thread_speed(&mut self, key: ThreadKey, speed: CodexSpeed) {
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.service_tier != Some(speed) {
            meta.service_tier = Some(speed);
            self.sidebar.persist_now();
        }
    }

    fn pick_speed(&mut self, index: usize, row: &ModelRow, speed: CodexSpeed) {
        if row.provider.as_str() != "codex" || row.model.service_tiers.is_empty()
            || (speed != CodexSpeed::Normal && !row.model.service_tiers.contains(&speed)) {
            return;
        }
        if self.activate_model_row(index, PickerRow::Model(row.clone())) {
            if self.new_composer() {
                self.composer.service_tier = Some(speed);
                self.remember_fresh_choice();
            } else if let Some(key) = self.displayed_key() {
                self.save_thread_speed(self.active_switch_key(&key).clone(), speed);
            }
        }
    }

    fn set_ultracode(&mut self, on: bool) {
        if self.new_composer() {
            self.composer.ultracode = on;
            self.remember_fresh_choice();
        } else if self.live_model_options_supported() {
            if let Some(key) = self.displayed_key() {
                self.save_thread_ultracode(self.active_switch_key(&key).clone(), on);
            }
        }
    }

    fn save_thread_ultracode(&mut self, key: ThreadKey, on: bool) {
        if let Some(options) = self.turn_options.get_mut(&key) {
            options.ultracode = Some(on);
        }
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.ultracode != Some(on) {
            meta.ultracode = Some(on);
            self.sidebar.persist_now();
        }
    }

    /// 新しいスレッドの最初の送信で付ける ultracode。
    fn fresh_ultracode(&self) -> Option<bool> {
        (self.composer.ultracode && self.ultracode_available()).then_some(true)
    }

    /// 送信欄に出す思考量。未指定でプロバイダーの既定が不明なら空文字（段を出さない）。
    pub(super) fn displayed_effort(&self) -> Option<String> {
        self.current_effort().or_else(|| (!self.effort_levels().is_empty()).then(String::new))
    }

    pub fn current_permission(&self) -> PermissionMode {
        if self.new_composer() {
            return self.project_permission().unwrap_or_else(|| self.composer.permission.clone());
        }
        if self.displayed_key().is_none() {
            return self.composer.permission.clone();
        }
        if self.remote_selected.is_none() {
            if let Some(session) = self.list.selected_session()
                .filter(|session| self.displayed_key().as_ref() == Some(&ThreadKey::of(session)))
            {
                let permission = self.session_permission(self.active_switch_session(session));
                return self.pending_provider_switch().map_or_else(|| permission.clone(), |pending| self.switch_permission(pending, permission.clone()));
            }
        }
        self.composer_turn_options().permission_mode.unwrap_or(PermissionMode::Supervised)
    }

    pub(crate) fn composer_permissions(&self) -> Vec<PermissionMode> {
        let declared = self
            .composer_provider()
            .and_then(|id| hisyocode_core::mode_filter::declared_for(id.as_str()));
        hisyocode_core::mode_filter::allowed(declared.as_deref())
    }

    fn slash_permission_target(&self) -> Option<&(ThreadKey, ProviderId, PermissionMode)> {
        self.picker.slash_permission.as_ref().filter(|_| self.composer_menu == Some(ComposerMenu::Approval))
    }

    fn permission_menu_provider(&self) -> Option<ProviderId> {
        self.slash_permission_target().map(|(_, provider, _)| provider.clone())
            .or_else(|| self.composer_provider())
    }

    fn permission_menu_modes(&self) -> Vec<PermissionMode> {
        let declared = self.permission_menu_provider()
            .and_then(|provider| hisyocode_core::mode_filter::declared_for(provider.as_str()));
        hisyocode_core::mode_filter::allowed(declared.as_deref())
    }

    fn permission_menu_current(&self) -> PermissionMode {
        self.slash_permission_target().map_or_else(|| self.current_permission(), |(_, _, mode)| mode.clone())
    }

    fn permission_menu_enabled(&self) -> bool {
        self.slash_permission_target().map_or_else(|| self.can_change_permission(), |(_, provider, _)| {
            hisyocode_core::mode_filter::declared_for(provider.as_str()).is_some()
        })
    }

    pub(super) fn open_slash_permissions(&mut self) {
        let target = self.displayed_key().zip(self.composer_provider())
            .map(|(key, provider)| (key, provider, self.current_permission()));
        self.focus_composer();
        self.toggle_composer_menu(ComposerMenu::Approval);
        self.picker.slash_permission = target;
    }

    fn pick_composer_permission(&mut self, mode: PermissionMode) {
        if let Some((key, provider, _)) = self.slash_permission_target().cloned() {
            if self.permission_menu_enabled() && self.permission_menu_modes().contains(&mode) {
                self.set_thread_permission(key, Some(provider), mode);
            }
        } else {
            self.set_composer_permission(mode);
        }
    }

    fn can_change_permission(&self) -> bool {
        self.new_composer()
            || self
                .thread_provider_location()
                .is_some_and(|(id, _)| hisyocode_core::mode_filter::declared_for(id.as_str()).is_some())
    }

    pub(crate) fn set_composer_permission(&mut self, mode: PermissionMode) {
        if self.new_composer() {
            self.remember_permission(self.fresh_permission_provider(), &mode);
            self.composer.permission = mode;
            self.new_thread.permission_overridden = true;
            self.new_thread.waiting_default_permission = false;
            self.remember_fresh_choice();
            return;
        }
        if !self.can_change_permission() || !self.composer_permissions().contains(&mode) {
            return;
        }
        let Some(key) = self.displayed_key() else { return; };
        self.set_thread_permission(key, self.composer_provider(), mode);
    }

    fn set_thread_permission(&mut self, key: ThreadKey, provider: Option<ProviderId>, mode: PermissionMode) {
        if self.pending_provider_switch_for(&key).is_some() {
            self.remember_permission(provider, &mode);
            return;
        }
        let active = if let Some((remote, id)) = self.remote_conversation(&key) {
            remote.panel.thread_info(id.as_str())
                .filter(|thread| !thread.status.is_exited())
                .map(|thread| (remote.panel.client(), thread.thread_id.clone()))
        } else {
            self.sidebar_session(&key).and_then(|session| self.live.thread_info(self.active_switch_thread_id(session)))
                .filter(|thread| !thread.status.is_exited())
                .map(|thread| (self.live.client(), thread.thread_id.clone()))
        };
        let key = self.active_switch_key(&key).clone();
        // Save the user's choice even if the current connection drops before it applies.
        self.remember_permission(provider, &mode);
        self.save_thread_permission(key.clone(), mode.clone());
        if let Some((agent, thread)) = active {
            let owner = Some(key);
            if let Err(error) = self.queue_thread_remote(owner.clone(), move || {
                agent.set_permission_mode(&thread, &mode)?;
                Ok(Box::new(|_| Ok(())))
            }) {
                let _ = self.thread_failed(owner, error);
            }
        }
    }

    fn project_permission(&self) -> Option<PermissionMode> {
        if self.new_thread.permission_overridden || self.new_thread.remote.is_some()
            || self.new_thread.cwd.trim().is_empty()
        {
            return None;
        }
        let path = Self::local_settings_path(std::path::Path::new(&self.new_thread.cwd), &self.composer_location())?;
        hisyocode_core::project_meta::get(&self.frame_data().projects, &path)?
            .default_permission.clone().filter(|mode| self.composer_permissions().contains(mode))
    }

    fn fresh_permission_provider(&self) -> Option<ProviderId> {
        self.composer_provider().or_else(|| self.new_thread.provider.clone())
    }

    /// 選んだ承認方法を、そのプロバイダーの新規スレッドの初期値として覚える。
    pub(super) fn remember_permission(&mut self, provider: Option<ProviderId>, mode: &PermissionMode) {
        let Some(provider) = provider else { return; };
        if self.fill.prefs.remember_permission(provider.as_str(), mode.clone()) && self.desktop_services {
            if let Err(error) = self.save_ui_preferences() {
                self.last_error = Some(error);
            }
        }
    }

    /// 新規スレッドは、そのプロバイダーで最後に選んだ承認方法から始める。
    fn restore_last_permission(&mut self) -> bool {
        let provider = self.fresh_permission_provider();
        if let Some(mode) = provider.and_then(|provider| self.fill.prefs.picked_permission(provider.as_str())) {
            self.composer.permission = mode;
            true
        } else {
            false
        }
    }

    pub(super) fn sync_fresh_provider_permission(&mut self) {
        if self.restore_last_permission() { return; }
        let permissions = self.composer_permissions();
        if self.new_thread.remote.is_some() {
            if !permissions.contains(&self.composer.permission) {
                self.composer.permission = permissions.first().cloned().unwrap_or(PermissionMode::Supervised);
            }
            return;
        }
        let defaults = self.frame_data().defaults.clone();
        let default = (!defaults.permission.is_empty()).then(|| defaults.permission_mode())
            .or_else(|| self.frame_data().default_permission.clone())
            .filter(|mode| permissions.contains(mode));
        self.composer.permission = default
            .or_else(|| permissions.first().cloned())
            .unwrap_or(PermissionMode::Supervised);
    }

    pub(super) fn saved_thread_permission(&self, key: &ThreadKey) -> Option<PermissionMode> {
        self.sidebar.store.threads.get(key)?.permission_mode.clone()
    }

    pub(super) fn save_thread_permission(&mut self, key: ThreadKey, mode: PermissionMode) {
        let now = self.sidebar.now_ms;
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.permission_mode.as_ref() != Some(&mode) {
            meta.permission_mode = Some(mode);
            meta.changed_at = now;
            self.sidebar.persist_now();
        }
    }

    pub(super) fn mark_side_thread(&mut self, key: ThreadKey, side: bool) {
        let now = self.sidebar.now_ms;
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.side_session != side {
            meta.side_session = side;
            meta.changed_at = now;
            self.sidebar.persist_now();
        }
    }

    pub(super) fn save_thread_model_effort(&mut self, key: ThreadKey, model: Option<String>, effort: Option<String>) {
        let meta = self.sidebar.store.threads.entry(key).or_default();
        if meta.model_override != model || meta.effort != effort {
            meta.model_override = model;
            meta.effort = effort;
            self.sidebar.persist_now();
        }
    }

    fn set_effort(&mut self, effort: String) {
        if !self.new_composer() && !self.live_model_options_supported() {
            return;
        }
        if self.new_composer() {
            self.composer.effort = Some(parse_reasoning_effort(effort));
            self.remember_fresh_choice();
        } else if let Some(key) = self.displayed_key() {
            let key = self.active_switch_key(&key).clone();
            let model = self.thread_turn_options(&key).model;
            self.save_thread_model_effort(key.clone(), model.clone(), Some(effort.clone()));
            let options = self.turn_options.entry(key).or_default();
            options.model = model;
            options.effort = Some(effort);
        }
    }

    pub(crate) fn cycle_picker_effort(&mut self) -> Result<(), String> {
        let levels = self.effort_levels();
        let next = self
            .current_effort()
            .and_then(|current| levels.iter().position(|level| *level == current))
            .map_or(0, |index| (index + 1) % levels.len());
        if let Some(effort) = levels.get(next).cloned() {
            self.set_effort(effort);
        }
        Ok(())
    }

    pub(super) fn scoped_model(&self, provider: &ProviderId, model: &str) -> FavoriteModel {
        FavoriteModel {
            remote: self
                .composer_remote()
                .map(|remote| remote.remote.id.clone()),
            location: self.composer_location(),
            provider: provider.clone(),
            model: model.into(),
        }
    }

    fn model_filter(&self, tabs: Vec<ProviderTab>) -> ModelFilter {
        ModelFilter {
            location: self.composer_location(),
            remote: self.composer_remote().map(|remote| remote.remote.id.clone()),
            tabs,
            tab: self.picker.tab.clone().or_else(|| self.composer_provider()),
            favorites: self.picker.favorites,
            auto_favorites: self.picker.auto_favorites,
            recent: self.picker.recent,
            recent_order: self.picker.recent_order.clone(),
            query: self.picker.query.clone(),
            expanded: self.picker.expanded.clone(),
        }
    }

    fn model_rows_source(&self) -> Option<ModelRowsSource> {
        if self.composer_menu != Some(ComposerMenu::Model) || self.picker.location_open {
            return None;
        }
        let (generation, prefs) = self.frame_data().model_prefs.as_ref()?;
        if *generation != self.settings.data_generation {
            return None;
        }
        Some(ModelRowsSource {
            target: self.file_tab_scope(),
            revision: self.composer_catalog().revision,
            input_generation: self.picker.input_generation,
            prefs: prefs.clone(),
            filter: self.model_filter(self.composer_provider_tabs()),
        })
    }

    fn model_rows_current(&self, rows: &Arc<Vec<PickerRow>>) -> bool {
        Arc::ptr_eq(rows, &self.picker.rows)
            && self.picker.model_source.as_ref().is_some_and(|source| {
                self.model_rows_source().as_ref() == Some(source)
            })
            && self.picker.model_job.is_none()
    }

    fn current_model_rows(&self) -> Arc<Vec<PickerRow>> {
        if self.model_rows_current(&self.picker.rows) {
            self.picker.rows.clone()
        } else {
            Arc::default()
        }
    }

    fn shown_model_list(&self) -> Option<ShownModelList> {
        (self.composer_menu == Some(ComposerMenu::Model) && !self.picker.location_open).then(|| ShownModelList {
            target: self.file_tab_scope(),
            location: self.composer_location(),
            remote: self.composer_remote().map(|remote| remote.remote.id.clone()),
            tab: self.picker.tab.clone().or_else(|| self.composer_provider()),
            favorites: self.picker.favorites,
            recent: self.picker.recent,
        })
    }

    /// 画面に出す行。まだ一度も読めていない一覧なら None。
    fn displayed_model_rows(&self) -> Option<Arc<Vec<PickerRow>>> {
        (self.picker.rows_list.is_some() && self.picker.rows_list == self.shown_model_list())
            .then(|| self.picker.rows.clone())
    }

    /// 押した行が、いま画面に出ている行か。
    fn model_rows_displayed(&self, rows: &Arc<Vec<PickerRow>>) -> bool {
        self.displayed_model_rows().is_some_and(|shown| Arc::ptr_eq(&shown, rows))
    }

    fn account_target(&self) -> Option<AccountTarget> {
        if self.composer_menu != Some(ComposerMenu::Model) {
            return None;
        }
        if self.new_composer() {
            return self.new_thread.remote.is_none()
                .then(|| AccountTarget { location: self.composer_location(), session: None });
        }
        if self.remote_selected.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return None;
        }
        let session = self.list.selected_session()?;
        self.composer_provider().filter(|id| hisyocode_core::account_profiles::supported(id.as_str()))?;
        Some(AccountTarget { location: self.composer_location(), session: Some(session.id.0.clone()) })
    }

    pub(super) fn refresh_picker_accounts(&mut self, cx: &mut Context<Self>) {
        let target = self.account_target();
        if self.picker.account_target == target {
            return;
        }
        self.picker.account_job = None;
        self.picker.account_profiles.clear();
        self.picker.account_labels.clear();
        self.picker.thread_account = None;
        self.picker.account_target = target.clone();
        let Some(target) = target else { return; };
        let place = target.clone();
        let base = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let provider = self.composer_provider();
        let session_cwd = self.list.selected_session().and_then(|session| session.cwd.clone());
        let supervisor = self.live.supervisor_handle();
        let worker = cx.background_executor().spawn(async move {
            use hisyocode_core::account_profiles::{AccountHome, PROVIDERS};
            let home = AccountHome::for_location(&hisyocode_core::sys::home_dir(), &place.location)?;
            let profiles = PROVIDERS.into_iter().map(|provider| {
                home.names(provider).map(|names| (provider.to_owned(), names))
            }).collect::<Result<BTreeMap<_, _>, _>>()?;
            let labels = PROVIDERS.into_iter().map(|provider| (provider.to_owned(), home.labels(provider))).collect();
            // Only threads this app saved can switch: their next resume reads the saved account.
            let thread = place.session.as_deref().zip(provider).and_then(|(session, provider)| {
                use hisyocode_core::event_replay::{load_meta, thread_id_for};
                let (thread, meta) = match load_meta(&base, session) {
                    Some(meta) => (ThreadId(session.to_owned()), meta),
                    None => {
                        let thread = thread_id_for(&base, session)?;
                        let meta = load_meta(&base, &thread)?;
                        (ThreadId(thread), meta)
                    }
                };
                let started = supervisor.as_ref().and_then(|supervisor| supervisor.start_meta(&thread));
                let native_id = started.as_ref().and_then(|(_, _, native)| native.clone())
                    .or(meta.native_session_id)?;
                let current = match started {
                    Some((_, params, _)) => params.account_profile,
                    None => meta.account_profile,
                };
                let cwd = meta.cwd.map(PathBuf::from).or(session_cwd)?;
                Some(ThreadAccount { thread, provider, location: place.location.clone(), cwd, native_id, current })
            });
            Ok::<_, String>((profiles, labels, thread))
        });
        self.picker.account_job = Some(cx.spawn(async move |this, cx| {
            let result = worker.await;
            let _ = this.update(cx, |root, cx| {
                if root.picker.account_target.as_ref() == Some(&target) {
                    root.picker.account_job = None;
                    match result {
                        Ok((profiles, labels, thread)) => {
                            root.picker.account_profiles = profiles;
                            root.picker.account_labels = labels;
                            root.picker.thread_account = thread;
                        }
                        Err(error) => hisyocode_core::dlog::err("provider.accounts.picker", &error),
                    }
                    cx.notify();
                }
            });
        }));
    }

    /// The account the selected thread is changing to.
    pub(super) fn switching_account(&self) -> Option<Option<&str>> {
        let switch = self.picker.account_switches.get(&self.picker.thread_account.as_ref()?.thread)?;
        Some(switch.next.as_ref().unwrap_or(&switch.target).as_deref())
    }

    /// Carry the conversation into another account. The next send resumes it there.
    pub(super) fn switch_thread_account(&mut self, name: Option<String>) -> Result<(), String> {
        let account = self.picker.thread_account.clone().ok_or("このスレッドはアカウントを替えられません")?;
        if let Some(switch) = self.picker.account_switches.get_mut(&account.thread) {
            switch.next = (switch.target != name).then_some(name);
            return Ok(());
        }
        if account.current == name {
            if account.provider.as_str() == "claude" {
                hisyocode_core::account_profiles::remember_claude(
                    &hisyocode_core::sys::home_dir(), &account.location, name.as_deref(),
                )?;
            }
            return Ok(());
        }
        self.start_account_switch(account, name, self.selected_key())
    }

    fn start_account_switch(
        &mut self, account: ThreadAccount, name: Option<String>, key: Option<ThreadKey>,
    ) -> Result<(), String> {
        let base = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let client = self.live.client();
        let label = self.account_label(account.provider.as_str(), name.as_deref());
        self.picker.account_switches.insert(account.thread.clone(), AccountSwitch { target: name.clone(), next: None });
        let (work, target) = (account.clone(), name.clone());
        self.serial_command("thread.account", move || {
            let supervisor = client.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
            let conversation = hisyocode_core::account_transfer::Conversation {
                provider: work.provider.as_str(), location: &work.location,
                cwd: &work.cwd, native_id: &work.native_id,
            };
            supervisor.switch_account(&base, &work.thread, conversation, work.current.as_deref(), target.clone()).map_err(|error| error.to_string())?;
            Ok(if work.provider.as_str() == "claude" {
                hisyocode_core::account_profiles::remember_claude(
                    &hisyocode_core::sys::home_dir(), &work.location, target.as_deref(),
                )
            } else {
                Ok(())
            })
        }, move |root, result| {
            let next = root.picker.account_switches.remove(&account.thread).and_then(|switch| switch.next);
            let mut account = account;
            let outcome = result.and_then(|remembered| {
                account.current = name.clone();
                root.live.update_thread_account(&account.thread, name.clone());
                if let Some(key) = &key {
                    root.thread_accounts.insert(key.clone(), name.clone());
                }
                if let Some(shown) = root.picker.thread_account.as_mut().filter(|shown| shown.thread == account.thread) {
                    shown.current = name;
                }
                remembered
            });
            if let Some(next) = next.filter(|next| *next != account.current) {
                return root.start_account_switch(account, next, key);
            }
            outcome?;
            root.fill.note(format!("「{label}」に切り替えました"));
            Ok(())
        })
    }

    /// Reloads the picker's accounts the next time it is shown.
    pub(super) fn picker_accounts_changed(&mut self) {
        self.picker.account_target = None;
    }

    pub(super) fn account_label(&self, provider: &str, name: Option<&str>) -> String {
        static EMPTY: std::sync::LazyLock<BTreeMap<String, String>> = std::sync::LazyLock::new(BTreeMap::new);
        let labels = self.picker.account_labels.get(provider).unwrap_or(&EMPTY);
        hisyocode_core::account_profiles::display_name(labels, name)
    }

    pub(super) fn sync_model_picker(&mut self, cx: &mut Context<Self>) {
        let Some(mut source) = self.model_rows_source() else {
            self.picker.model_job = None;
            self.picker.model_source = None;
            return;
        };
        if !self.picker.recent_order_loaded {
            self.picker.recent_order = source.prefs.recent.clone();
            self.picker.recent_order_loaded = true;
            source.filter.recent_order = self.picker.recent_order.clone();
        }
        if self.picker.model_source.as_ref() == Some(&source) {
            return;
        }
        let catalog = self.picker.model_catalog.as_ref().filter(|(remote, revision, _)| {
            remote == &source.filter.remote && *revision == source.revision
        }).map_or_else(|| Arc::new(self.composer_catalog().clone()), |(_, _, catalog)| catalog.clone());
        self.picker.model_catalog = Some((source.filter.remote.clone(), source.revision, catalog.clone()));
        let debounce = !source.filter.query.is_empty()
            && self.picker.model_source.as_ref().is_none_or(|old| old.filter.query != source.filter.query);
        self.picker.model_source = self.model_rows_source();
        self.picker.model_job = Some(cx.spawn(async move |root, cx| {
            let executor = cx.background_executor().clone();
            if debounce {
                executor.timer(Duration::from_millis(40)).await;
            }
            let ((favorites, rows), source) = executor.spawn(async move {
                (source.filter.rows(&catalog, &source.prefs), source)
            }).await;
            let _ = root.update(cx, |root, cx| {
                if root.model_rows_source().as_ref() != Some(&source) {
                    // The inputs can change before the next render schedules their replacement.
                    if root.picker.model_source.as_ref() == Some(&source) {
                        root.picker.model_source = None;
                        root.picker.model_job = None;
                            if root.composer_menu == Some(ComposerMenu::Model) {
                                root.notify_composer(cx);
                            }
                    }
                    return;
                }
                if root.picker.auto_favorites {
                    root.picker.auto_favorites = false;
                    root.picker.favorites = favorites;
                    if favorites {
                        root.picker.tab = None;
                    }
                }
                let selected = root.picker.highlight.and_then(|index| root.picker.rows.get(index));
                root.picker.highlight = selected.and_then(|old| rows.iter().position(|row| match (old, row) {
                    (PickerRow::Model(a), PickerRow::Model(b)) => a.provider == b.provider && a.model.id == b.model.id,
                    (PickerRow::Group(a, ..), PickerRow::Group(b, ..)) => a == b,
                    _ => false,
                }));
                root.picker.model_source = root.model_rows_source();
                let rows = Arc::new(rows);
                root.picker.rows = rows.clone();
                root.picker.rows_list = root.shown_model_list();
                root.picker.model_job = None;
                if std::mem::take(&mut root.picker.focus_effort_pending) {
                    root.focus_model_effort(&rows);
                }
                root.notify_composer(cx);
            });
        }));
    }

    #[cfg(test)]
    fn picker_rows(&self, tabs: &[ProviderTab], prefs: &ModelPrefs) -> Vec<PickerRow> {
        self.model_filter(tabs.to_vec()).rows(self.composer_catalog(), prefs).1
    }

    #[cfg(test)]
    fn visible_models(&self, tab: &ProviderTab, prefs: &ModelPrefs) -> Vec<ModelRow> {
        self.model_filter(Vec::new()).visible_models(self.composer_catalog(), tab, prefs)
    }

    pub(crate) fn focus_composer(&mut self) {
        if self.composer_menu == Some(ComposerMenu::Folder) {
            self.picker.folder = FolderBrowser::default();
        }
        self.picker.model_job = None;
        self.picker.model_source = None;
        self.composer_menu = None;
        self.focus = Focus::Composer;
    }

    pub(super) fn toggle_composer_menu(&mut self, menu: ComposerMenu) {
        if self.composer_menu == Some(menu) {
            self.focus_composer();
            return;
        }
        self.focus = Focus::Composer;
        self.composer_menu = Some(menu);
        self.picker = Picker::default();
        if menu == ComposerMenu::Model {
            if let Some((_, prefs)) = self.frame_data().model_prefs.as_ref() {
                self.picker.recent_order = prefs.recent.clone();
                self.picker.recent_order_loaded = true;
            }
            self.picker.tab = self.composer_provider();
            self.settings.data_generation += 1;
            self.picker.auto_favorites = self.new_composer();
            if self.new_composer() {
                self.picker.presets = hisyocode_core::presets::list(&hisyocode_core::sys::home_dir());
            }
            if let Some(group) = self.current_model().zip(self.composer_provider())
                .and_then(|(model, provider)| model_group(model, &provider))
            {
                self.picker.expanded.insert(group.to_string());
            }
        }
        self.picker.selected_all = menu == ComposerMenu::Folder;
        if matches!(menu, ComposerMenu::Approval | ComposerMenu::Overflow) {
            self.focus_permission_modes();
        }
    }

    fn focus_permission_modes(&mut self) {
        self.picker.focus = PickerFocus::Permissions;
        let current = self.current_permission();
        self.picker.permission_highlight = self
            .composer_permissions()
            .iter()
            .position(|mode| *mode == current)
            .unwrap_or(0);
    }

    fn browse_provider(&mut self, provider: Option<ProviderId>) {
        self.picker.input_generation += 1;
        self.picker.auto_favorites = false;
        self.picker.favorites = provider.is_none();
        self.picker.recent = false;
        self.picker.tab = provider;
        self.picker.query.clear();
        self.picker.highlight = None;
        if self.picker.focus == PickerFocus::Effort {
            self.picker.focus = PickerFocus::Search;
        }
        self.picker.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn select_provider_without_model(&mut self, provider: &ProviderId) -> bool {
        if provider.as_str() != "sakana" || !self.new_composer()
            || !self.composer_provider_tabs().iter().any(|tab| &tab.id == provider && tab.disabled.is_none())
        {
            return false;
        }
        if let Some(previous) = &self.new_thread.provider {
            self.new_thread.provider_accounts.insert(previous.0.clone(), self.new_thread.account_profile.take());
        }
        self.new_thread.provider = Some(provider.clone());
        self.new_thread.permission_overridden = false;
        self.new_thread.link_provider = false;
        self.new_thread.link_model = false;
        self.composer.set_model(None);
        self.composer.effort = None;
        self.sync_fresh_provider_permission();
        self.remember_fresh_choice();
        self.focus_composer();
        true
    }

    fn activate_model_row(&mut self, index: usize, row: PickerRow) -> bool {
        match row {
            PickerRow::Group(name, expanded, _) => {
                self.picker.input_generation += 1;
                if expanded {
                    self.picker.expanded.remove(&name);
                } else {
                    self.picker.expanded.insert(name);
                }
            }
            PickerRow::Model(row) => {
                if !self
                    .composer_provider_tabs()
                    .iter()
                    .any(|tab| tab.id == row.provider && tab.disabled.is_none())
                {
                    return false;
                }
                if self.can_switch_provider() {
                    let active = self.active_provider_id();
                    if active.as_ref() != Some(&row.provider) {
                        let effort = row.model.effort_or_default(self.chosen_effort().as_deref()).map(str::to_owned);
                        self.last_error = self.open_provider_switch_dialog(row.provider, row.model.id, effort).err();
                        return self.last_error.is_none();
                    }
                    if self.pending_provider_switch().is_some() {
                        if let Err(error) = self.clear_provider_switch() {
                            self.last_error = Some(error);
                            return false;
                        }
                    }
                }
                let same = self.composer_provider().as_ref() == Some(&row.provider)
                    && self.current_model_id().as_deref().map_or(row.model.is_default, |id| model_matches(&row.model, id));
                let effort = row.model.effort_or_default(self.chosen_effort().as_deref()).map(str::to_owned);
                let model_id = row.model.id;
                let recent = self.scoped_model(&row.provider, &model_id);
                if self.new_composer() {
                    let provider_changed = self.composer_provider().as_ref() != Some(&row.provider);
                    if provider_changed {
                        self.new_thread.permission_overridden = false;
                        if let Some(provider) = self.new_thread.provider.as_ref() {
                            self.new_thread.provider_accounts.insert(
                                provider.0.clone(),
                                self.new_thread.account_profile.clone(),
                            );
                        }
                        let location = self.composer_location();
                        self.new_thread.account_profile = if let Some(account) =
                            self.new_thread.provider_accounts.get(row.provider.as_str())
                        {
                            account.clone()
                        } else if row.provider.as_str() == "claude" {
                            self.fresh_claude_account()
                        } else if self.new_thread.remote.is_none() {
                            hisyocode_core::account_profiles::launch_choice_from(
                                &self.frame_data().defaults.clone(),
                                &self.fill.prefs,
                                &hisyocode_core::account_profiles::last_launches(&self.refresh_home()),
                                row.provider.as_str(),
                                &location,
                            )
                        } else {
                            None
                        };
                    }
                    self.new_thread.provider = Some(row.provider.clone());
                    if provider_changed { self.sync_fresh_provider_permission(); }
                    self.composer.set_model(Some(model_id));
                    self.new_thread.link_provider = false;
                    self.new_thread.link_model = false;
                    if !same {
                        self.composer.effort = effort.map(parse_reasoning_effort);
                    }
                    let permissions = self.composer_permissions();
                    if !provider_changed && !permissions.contains(&self.composer.permission) {
                        self.composer.permission = self.fill.prefs.picked_permission(row.provider.as_str())
                            .or_else(|| permissions.first().cloned())
                            .unwrap_or(PermissionMode::Supervised);
                    }
                    self.remember_fresh_choice();
                } else if !same {
                    if !self.live_model_options_supported() {
                        return false;
                    }
                    if let Some(key) = self.displayed_key() {
                        let key = self.active_switch_key(&key).clone();
                        self.save_thread_model_effort(key.clone(), Some(model_id.clone()), effort.clone());
                        let options = self.turn_options.entry(key).or_default();
                        options.model = Some(model_id);
                        options.effort = effort;
                    }
                }
                let mut next = self.frame_data().model_prefs.as_ref().map(|(_, prefs)| (**prefs).clone())
                    .or_else(|| self.term_base.as_ref().map(|home| hisyocode_core::model_prefs::load_from(home)))
                    .unwrap_or_default();
                next.recent.retain(|item| item != &recent);
                next.recent.insert(0, recent.clone());
                next.recent.truncate(hisyocode_core::model_prefs::RECENT_MODEL_LIMIT);
                if let Some(home) = self.term_base.as_ref() {
                    if let Err(err) = hisyocode_core::model_prefs::record_recent(home, recent) {
                        hisyocode_core::dlog::err("model_prefs.recent", &err);
                    }
                }
                self.refresh.frame.model_prefs = Some((self.settings.data_generation, Arc::new(next)));
                self.picker.model_source = self.model_rows_source();
            }
        }
        self.picker.highlight = Some(index);
        self.picker.focus = PickerFocus::Search;
        true
    }

    fn picker_effort_model<'a>(&self, rows: &'a [PickerRow]) -> Option<(usize, &'a ModelRow)> {
        let active = self.composer_provider();
        let active_model = self.current_model_id();
        let mut models = rows.iter().enumerate().filter_map(|(index, row)| match row {
            PickerRow::Model(row) => Some((index, row)),
            PickerRow::Group(..) => None,
        });
        if let Some(index) = self.picker.highlight {
            if let Some(PickerRow::Model(row)) = rows.get(index) {
                return Some((index, row));
            }
        }
        models.clone().find(|(_, row)| {
            active.as_ref() == Some(&row.provider)
                && active_model.as_deref().map_or(row.model.is_default, |id| model_matches(&row.model, id))
        }).or_else(|| models.next())
    }

    fn focus_model_effort(&mut self, rows: &[PickerRow]) {
        let Some((_, row)) = self.picker_effort_model(rows) else { return };
        if row.model.efforts.is_empty() {
            return;
        }
        let chosen = self.chosen_effort();
        let selected = row.model.effort_or_default(chosen.as_deref());
        self.picker.effort_highlight = row.model.efforts.iter()
            .position(|level| Some(level.as_str()) == selected)
            .unwrap_or(0);
        self.picker.focus = PickerFocus::Effort;
    }

    fn pick_model_effort(&mut self, row_index: usize, row: &ModelRow, effort_index: usize) {
        let Some(effort) = row.model.efforts.get(effort_index) else { return };
        if self.can_switch_provider() && self.active_provider_id().as_ref() != Some(&row.provider) {
            self.last_error = self.open_provider_switch_dialog(row.provider.clone(), row.model.id.clone(), Some(effort.clone())).err();
            return;
        }
        if !self.new_composer() && self.active_provider_id().as_ref().is_none_or(|id| !live_model_options(id.as_str())) {
            return;
        }
        if self.activate_model_row(row_index, PickerRow::Model(row.clone())) {
            self.set_effort(effort.clone());
            self.picker.focus = PickerFocus::Effort;
            self.picker.effort_highlight = effort_index;
        }
    }

    pub(super) fn toggle_model_ultracode(&mut self, row_index: usize, row: &ModelRow) {
        if !self.new_composer() && !self.live_model_options_supported() {
            return;
        }
        if self.activate_model_row(row_index, PickerRow::Model(row.clone())) {
            self.set_ultracode(!self.chosen_ultracode());
        }
    }

    pub(super) fn focus_model_search(&mut self) {
        self.picker.focus = PickerFocus::Search;
    }

    pub(super) fn picker_input_field(&self) -> Option<InputField> {
        match self.composer_menu {
            Some(ComposerMenu::Model) if self.picker.focus == PickerFocus::Search => Some(InputField::Model),
            Some(ComposerMenu::Folder) => Some(InputField::Folder),
            _ => None,
        }
    }

    pub(super) fn set_picker_query(&mut self, query: String) {
        if self.composer_menu == Some(ComposerMenu::Folder) {
            self.picker.folder.edit_query();
        }
        self.picker.input_generation += 1;
        self.picker.query = query;
        self.picker.selected_all = false;
        self.picker.highlight = None;
        self.picker.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    pub(crate) fn composer_menu_key(&mut self, key: &str) -> bool {
        let Some(menu) = self.composer_menu else {
            return false;
        };
        if key == "escape" {
            if self.picker.location_open {
                self.picker.location_open = false;
                return true;
            }
            if self.picker.focus == PickerFocus::Search && !self.picker.query.is_empty() {
                self.set_picker_query(String::new());
                return true;
            }
            self.focus_composer();
            return true;
        }
        if self.picker.location_open { return true; }
        if matches!(
            key,
            "ctrl-enter" | "cmd-enter" | "ctrl-shift-enter" | "cmd-shift-enter"
        ) {
            return true;
        }
        if menu == ComposerMenu::Folder {
            return self.folder_browser_key(key);
        }
        if menu == ComposerMenu::WorkspaceFolders {
            return self.workspace_folder_picker_key(key);
        }
        if menu == ComposerMenu::Project {
            let mut options = self.fresh_project_options();
            let row = self.picker.highlight
                .unwrap_or_else(|| options.iter().position(|option| option.selected).unwrap_or(0));
            match key {
                "up" => self.picker.highlight = Some(row.saturating_sub(1)),
                "down" => self.picker.highlight = Some((row + 1).min(options.len() - 1)),
                "enter" => {
                    let option = options.swap_remove(row.min(options.len() - 1));
                    self.select_fresh_project(option.project, option.coordinator);
                }
                _ => return false,
            }
            return true;
        }
        if menu == ComposerMenu::Model && self.picker.focus == PickerFocus::Search {
            match key {
                "ctrl-a" | "cmd-a" => {
                    self.picker.selected_all = true;
                    return true;
                }
                "backspace" => {
                    if std::mem::take(&mut self.picker.selected_all) {
                        self.picker.query.clear();
                    } else {
                        self.picker.query.pop();
                    }
                    self.picker.highlight = None;
                    self.picker.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    return true;
                }
                _ => {}
            }
        }
        if menu == ComposerMenu::Model && matches!(key, "ctrl-shift-a" | "cmd-shift-a") {
            if self.can_change_permission() {
                self.focus_permission_modes();
            }
            return true;
        }
        if self.picker.focus == PickerFocus::Permissions {
            let modes = self.permission_menu_modes();
            match key {
                "left" | "up" => {
                    self.picker.permission_highlight =
                        self.picker.permission_highlight.saturating_sub(1)
                }
                "right" | "down" => {
                    self.picker.permission_highlight =
                        (self.picker.permission_highlight + 1).min(modes.len().saturating_sub(1))
                }
                "enter" | "space" => {
                    if let Some(mode) = modes.get(self.picker.permission_highlight) {
                        self.pick_composer_permission(mode.clone());
                    }
                    if menu != ComposerMenu::Model {
                        self.focus_composer();
                    }
                }
                "shift-tab" if menu == ComposerMenu::Model => {
                    self.picker.focus = PickerFocus::Search
                }
                _ => return false,
            }
            return true;
        }
        if menu != ComposerMenu::Model {
            return matches!(
                key,
                "enter" | "up" | "down" | "left" | "right" | "backspace"
            );
        }
        let forward = matches!(key, "ctrl-down" | "cmd-down" | "ctrl-shift-down" | "cmd-shift-down")
            || (key == "down" && self.picker.focus == PickerFocus::Providers);
        let backward = matches!(key, "ctrl-up" | "cmd-up" | "ctrl-shift-up" | "cmd-shift-up")
            || (key == "up" && self.picker.focus == PickerFocus::Providers);
        if forward || backward {
            let next = adjacent_provider(
                &self.composer_provider_tabs(),
                self.picker.tab.as_ref(),
                forward,
            );
            self.browse_provider(next);
            return true;
        }
        if let Some(number) = key
            .strip_prefix("ctrl-")
            .or_else(|| key.strip_prefix("cmd-"))
            .and_then(|number| number.parse::<usize>().ok())
            .filter(|number| (1..=9).contains(number))
        {
            let rows = self.current_model_rows();
            if let Some(index) = jump_row(&rows, number) {
                self.activate_model_row(index, rows[index].clone());
                self.picker.scroll.scroll_to_item(index, ScrollStrategy::Center);
            }
            return true;
        }
        match self.picker.focus {
            PickerFocus::Permissions => unreachable!("権限のキーは上で処理する"),
            PickerFocus::Providers => match key {
                "enter" if self.picker.tab.clone().is_some_and(|id| self.select_provider_without_model(&id)) => {}
                "right" | "tab" | "enter" => self.picker.focus = PickerFocus::Search,
                _ => return false,
            },
            PickerFocus::Effort => {
                let rows = self.current_model_rows();
                let target = self.picker_effort_model(&rows);
                let efforts = target.map_or(&[][..], |(_, row)| row.model.efforts.as_slice());
                match key {
                    "left" | "shift-tab" => self.picker.focus = PickerFocus::Search,
                    "up" => {
                        self.picker.effort_highlight =
                            self.picker.effort_highlight.saturating_sub(1)
                    }
                    "down" => {
                        self.picker.effort_highlight =
                            (self.picker.effort_highlight + 1).min(efforts.len().saturating_sub(1))
                    }
                    "enter" | "space" => {
                        if let Some((index, row)) = target {
                            self.pick_model_effort(index, row, self.picker.effort_highlight);
                        }
                    }
                    _ => {
                        if key.chars().count() != 1 {
                            return false;
                        }
                        if let Some(index) = efforts.iter().position(|level| level.starts_with(key))
                        {
                            self.picker.effort_highlight = index;
                        }
                    }
                }
            }
            PickerFocus::Search => match key {
                "left" | "shift-tab" if self.picker.query.is_empty() => {
                    self.picker.focus = PickerFocus::Providers
                }
                "up" | "down" | "enter" | "right" | "tab" => {
                    let rows =
                        self.current_model_rows();
                    let index = self.picker.highlight.filter(|index| *index < rows.len());
                    match key {
                        "up" | "down" if !rows.is_empty() => {
                            let next = match (index, key) {
                                (Some(index), "up") => index.saturating_sub(1),
                                (Some(index), _) => (index + 1).min(rows.len() - 1),
                                (None, "up") => rows.len() - 1,
                                (None, _) => 0,
                            };
                            self.picker.highlight = Some(next);
                            self.picker
                                .scroll
                                .scroll_to_item(next, ScrollStrategy::Center);
                        }
                        "enter" => {
                            if let Some(index) = index
                                .or_else(|| self.picker.query.is_empty().then_some(0))
                                .or_else(|| jump_row(&rows, 1))
                                .filter(|index| *index < rows.len())
                            {
                                self.activate_model_row(index, rows[index].clone());
                            }
                        }
                        "right" | "tab" => {
                            self.focus_model_effort(&rows);
                        }
                        _ => {}
                    }
                }
                _ => return false,
            },
        }
        true
    }

    pub(crate) fn open_new_thread(&mut self) -> Result<(), String> {
        self.pending_deep_link = None;
        self.claim_thread_draft();
        self.usage_page.open = false;
        // 開始中はその画面のまま待つ。エラーではない。
        if self.fresh_starting {
            return Ok(());
        }
        self.leave_plugin();
        if self.new_thread.open {
            self.close_overlays();
            self.focus_composer();
            return Ok(());
        }
        self.attachment_jobs.reset();
        self.selection_revision += 1;
        self.refresh.live_select = None;
        self.cancel_queue_edit();
        self.close_overlays();
        self.find.close();
        if self.empty_composer() {
            self.sync_empty_composer();
            self.new_thread.open = true;
            self.apply_fresh_defaults();
        } else {
            self.prepare_fresh_context(true);
        }
        self.sync_thread_draft();
        self.repo_message = None;
        self.focus_composer();
        Ok(())
    }

    pub(super) fn open_link_draft(&mut self, draft: &deep_link::Draft, remote: Option<String>) -> Result<(), String> {
        let panel = remote.as_ref().and_then(|id| self.remotes.iter().find(|peer| peer.remote.id == *id));
        let provider = draft.provider.as_ref().map(|provider| {
            let known = hisyocode_core::provider_status::providers().any(|(name, kind)| {
                use hisyocode_core::provider_login::ProviderLogin;
                match kind {
                    ProviderLogin::Agy => provider == "agy",
                    ProviderLogin::Sakana => provider == "sakana",
                    _ => name.eq_ignore_ascii_case(provider),
                }
            }) || panel.map_or(&self.live, |peer| &peer.panel).providers.iter().any(|p| p.id.as_str() == provider);
            known.then(|| ProviderId(provider.clone())).ok_or("指定された AI が見つかりませんでした")
        }).transpose()?;
        let explicit_target = remote.is_some() || draft.location.is_some() || draft.cwd.is_some();
        let location = draft.location.clone().unwrap_or_default();
        const FOLDER_ERROR: &str = "指定された作業フォルダを開けませんでした";
        let remote_folder = panel.zip(draft.cwd.clone()).map(|(peer, cwd)| (peer.agent(), cwd));
        if remote.is_none() {
            use hisyocode_core::agent::location::{HostOs, location_cwd, validate_location, windows_view};

            let host = HostOs::current();
            validate_location(&location, host).map_err(|_| "指定された実行場所を開けませんでした")?;
            if let Some(cwd) = &draft.cwd {
                let path = match &location {
                    Location::Native => PathBuf::from(cwd),
                    Location::Wsl { distro } => {
                        let linux = location_cwd(cwd, &location, host).map_err(|_| FOLDER_ERROR)?;
                        PathBuf::from(windows_view(&linux, distro).map_err(|_| FOLDER_ERROR)?)
                    }
                };
                if !path.is_absolute() || !path.is_dir() {
                    return Err(FOLDER_ERROR.into());
                }
            }
        }

        self.leave_fullscreen_terminal();
        self.close_settings();
        self.open_new_thread()?;
        self.attachment_jobs.reset();
        if explicit_target {
            self.set_fresh_target(remote, location.clone());
        }
        if let Some(cwd) = &draft.cwd {
            self.set_fresh_folder(cwd.clone());
        }
        if let Some(provider) = provider {
            if self.new_thread.provider.as_ref() != Some(&provider) {
                let location = self.composer_location();
                self.new_thread.account_profile = if let Some(account) = self.new_thread.provider_accounts.get(provider.as_str()) {
                    account.clone()
                } else if provider.as_str() == "claude" {
                    self.fresh_claude_account()
                } else if self.new_thread.remote.is_none() {
                    hisyocode_core::account_profiles::launch_choice_from(
                        &self.frame_data().defaults.clone(),
                        &self.fill.prefs,
                        &hisyocode_core::account_profiles::last_launches(&self.refresh_home()),
                        provider.as_str(),
                        &location,
                    )
                } else {
                    None
                };
                self.composer.set_model(None);
                self.composer.effort = None;
                self.composer.service_tier = None;
            }
            self.new_thread.provider = Some(provider);
            self.new_thread.link_provider = true;
        }
        if let Some(model) = &draft.model {
            self.composer.set_model(Some(model.clone()));
            self.new_thread.link_model = self.composer.model.is_some();
        }

        if !self.composer.draft.trim().is_empty() || !self.composer.attachments.is_empty() {
            self.composer.stash_prompt()?;
        }
        self.composer.attachments.clear();
        self.composer.reply = None;
        let text = match (&draft.pr, &draft.prompt) {
            (Some(pr), Some(prompt)) if !prompt.is_empty() => format!("{pr}\n\n{prompt}"),
            (Some(pr), _) => pr.clone(),
            (None, prompt) => prompt.clone().unwrap_or_default(),
        };
        self.composer.set_draft(text);
        self.reset_composer_input();
        self.show_conversation();
        if let Some((agent, cwd)) = remote_folder {
            self.manual_command("link.checkFolder", move || {
                agent.folders(&location, Some(&cwd))
                    .map(|listing| listing.is_some())
                    .map_err(|_| FOLDER_ERROR.into())
            }, |_, exists| if exists { Ok(()) } else { Err(FOLDER_ERROR.into()) })?;
        }
        Ok(())
    }

    fn prepare_fresh_context(&mut self, open: bool) {
        let remote = self.selected_remote();
        let target = self.thread_provider_location();
        let previous_composer = self.composer.clone();
        let old_model = self.current_model_id();
        let old_effort = self.chosen_effort();
        let mut remote_id = remote.map(|(remote, _)| remote.remote.id.clone());
        let panel = remote.map_or(&self.live, |(remote, _)| &remote.panel);
        let mut location = target.as_ref().map_or_else(|| panel.selected_location(), |(_, place)| place.clone());
        let mut provider = target.map(|(provider, _)| provider).or_else(|| panel.selected_provider_id());
        let mut cwd = if let Some((remote, id)) = remote {
            remote.session(id).and_then(|session| session.cwd.as_ref())
                .map(|path| path.display().to_string()).unwrap_or_default()
        } else {
            self.list.selected_session().and_then(|session| session.cwd.as_ref())
                .map_or_else(|| self.live.cwd.clone(), |path| path.display().to_string())
        };
        if hisyocode_core::worktrees::is_scratch_path_str(&cwd) {
            cwd.clear();
        }
        let prefs = &self.fill.prefs;
        let saved = prefs.new_thread.as_ref();
        let last_place = saved.map(|last| (last.remote.as_deref(), &last.location))
            .or_else(|| prefs.last_folder.as_ref().map(|last| (last.remote.as_deref(), &last.location)));
        let mut use_saved_model = false;
        if let Some((host, place)) = last_place {
            if host.is_none_or(|id| self.remotes.iter().any(|remote| remote.remote.id == id)) {
                if remote_id.as_deref() != host || &location != place { cwd.clear(); }
                location = place.clone();
                remote_id = host.map(str::to_owned);
                use_saved_model = saved.is_some();
                if let Some(last) = prefs.last_folder.as_ref().filter(|last| {
                    last.remote.as_deref() == host
                        && &last.location == place && !hisyocode_core::worktrees::is_scratch_path_str(&last.cwd)
                }) {
                    cwd.clone_from(&last.cwd);
                }
            }
        }
        let default_permission = self.frame_data().default_permission.clone();
        let waiting_default_permission = remote_id.is_none() && default_permission.is_none();
        let (model, effort, permission) = if let Some(saved) = saved.filter(|_| use_saved_model) {
            provider = saved.provider.clone();
            (saved.model.clone(), saved.effort.clone(), saved.permission.clone())
        } else {
            (old_model, old_effort, default_permission.unwrap_or(PermissionMode::Supervised))
        };
        let account_profile = saved.filter(|_| use_saved_model).and_then(|choice| choice.account_profile.clone());
        let speed = saved.filter(|_| use_saved_model).and_then(|choice| choice.service_tier);
        let mut provider_accounts = BTreeMap::new();
        if let Some(provider) = provider.as_ref() {
            provider_accounts.insert(provider.0.clone(), account_profile.clone());
        }
        let ultracode = saved.filter(|_| use_saved_model).map_or(self.composer.ultracode, |choice| choice.ultracode);
        self.new_thread = FreshThread {
            account_profile,
            provider_accounts,
            project: saved.filter(|_| remote_id.is_none()).and_then(|choice| choice.project.clone()),
            open, cwd, provider: provider.clone(), location, remote: remote_id,
            previous_composer: open.then_some(previous_composer), empty_initialized: !open,
            waiting_default_permission,
            ..FreshThread::default()
        };
        self.composer.set_model(model);
        self.composer.effort = effort.map(parse_reasoning_effort);
        self.composer.service_tier = speed;
        self.composer.ultracode = ultracode;
        self.composer.permission = permission;
        self.apply_fresh_defaults();
    }

    fn fresh_claude_account(&self) -> Option<String> {
        self.new_thread.remote.is_none().then(|| hisyocode_core::account_profiles::last_claude(
            &self.refresh_home(), &self.composer_location(),
        )).flatten()
    }

    fn apply_fresh_defaults(&mut self) {
        let restored = self.restore_last_permission();
        if self.new_thread.remote.is_some() { return; }
        let defaults = self.frame_data().defaults.clone();
        let permission = (!defaults.permission.is_empty())
            .then(|| defaults.permission_mode())
            .or_else(|| self.frame_data().default_permission.clone());
        let provider = self.composer_provider();
        let choice = provider.as_ref().map(|provider| defaults.provider(provider.as_str(), &self.models));
        if !restored {
            if let Some(permission) = permission.filter(|mode| self.composer_permissions().contains(mode)) {
                self.composer.permission = permission;
            }
        }
        if let Some(choice) = choice {
            if let Some(model) = choice.model {
                self.composer.set_model((!model.is_empty()).then_some(model));
            }
            if let Some(effort) = choice.effort {
                self.composer.effort = (!effort.is_empty()).then(|| parse_reasoning_effort(effort));
            }
            if self.composer_provider().is_some_and(|id| id.as_str() == "claude") {
                self.new_thread.account_profile = self.fresh_claude_account();
            } else if self.new_thread.remote.is_none() && self.composer_location() == Location::Native {
                if let Some(provider) = provider {
                    self.new_thread.account_profile = hisyocode_core::account_profiles::launch_choice_from(
                        &defaults, &self.fill.prefs,
                        &hisyocode_core::account_profiles::last_launches(&self.refresh_home()),
                        provider.as_str(), &self.composer_location(),
                    );
                }
            }
        }
    }

    pub(super) fn open_project_thread(&mut self, id: hisyocode_core::work_split::UuidString) -> Result<(), String> {
        let folder = self.agent_projects.get(&id).and_then(|project| project.local_folders().next()).cloned();
        self.open_new_thread()?;
        if let Some(folder) = folder {
            self.set_fresh_target(None, folder.location);
            self.set_fresh_folder(folder.path);
        } else if self.new_thread.remote.is_some() {
            self.set_fresh_target(None, Location::Native);
        }
        self.apply_fresh_defaults();
        self.select_fresh_project(Some(id), true);
        Ok(())
    }

    pub(super) fn select_fresh_project(
        &mut self, project: Option<hisyocode_core::work_split::UuidString>, coordinator: bool,
    ) {
        self.new_thread.project = project;
        self.new_thread.ordinary = !coordinator;
        self.remember_fresh_choice();
        self.focus_composer();
    }

    pub(super) fn open_workspace_thread(&mut self, id: u64) -> Result<(), String> {
        let workspace = self.workspaces.get(id).cloned().ok_or("ワークスペースが見つかりません")?;
        if workspace.remote.as_ref().is_some_and(|id| !self.remotes.iter().any(|remote| &remote.remote.id == id)) {
            return Err("つないだ PC が見つかりません".into());
        }
        self.open_new_thread()?;
        let saved = self.fill.prefs.new_thread.clone();
        self.set_fresh_target(workspace.remote, workspace.location);
        self.set_fresh_folder(workspace.folder);
        if let Some(saved) = saved {
            let usable = saved.provider.as_ref().is_some_and(|id| self.composer_provider_tabs().iter()
                .any(|tab| &tab.id == id && tab.disabled.is_none()));
            if usable || saved.remote == self.new_thread.remote && saved.location == self.composer_location() {
                if saved.remote == self.new_thread.remote && saved.location == self.composer_location() {
                    self.new_thread.account_profile = saved.account_profile;
                }
                self.new_thread.provider = saved.provider;
                self.composer.set_model(saved.model.filter(|id| self.current_model_exists(id)));
                self.composer.effort = saved.effort.map(parse_reasoning_effort);
                self.composer.service_tier = saved.service_tier;
                self.composer.ultracode = saved.ultracode;
                self.composer.permission = saved.permission;
            }
        }
        self.new_thread.workspace = Some(id);
        self.new_thread.project = None;
        self.new_thread.ordinary = false;
        self.apply_fresh_defaults();
        self.remember_fresh_folder();
        Ok(())
    }

    pub(crate) fn close_new_thread(&mut self) {
        self.claim_thread_draft();
        self.attachment_jobs.reset();
        if self.new_thread.open {
            self.selection_revision += 1;
        }
        if let Some(mut previous) = self.new_thread.previous_composer.take() {
            // 下書きはスレッドごとに入れ替えるので、ここでは設定だけを戻す。
            previous.set_draft(std::mem::take(&mut self.composer.draft));
            previous.attachments = std::mem::take(&mut self.composer.attachments);
            previous.set_prompt_stashes(self.composer.take_prompt_stashes());
            self.composer = previous;
        }
        self.new_thread.open = false;
        self.new_thread.ordinary = false;
        self.new_thread.waiting_default_permission = false;
        self.sync_thread_draft();
        if let Some(key) = self.displayed_key() {
            self.restore_failed_fresh_draft(&key);
        }
        self.focus_composer();
    }

    pub(crate) fn set_fresh_folder(&mut self, folder: String) {
        let previous = self.composer_provider();
        if self.new_thread.cwd != folder {
            self.new_thread.permission_overridden = false;
            self.new_thread.workspace = self.new_thread.workspace.filter(|&id| {
                self.workspaces.get(id).is_some_and(|workspace| {
                    workspace.folders().any(|path| same_folder(path, &folder, &workspace.location))
                })
            });
            self.new_thread.worktree = None;
            self.new_thread.worktree_base = None;
            self.new_thread.worktree_branch = None;
        }
        self.new_thread.cwd = folder;
        self.remember_fresh_folder();
        if self.composer_provider() != previous {
            self.new_thread.account_profile = if self.composer_provider().is_some_and(|id| id.as_str() == "claude") {
                self.fresh_claude_account()
            } else {
                None
            };
            self.composer.set_model(None);
            self.composer.effort = None;
            self.sync_fresh_provider_permission();
        }
    }

    fn remember_fresh_folder(&mut self) {
        if self.new_thread.cwd.trim().is_empty()
            || hisyocode_core::worktrees::is_scratch_path_str(&self.new_thread.cwd)
        {
            return;
        }
        let folder = hisyocode_core::ui_prefs::FolderChoice {
            cwd: self.new_thread.cwd.clone(),
            location: self.composer_location(),
            remote: self.new_thread.remote.clone(),
        };
        if self.fill.prefs.last_folder.as_ref() != Some(&folder) {
            self.fill.prefs.last_folder = Some(folder);
            if self.desktop_services {
                if let Err(error) = self.save_ui_preferences() {
                    self.last_error = Some(error);
                }
            }
        }
    }

    pub(super) fn set_fresh_location(&mut self, remote: Option<String>, location: Location) {
        let from_model = self.composer_menu == Some(ComposerMenu::Model);
        if from_model && !self.new_composer() {
            if let Err(error) = self.open_new_thread() {
                self.last_error = Some(error);
                return;
            }
            self.toggle_composer_menu(ComposerMenu::Model);
        }
        self.set_fresh_target(remote, location);
        self.remember_fresh_choice();
        if from_model {
            self.picker.location_open = false;
            self.browse_provider(self.composer_provider());
            self.picker.favorites = false;
            self.picker.expanded.clear();
        } else {
            self.focus_composer();
        }
    }

    pub(super) fn current_model_exists(&self, id: &str) -> bool {
        self.new_thread.provider.as_ref().and_then(|provider| self.composer_catalog().get(provider.as_str(), &self.composer_location()))
            .is_none_or(|entry| entry.state == model_catalog::ModelState::Loading
                || entry.models.iter().any(|model| model.matches_id(id)))
    }

    /// いま選んでいる設定を、名前を付けたプリセットにする。
    pub(crate) fn preset_from_choice(&self, name: &str) -> hisyocode_core::presets::Preset {
        let speed = self.fresh_speed().or(self.composer.service_tier);
        hisyocode_core::presets::Preset {
            name: name.into(),
            cwd: self.active_cwd().map(|path| path.display().to_string()).unwrap_or_default(),
            provider: self.composer_provider().map(|id| id.0).unwrap_or_default(),
            model: self.current_model_id().unwrap_or_default(),
            effort: self.chosen_effort().unwrap_or_default(),
            speed: speed.map(|speed| format!("{speed:?}").to_ascii_lowercase()).unwrap_or_default(),
            permission: format!("{:?}", self.current_permission()).to_ascii_lowercase(),
            instructions: String::new(),
        }
    }

    /// 新しいスレッドの入力欄へプリセットの設定を一度に反映する。
    pub(crate) fn apply_preset_choice(&mut self, preset: &hisyocode_core::presets::Preset) {
        self.new_thread.link_provider = false;
        self.new_thread.link_model = false;
        if !preset.cwd.is_empty() {
            let _ = hisyocode_core::presets::touch_folder(&hisyocode_core::sys::home_dir(), &preset.cwd);
            self.set_fresh_folder(preset.cwd.clone());
        }
        if !preset.provider.is_empty() && self.composer_provider().map(|id| id.0) != Some(preset.provider.clone()) {
            let provider = ProviderId(preset.provider.clone());
            self.new_thread.account_profile = self.new_thread.provider_accounts.get(provider.as_str()).cloned().flatten();
            self.new_thread.provider = Some(provider);
            self.new_thread.permission_overridden = false;
        }
        self.composer.set_model((!preset.model.is_empty()).then(|| preset.model.clone()));
        self.composer.effort = (!preset.effort.is_empty()).then(|| parse_reasoning_effort(preset.effort.clone()));
        self.composer.service_tier = match preset.speed.as_str() {
            "normal" => Some(CodexSpeed::Normal),
            "priority" => Some(CodexSpeed::Priority),
            "ultrafast" => Some(CodexSpeed::Ultrafast),
            _ => None,
        };
        let permission = match preset.permission.as_str() {
            "autoedits" => Some(PermissionMode::AutoEdits),
            "autoreview" => Some(PermissionMode::AutoReview),
            "auto" => Some(PermissionMode::Auto),
            "fullaccess" => Some(PermissionMode::FullAccess),
            "supervised" => Some(PermissionMode::Supervised),
            _ => None,
        };
        if let Some(mode) = permission.filter(|mode| self.composer_permissions().contains(mode)) {
            self.new_thread.permission_overridden = true;
            self.composer.permission = mode;
        }
        if !preset.instructions.is_empty() {
            let draft = self.composer.draft.trim_end();
            let text = if draft.is_empty() {
                preset.instructions.clone()
            } else {
                format!("{}\n{draft}", preset.instructions)
            };
            self.composer.set_draft(text);
        }
        self.remember_fresh_choice();
    }

    fn remember_fresh_choice(&mut self) {
        let choice = hisyocode_core::ui_prefs::NewThreadChoice {
            project: self.new_thread.project.clone(),
            account_profile: self.new_thread.account_profile.clone(),
            location: self.composer_location(),
            remote: self.new_thread.remote.clone(),
            provider: self.composer_provider().or_else(|| self.new_thread.provider.clone()),
            model: self.composer.model.clone(),
            effort: self.composer.effort.as_ref().map(reasoning_effort_id),
            service_tier: self.composer.service_tier,
            ultracode: self.composer.ultracode,
            permission: self.composer.permission.clone(),
        };
        if self.fill.prefs.new_thread.as_ref() == Some(&choice) { return; }
        self.fill.prefs.new_thread = Some(choice);
        if self.desktop_services {
            if let Err(error) = self.save_ui_preferences() {
                self.last_error = Some(error);
            }
        }
    }

    fn set_fresh_target(&mut self, remote: Option<String>, location: Location) {
        if self.new_thread.remote != remote
            || self.new_thread.location != location
            || self.composer_location() != location
        {
            let provider = self.composer_provider().or_else(|| self.new_thread.provider.clone());
            self.new_thread.workspace = None;
            self.new_thread.account_profile = None;
            self.new_thread.provider_accounts.clear();
            if remote.is_some() {
                self.new_thread.project = None;
                self.new_thread.ordinary = false;
            }
            self.new_thread.remote = remote;
            self.new_thread.location = location;
            self.new_thread.provider = provider;
            let target = self.composer_location();
            if self.composer_provider().is_some_and(|id| id.as_str() == "claude") {
                self.new_thread.account_profile = self.fresh_claude_account();
            }
            let recent = self.fill.prefs.last_folder.as_ref()
                .filter(|last| last.remote == self.new_thread.remote && last.location == target);
            self.new_thread.cwd = recent.map(|last| last.cwd.clone()).unwrap_or_default();
            self.new_thread.worktree = None;
            self.new_thread.worktree_base = None;
            self.new_thread.worktree_branch = None;
            if self.composer_provider().as_ref() != self.new_thread.provider.as_ref()
                || self.composer.model.as_deref().is_some_and(|id| !self.current_model_exists(id)) {
                self.composer.set_model(None);
                self.composer.effort = None;
            }
            if let Some(remote) = self.remotes.iter_mut().find(|r| Some(&r.remote.id) == self.new_thread.remote.as_ref()) {
                remote.refresh_models();
            } else {
                model_catalog::request_refresh(false);
            }
            self.new_thread.permission_overridden = false;
        }
    }

    pub(super) fn composer_additional_folders(&self, provider: &ProviderId, cwd: &str) -> Vec<String> {
        self.current_workspace()
            .filter(|_| hisyocode_core::workspaces::supports_additional_folders(&provider.0))
            .map(|workspace| workspace.folders()
                .filter(|folder| !same_folder(folder, cwd, &workspace.location))
                .map(str::to_owned)
                .collect())
            .unwrap_or_default()
    }

    fn render_workspace_folder_notice(&self, theme: Theme) -> Option<impl IntoElement> {
        let workspace = self.workspaces.get(self.new_thread.workspace?)?;
        let provider = self.composer_provider()?;
        if workspace.additional_folders.is_empty()
            || hisyocode_core::workspaces::supports_additional_folders(provider.as_str())
        {
            return None;
        }
        Some(crate::ui::error_banner_shell(theme)
            .id("workspace-folder-notice")
            .debug_selector(|| "workspace-folder-notice".into())
            .child(format!("{} は追加フォルダに未対応", crate::live::provider_label(provider.as_str()))))
    }

    fn fresh_start_params(&self) -> Result<(ProviderId, StartParams), String> {
        let cwd = self.new_thread.cwd.trim();
        if cwd.is_empty() && !self.can_start_scratch_thread() {
            return Err("フォルダを選んでください".into());
        }
        if self.new_thread.remote.is_some()
            && !self.fresh_remote().is_some_and(RemotePanel::connected)
        {
            return Err("つながりません".into());
        }
        let provider = self
            .composer_provider()
            .ok_or("選べるプロバイダーがありません")?;
        let selected_permission = self.current_permission();
        let permission = self
            .composer_permissions()
            .into_iter()
            .find(|mode| *mode == selected_permission)
            .unwrap_or(PermissionMode::Supervised);
        let speed = self.fresh_speed();
        let mut model = self.composer.model.clone()
            .filter(|id| self.new_thread.link_model || self.current_model_exists(id));
        if model.is_none() && speed.and_then(CodexSpeed::tier_id).is_some() {
            model = self.current_model().map(|model| model.id.clone());
        }
        let params = StartParams {
            project: self.fresh_project_launch(),
            side_session: false,
            account_profile: if provider.as_str() == "claude" {
                self.fresh_claude_account()
            } else {
                self.new_thread.account_profile.clone().filter(|_| {
                    self.new_thread.provider.as_ref() == Some(&provider) && self.new_thread.remote.is_none()
                        && hisyocode_core::account_profiles::supported(provider.as_str())
                })
            },
            cwd: if cwd.is_empty() { PathBuf::new() } else { PathBuf::from(cwd) },
            additional_folders: if cwd.is_empty() { Vec::new() } else { self.composer_additional_folders(&provider, cwd) },
            model,
            permission_mode: permission,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: speed,
            fork_from_native_id: None,
            effort: self.chosen_effort().filter(|effort| {
                self.current_model().is_some_and(|model| {
                    model.efforts.contains(effort)
                })
            }),
            location: self.composer_location(),
        };
        Ok((provider, params))
    }

    pub(crate) fn can_start_scratch_thread(&self) -> bool {
        self.new_thread.remote.is_none() && matches!(self.composer_location(), Location::Native)
    }

    pub(crate) fn send_fresh_thread(&mut self, open_new: bool) -> Result<(), String> {
        self.send_fresh_prompt(open_new, None)
    }

    pub(super) fn send_fresh_diff_prompt(&mut self, batch: DiffPromptBatch, text: String) -> Result<(), String> {
        self.send_fresh_prompt(false, Some((batch, text)))
    }

    fn send_fresh_prompt(&mut self, open_new: bool, batch: Option<(DiffPromptBatch, String)>) -> Result<(), String> {
        if batch.is_none() {
            self.composer.message()?;
        }
        if batch.is_none() && self.fresh_reservations.contains_key(&self.selection_revision) {
            let images = self.composer_images()?;
            let draft = PromptStash { draft: self.composer.draft.clone(), attachments: self.composer.attachments.clone() };
            let text = if parse_slash(&draft.draft).is_some() { draft.draft.clone() } else { self.composer.prompt_text() };
            self.composer.take_sent()?;
            self.fresh_reservations.get_mut(&self.selection_revision).unwrap()
                .push(FreshFollowup { draft, text, images, at_ms: self.sidebar.now_ms });
            return Ok(());
        }
        // 前の送信でスレッドを開始している途中。下書きは残し、エラーにはしない。
        if self.fresh_starting {
            return if batch.is_some() { Err("スレッドの開始中は送信できません".into()) } else { Ok(()) };
        }
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        let (provider, mut params) = self.fresh_start_params()?;
        self.remember_fresh_choice();
        let workspace = self.new_thread.workspace;
        let (batch, text, images) = if let Some((batch, text)) = batch {
            if self.new_thread.remote.is_some() || self.new_thread.cwd.trim().is_empty() {
                return Err("この PC の作業フォルダを選んでください".into());
            }
            (Some(batch), text, Vec::new())
        } else {
            if parse_slash(&self.composer.draft).is_some() {
                return Err("起動中のスレッドで使えます".into());
            }
            (None, self.composer.prompt_text(), self.composer_images()?)
        };
        let ultracode = self.fresh_ultracode();
        let planning = self.new_thread.plan_mode;
        if let Some(remote) = self.fresh_remote() {
            let draft = self.composer.draft.clone();
            let attachments = self.composer.attachments.clone();
            let remote_id = remote.remote.id.clone();
            let agent = remote.agent();
            let launch_route = remote.launch_route().cloned();
            self.queue_remote(move || {
                let started = (|| -> Result<_, String> {
                    let thread = agent.start(&provider, params.clone())?;
                    let options = TurnOptions { ultracode, service_tier: params.service_tier,
                        plan_mode: planning.then_some(true), ..TurnOptions::default() };
                    let sent = LivePanel::send_input_with_options(&agent, &thread, &text, &images, &options);
                    Ok((remote_id, launch_route, thread, sent))
                })();
                Ok(Box::new(move |root| {
                    root.fresh_starting = false;
                    let (remote_id, launch_route, thread, sent) = started?;
                    let key = ThreadKey(format!("@{remote_id}:{}", thread.0));
                    let plan_result = if planning { root.inherit_fresh_plan_mode(&key) } else { Ok(()) };
                    root.record_remote_launch_route(key.clone(), launch_route);
                    root.save_thread_permission(key.clone(), params.permission_mode);
                    if let Some(effort) = params.effort.as_ref() {
                        root.save_thread_model_effort(key.clone(), None, Some(effort.clone()));
                    }
                    if let Some(speed) = params.service_tier { root.save_thread_speed(key.clone(), speed); }
                    if let Some(on) = ultracode {
                        root.save_thread_ultracode(key.clone(), on);
                    }
                    let workspace_result = root.record_workspace(workspace, key.clone());
                    if let Some(effort) = params.effort {
                        root.launched_efforts.insert(thread.0.clone(), effort);
                    }
                    if root.new_thread.open {
                        let same_draft = root.composer.draft == draft
                            && root.composer.attachments == attachments;
                        root.finish_fresh_thread();
                        root.adopt_thread_draft(key);
                        root.select_remote(remote_id, thread);
                        if sent.is_ok() && same_draft {
                            root.composer.take_sent()?;
                            if open_new {
                                root.open_new_thread()?;
                            }
                        }
                    } else if sent.is_ok() {
                        root.discard_sent_fresh_draft(&PromptStash { draft, attachments });
                    }
                    let result = sent.and(workspace_result).and(plan_result);
                    if let Some(mut batch) = batch {
                        if result.is_ok() {
                            if let DiffPromptBatch::Review(review) = &mut batch {
                                root.carry_diff_review_to_started_thread(review);
                            }
                            return root.complete_diff_prompt_send(batch);
                        }
                        batch.log_result("failed");
                    }
                    result
                }))
            })?;
            self.fresh_starting = true;
            self.remember_fresh_folder();
            self.wake_send_jobs(Self::drive_remote_job);
            return Ok(());
        }
        let worktree = if self.fresh_worktree() {
            let project = self.primary_project()?;
            let branch = self.new_thread.worktree_branch.clone();
            let base = self.new_thread.worktree_base.clone();
            Some(FreshWorktree::Create { project, branch, base })
        } else {
            None
        };
        let supervisor = self.live.supervisor_handle().ok_or("スレッドを開始できません")?;
        let home = self.refresh_home();
        let project = self.new_thread.project.clone();
        let coordinator = params.project.as_ref().is_some_and(|project| project.coordinator);
        let checkpoint_cwd = match &worktree {
            Some(FreshWorktree::Create { project, .. }) => &project.cwd,
            _ => &params.cwd,
        };
        let checkpoint_folders = self.checkpoint_folders(None, checkpoint_cwd);
        let selection = self.selection_revision;
        let draft = batch.is_none().then(|| PromptStash {
            draft: self.composer.draft.clone(),
            attachments: self.composer.attachments.clone(),
        });
        let ordinary = batch.is_none();
        if ordinary {
            self.composer.take_sent()?;
        }
        let job = move || -> Result<RemoteCompletion, String> {
            let reserved = (|| -> Result<ThreadId, String> {
                let id = supervisor.reserve_thread_id().map_err(|error| error.to_string())?;
                if params.cwd.as_os_str().is_empty() {
                    params.cwd = hisyocode_core::worktrees::create_scratch(&home.join(".hisyocode"), &id.0)
                        .map_err(|error| {
                            hisyocode_core::dlog::err("worktrees.scratch", &error.to_string());
                            "作業場所を作れませんでした"
                        })?;
                }
                Ok(id)
            })();
            Ok(Box::new(move |root| {
                let followups = if ordinary {
                    root.fresh_reservations.remove(&selection).unwrap_or_default()
                } else {
                    Vec::new()
                };
                let select = root.selection_revision == selection;
                let prepared = reserved.and_then(|id| {
                    let meta = Self::fresh_thread_meta(&id, &provider, &params);
                    let mut preview = hisyocode_core::event_replay::session_from_events(&id.0, Some(&meta), &[]);
                    preview.started_at = Some(root.sidebar.now_ms);
                    let key = ThreadKey::of(&preview);
                    if planning { root.inherit_fresh_plan_mode(&key)?; }
                    Ok((key, preview))
                });
                let (key, preview) = match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let recovered = draft.into_iter().chain(followups.into_iter().map(|followup| followup.draft))
                            .reduce(super::pending_prompt::merge_recovered_draft);
                        if let Some(recovered) = recovered {
                            root.recover_fresh_draft(recovered);
                        }
                        return Err(error);
                    }
                };
                root.save_thread_permission(key.clone(), params.permission_mode.clone());
                if let Some(speed) = params.service_tier { root.save_thread_speed(key.clone(), speed); }
                if let Some(on) = ultracode {
                    root.save_thread_ultracode(key.clone(), on);
                }
                root.fresh_launches.insert(key.clone(), FreshLaunch { preview, workspace, project, coordinator, state: FreshLaunchState::Starting });
                if select {
                    root.remember_fresh_folder();
                    if ordinary {
                        root.adopt_thread_draft(key.clone());
                    } else {
                        root.claim_thread_draft();
                    }
                    root.finish_fresh_thread();
                }
                let request = FreshLaunchRequest { provider, params, worktree, checkpoint_folders, started: false };
                root.submit_local_fresh(key.clone(), supervisor, request, text, images, open_new, batch, draft, select)?;
                let mut queue_error = None;
                for followup in followups {
                    if let Err(error) = root.enqueue_queue_prompt(key.clone(), &followup.text, followup.images, followup.at_ms) {
                        let current = root.conversation_draft(&key);
                        root.save_conversation_draft(&key, super::pending_prompt::merge_recovered_draft(followup.draft, current));
                        queue_error = Some(error);
                    }
                }
                queue_error.map_or(Ok(()), |error| Err(error.into()))
            }))
        };
        if self.desktop_services {
            if ordinary {
                self.fresh_reservations.entry(selection).or_default();
            }
            self.local_jobs.push(("supervisor.reserve", Box::new(job)));
            self.wake_send_jobs(Self::drive_local_jobs);
            Ok(())
        } else {
            job()?(self)
        }
    }

    pub(super) fn retry_local_fresh(&mut self, key: ThreadKey, open_new: bool) -> Result<(), String> {
        self.composer.message()?;
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        if parse_slash(&self.composer.draft).is_some() {
            return Err("起動中のスレッドで使えます".into());
        }
        let FreshLaunchState::Failed { request, .. } = &self.fresh_launches[&key].state else { return Ok(()) };
        let mut request = *request.clone();
        if !request.started {
            if let Some(mode) = self.saved_thread_permission(&key) {
                request.params.permission_mode = mode;
            }
        }
        let supervisor = self.live.supervisor_handle().ok_or("スレッドを開始できません")?;
        let text = self.composer.prompt_text();
        let images = self.composer_images()?;
        let draft = PromptStash { draft: self.composer.draft.clone(), attachments: self.composer.attachments.clone() };
        self.composer.take_sent()?;
        self.submit_local_fresh(key, supervisor, request, text, images, open_new, None, Some(draft), true)
    }

    fn submit_local_fresh(
        &mut self, key: ThreadKey, supervisor: hisyocode_core::agent::Supervisor,
        mut request: FreshLaunchRequest, text: String, images: Vec<PathBuf>, open_new: bool,
        mut batch: Option<DiffPromptBatch>, draft: Option<PromptStash>, select: bool,
    ) -> Result<(), String> {
        let launch = self.fresh_launches.get_mut(&key).unwrap();
        let id = ThreadId(launch.preview.id.0.clone());
        launch.preview.title = hisyocode_core::titles::from_prompt(&text);
        launch.state = FreshLaunchState::Starting;
        self.list.upsert_provisional(&key, launch.preview.clone());
        if select { self.select_key(&key); }
        if let Some(DiffPromptBatch::Review(batch)) = &mut batch {
            self.carry_diff_review_to_started_thread(batch);
        }
        let pending = self.show_pending_prompt(&key, &text, &images, false);
        let options = TurnOptions {
            send_id: self.track_pending_send(&key, pending),
            service_tier: request.params.service_tier,
            ultracode: self.thread_turn_options(&key).ultracode,
            plan_mode: self.plan_mode_for_thread(&key),
            ..TurnOptions::default()
        };
        let client = self.live.client();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let job = move || -> Result<RemoteCompletion, String> {
            let result = (|| {
                if let Some(worktree) = request.worktree.clone() {
                    match worktree {
                        FreshWorktree::Create { project, branch, base } => match hisyocode_core::agent::delegate::prepare_worktree_with_setup_in(&home, &project.location, &project.cwd, draft.as_ref().map_or(text.as_str(), |draft| &draft.draft), branch, base.as_deref()) {
                            Ok((dir, _, _, _)) => { request.params.cwd = dir; request.worktree = None; }
                            Err(hisyocode_core::agent::delegate::WorktreePrepareError::Setup(failure)) => {
                                request.params.cwd = failure.worktree_path.clone();
                                let source = hisyocode_core::terminal::ProjectDirectory::new(&failure.source_cwd, project.location.clone()).ok();
                                request.worktree = hisyocode_core::terminal::ProjectDirectory::new(&failure.worktree_path, project.location.clone()).ok().and_then(|worktree_root| source.and_then(|source| hisyocode_core::terminal::ProjectDirectory::new(&failure.action_cwd, project.location.clone()).ok().and_then(|action_target| hisyocode_core::terminal::ProjectDirectory::new(&failure.main_repo_cwd, project.location.clone()).ok().map(|main_repo| FreshWorktree::RetrySetup { source, main_repo, worktree_root, action_target }))));
                                let error = failure.summary.clone(); return Err((error, Some(failure)));
                            }
                            Err(hisyocode_core::agent::delegate::WorktreePrepareError::Create(error)) => return Err((error, None)),
                        },
                        FreshWorktree::RetrySetup { source, main_repo, worktree_root, action_target } => match hisyocode_core::worktrees::run_worktree_setup_with_roots(&home, &source, &main_repo, &worktree_root, &action_target) {
                            Ok(_) => { request.params.cwd = worktree_root.cwd.clone(); request.worktree = None; }
                            Err(failure) => { let error = failure.summary.clone(); request.worktree = Some(FreshWorktree::RetrySetup { source, main_repo, worktree_root, action_target }); return Err((error, Some(failure))); }
                        },
                    }
                }
                if !request.started {
                    supervisor.start_reserved(&request.provider, request.params.clone(), id.clone())
                        .map_err(|error| (error.to_string(), None))?;
                    request.started = true;
                }
                let repos = request.checkpoint_folders.load(&request.params.cwd, &request.params.location);
                hisyocode_core::checkpoint::save_for_turn_repos_background_in(
                    &home, &repos, &request.params.location, &hisyocode_core::session::SessionId(id.0.clone()), || Ok(0),
                );
                LivePanel::send_input_with_options(client.as_ref(), &id, &text, &images, &options).map_err(|error| (error, None))
            })();
            hisyocode_core::dlog::kv("agent.fresh.launch", &[
                ("thread", &id.0), ("provider", &request.provider.0),
                ("result", if result.is_ok() { "sent" } else { "failed" }),
            ]);
            Ok(Box::new(move |root| {
                if request.started && request.params.project.as_ref().is_some_and(|project| project.coordinator) {
                    root.reload_agent_projects();
                }
                let selected = root.displayed_key().as_ref() == Some(&key);
                let launch = root.fresh_launches.get_mut(&key).unwrap();
                if let Err((error, setup_failure)) = result {
                    hisyocode_core::dlog::err("agent.fresh.launch", &format!("thread={} {error}", id.0));
                    root.fill.announce_error(&error);
                    if let Some(failure) = &setup_failure { root.last_worktree_setup_failure = Some(failure.clone()); }
                    launch.state = FreshLaunchState::Failed { error: error.clone(), setup_failure, draft, request: Box::new(request) };
                    root.remove_pending_prompt(&key, pending);
                    if let Some(batch) = batch {
                        batch.log_result("failed");
                        return if root.desktop_services { Ok(()) } else { Err(error) };
                    }
                    if selected {
                        root.restore_failed_fresh_draft(&key);
                    }
                    return Ok(());
                }
                launch.state = FreshLaunchState::Sent;
                let workspace = launch.workspace;
                if root.desktop_services && request.params.location == Location::Native {
                    hisyocode_core::account_profiles::remember_launch(
                        &root.refresh_home(),
                        &request.provider.0,
                        &request.params.location,
                        request.params.account_profile.as_deref(),
                    );
                }
                let workspace_result = root.record_local_fresh_launch(&id, key, request.provider, request.params, workspace);
                if !root.desktop_services {
                    root.live.refresh();
                }
                root.refresh_provisional_owned();
                if let Some(batch) = batch {
                    root.complete_diff_prompt_send(batch)?;
                    return workspace_result;
                }
                root.fill.announce(hisyocode_core::announce::sent());
                if selected && open_new && root.composer.draft.is_empty() && root.composer.attachments.is_empty() {
                    root.open_new_thread()?;
                }
                workspace_result
            }))
        };
        if self.desktop_services {
            self.local_jobs.push(("supervisor.start", Box::new(job)));
            self.wake_send_jobs(Self::drive_local_jobs);
            Ok(())
        } else {
            job()?(self)
        }
    }

    pub(super) fn fresh_launch_waiting(&self, key: &ThreadKey) -> bool {
        self.fresh_launches.get(key).is_some_and(|launch| match launch.state {
            FreshLaunchState::Starting => true,
            FreshLaunchState::Failed { .. } => {
                self.active_switch_key(key) == key && self.pending_provider_switch_for(key).is_none()
            }
            FreshLaunchState::Sent => false,
        })
    }

    pub(super) fn fresh_launch_failed(&self, key: &ThreadKey) -> bool {
        self.active_switch_key(key) == key
            && self.fresh_launches.get(key).is_some_and(|launch| matches!(launch.state, FreshLaunchState::Failed { .. }))
    }

    pub(super) fn failed_fresh_switch_anchor(
        &self, key: &ThreadKey,
    ) -> Option<(hisyocode_core::event_replay::ThreadMeta, String)> {
        let FreshLaunch { preview, state: FreshLaunchState::Failed { error, request, .. }, .. } =
            self.fresh_launches.get(key)? else { return None };
        let id = ThreadId(preview.id.0.clone());
        let mut meta = Self::fresh_thread_meta(&id, &request.provider, &request.params);
        meta.title = preview.title.clone();
        Some((meta, error.clone()))
    }

    pub(super) fn restore_failed_fresh_draft(&mut self, key: &ThreadKey) {
        if self.queue_editing.is_some() {
            return;
        }
        let Some(FreshLaunch { state: FreshLaunchState::Failed { draft, .. }, .. }) =
            self.fresh_launches.get_mut(key) else { return };
        if let Some(draft) = draft.take() {
            self.restore_sent_draft(draft);
        }
    }

    pub(super) fn render_archived_worktree_banner(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let record = self.archived_worktree_for_key(&self.displayed_key()?)?;
        let theme = Theme::current();
        let label = if record.had_changes {
            format!("保管した worktree（変更 {} 件）", record.changed_files.len())
        } else {
            "保管した worktree".into()
        };
        let mut banner = crate::ui::popover_surface(theme).id("archived-worktree")
            .flex().flex_wrap().items_center().gap_2().px_2().py_1().text_size(crate::theme::TEXT_SM)
            .child(label);
        for (id, label, command) in [
            ("archived-worktree-diff", "変更を見る", "worktree.showArchivedDiff"),
            ("archived-worktree-restore", "worktree を復元", "worktree.restore"),
        ] {
            banner = banner.child(crate::ui::compact_button(id, label, crate::ui::ButtonVariant::Secondary, false, true, theme)
                .debug_selector(move || id.into())
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                    root.activate_from_button(command, window, cx);
                })));
        }
        Some(banner)
    }

    pub(super) fn render_fresh_launch_status(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let key = self.displayed_key()?;
        if self.active_switch_key(&key) != &key {
            return None;
        }
        let launch = self.fresh_launches.get(&key)?;
        let theme = Theme::current();
        match &launch.state {
            FreshLaunchState::Starting => Some(div().id("fresh-starting")
                .debug_selector(|| "fresh-starting".into()).py_1()
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])).child("開始中…")),
            FreshLaunchState::Failed { error, setup_failure: Some(failure), .. } => {
                let failure = std::sync::Arc::new(failure.clone());
                Some(crate::ui::error_banner_shell(theme)
                    .id("fresh-start-error").debug_selector(|| "fresh-start-error".into())
                    .text_color(rgb(theme.danger)).child(hisyocode_core::i18n::format_error(self.fill.prefs.language, error)).child(crate::ui::compact_button("fresh-start-open-error", hisyocode_core::i18n::ui_label(self.fill.prefs.language, "原因を開く"), crate::ui::ButtonVariant::Ghost, false, true, theme).debug_selector(|| "fresh-start-open-error".into()).on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| { root.last_error = root.open_worktree_setup_failure(&failure).err(); cx.notify(); }))))
            },
            FreshLaunchState::Failed { error, setup_failure: None, .. } => Some(crate::ui::error_banner_shell(theme)
                .id("fresh-start-error").debug_selector(|| "fresh-start-error".into()).text_color(rgb(theme.danger)).child(hisyocode_core::i18n::format_error(self.fill.prefs.language, error))),
            FreshLaunchState::Sent => None,
        }
    }

    pub(super) fn fresh_thread_meta(
        id: &ThreadId, provider: &ProviderId, params: &StartParams,
    ) -> hisyocode_core::event_replay::ThreadMeta {
        hisyocode_core::event_replay::ThreadMeta {
            side_session: params.side_session,
            account_profile: params.account_profile.clone(),
            thread_id: id.0.clone(),
            agent: provider.0.clone(),
            cwd: Some(params.cwd.display().to_string()),
            location: Some(params.location.clone()),
            title: None,
            native_session_id: None,
            model: params.model.clone(),
            parent: None,
        }
    }

    fn record_local_fresh_launch(
        &mut self, id: &ThreadId, key: ThreadKey, provider: ProviderId, params: StartParams,
        workspace: Option<u64>,
    ) -> Result<(), String> {
        self.live.cwd = params.cwd.display().to_string();
        self.live.model = params.model.clone().unwrap_or_default();
        let saved = self.saved_thread_permission(&key);
        let effective = saved.clone().unwrap_or_else(|| params.permission_mode.clone());
        self.live.permission = effective.clone();
        self.live.selected_location = self.live.locations.iter().position(|place| *place == params.location).unwrap_or(0);
        if let Some(index) = self
            .live
            .providers
            .iter()
            .position(|row| row.id == provider)
        {
            self.live.select_provider(index);
        }
        if self.selected_key().as_ref() == Some(&key) {
            self.live.selected_thread = self.live.threads.iter().position(|thread| &thread.thread_id == id);
        }
        let meta = Self::fresh_thread_meta(id, &provider, &params);
        if saved.is_none() {
            self.save_thread_permission(key.clone(), params.permission_mode.clone());
        }
        if let Some(changed) = saved.filter(|mode| *mode != params.permission_mode) {
            let agent = self.live.client();
            let thread = id.clone();
            let owner = Some(key.clone());
            if let Err(error) = self.queue_thread_remote(owner.clone(), move || {
                agent.set_permission_mode(&thread, &changed)?;
                Ok(Box::new(|_| Ok(())))
            }) {
                let _ = self.thread_failed(owner, error);
            }
        }
        if let Some(effort) = params.effort {
            self.save_thread_model_effort(key.clone(), None, Some(effort));
        }
        self.provisional_owned.insert(id.0.clone(), meta);
        self.record_workspace(workspace, key)
    }

    fn finish_fresh_thread(&mut self) {
        self.new_thread = FreshThread::default();
        self.composer.set_model(None);
        self.composer.effort = None;
        self.focus_composer();
    }

    pub(super) fn open_provider_switch_picker(&mut self) -> Result<(), String> {
        if !self.can_switch_provider() {
            return Err("この会話では AI を替えられません".into());
        }
        self.palette.close();
        if self.composer_menu != Some(ComposerMenu::Model) {
            self.open_model_picker();
        }
        let current = self.composer_provider();
        if let Some(tab) = self.composer_provider_tabs().into_iter()
            .find(|tab| tab.disabled.is_none() && Some(&tab.id) != current.as_ref())
        {
            self.browse_provider(Some(tab.id));
        }
        Ok(())
    }

    pub(crate) fn open_model_picker(&mut self) {
        self.toggle_composer_menu(ComposerMenu::Model);
    }

    pub(crate) fn open_folder_picker(&mut self) {
        if self.composer_menu != Some(ComposerMenu::Folder)
            && self.new_thread.open && self.current_workspace().is_some()
        {
            self.toggle_composer_menu(ComposerMenu::WorkspaceFolders);
        } else {
            self.open_generic_folder_picker();
        }
    }

    fn open_generic_folder_picker(&mut self) {
        self.start_folder_picker(self.new_thread.cwd.clone());
    }

    fn workspace_folder_picker_key(&mut self, key: &str) -> bool {
        let Some(workspace) = self.current_workspace() else { return false };
        let other = workspace.additional_folders.len() + 1;
        let index = self.picker.highlight.unwrap_or_else(|| {
            workspace.folders()
                .position(|path| same_folder(path, &self.new_thread.cwd, &workspace.location))
                .unwrap_or(0)
        });
        match key {
            "up" | "down" => {
                let next = if key == "up" { index.saturating_sub(1) } else { (index + 1).min(other) };
                self.picker.highlight = Some(next);
                self.picker.workspace_folder_scroll.scroll_to_item(next);
            }
            "enter" | "space" => {
                let path = workspace.folders().nth(index).map(str::to_owned);
                if let Some(path) = path {
                    self.select_browser_folder(path);
                } else {
                    self.open_generic_folder_picker();
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn start_folder_picker(&mut self, folder: String) {
        self.toggle_composer_menu(ComposerMenu::Folder);
        if self.composer_menu == Some(ComposerMenu::Folder) {
            self.picker.selected_all = false;
            self.picker.folder.start(folder);
        }
    }

    pub(crate) fn focus_effort_picker(&mut self) {
        if self.composer_menu != Some(ComposerMenu::Model) {
            self.toggle_composer_menu(ComposerMenu::Model);
        }
        if self.model_rows_current(&self.picker.rows) {
            self.focus_model_effort(&self.picker.rows.clone());
        } else {
            self.picker.focus_effort_pending = true;
        }
    }
}

fn reasoning_effort_id(effort: &hisyocode_core::session::ReasoningEffort) -> String {
    use hisyocode_core::session::ReasoningEffort::*;
    match effort {
        Minimal => "minimal",
        Low => "low",
        Medium => "medium",
        High => "high",
        XHigh => "xhigh",
        Other(value) => value,
    }
    .to_string()
}

pub(crate) fn parse_reasoning_effort(effort: String) -> hisyocode_core::session::ReasoningEffort {
    use hisyocode_core::session::ReasoningEffort::*;
    match effort.as_str() {
        "minimal" => Minimal,
        "low" => Low,
        "medium" => Medium,
        "high" => High,
        "xhigh" => XHigh,
        _ => Other(effort),
    }
}

/// Claude CLI の ultracode は xhigh + ワークフローなので、xhigh を使えるモデルだけで切り替えられる。
pub(super) fn supports_ultracode(provider: &str, model: &Model) -> bool {
    provider == "claude" && model.efforts.iter().any(|level| level == "xhigh")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_supports_live_model_options() {
        assert!(live_model_options("deepseek"));
    }

    /// 前回の Claude アカウントはテスト間で共有するホームに保存されるので、選び直すテストは順に流す。
    static CLAUDE_ACCOUNT_CHOICE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    use hisyocode_core::agent::FakeScript;
    use hisyocode_core::model_catalog::{ModelList, ModelState};

    #[test]
    fn worktree_setup_failure_can_be_retried_after_the_action_is_fixed() {
        let repo = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(repo.path()).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(repo.path().join("README"), "test").unwrap();
        std::fs::write(repo.path().join(".env"), "secret").unwrap();
        std::fs::write(repo.path().join(".worktreeinclude"), ".env\n").unwrap();
        git(&["add", "README", ".worktreeinclude"]);
        git(&["commit", "-qm", "initial"]);
        let project = hisyocode_core::terminal::ProjectDirectory::new(repo.path(), hisyocode_core::agent::location::Location::Native).unwrap();
        let action = hisyocode_core::project_actions::add(repo.path(), "準備", "sh", vec!["-c".into(), format!("test ! -f '{}/.fail'", repo.path().display())]).unwrap();
        hisyocode_core::project_actions::set_when(repo.path(), &action.id, Some("worktree")).unwrap();
        hisyocode_core::project_actions::set_permission(home.path(), &project, true).unwrap();
        std::fs::write(repo.path().join(".fail"), "fail").unwrap();
        let failure = hisyocode_core::agent::delegate::prepare_worktree_with_setup_in(
            home.path(), &project.location, repo.path(), "retry", Some("retry".into()), None,
        ).unwrap_err();
        let hisyocode_core::agent::delegate::WorktreePrepareError::Setup(failure) = failure else { panic!("setup action should fail") };
        let worktree = failure.worktree_path;
        assert_eq!(std::fs::read_to_string(worktree.join(".env")).unwrap(), "secret");
        std::fs::remove_file(repo.path().join(".fail")).unwrap();
        let worktree_project = hisyocode_core::terminal::ProjectDirectory::new(&worktree, project.location.clone()).unwrap();
        hisyocode_core::worktrees::run_worktree_setup(home.path(), &project, &worktree_project).unwrap();
        assert_eq!(std::fs::read_to_string(worktree.join(".env")).unwrap(), "secret");
        assert!(worktree.is_dir());
        let _ = hisyocode_core::worktrees::remove_managed(&home.path().join(".hisyocode"), &worktree);
    }

    #[test]
    fn dropped_images_files_and_folders_follow_provider_support() {
        let home = tempfile::tempdir().unwrap();
        let image = home.path().join("image.png");
        let pdf = home.path().join("document.pdf");
        let folder = home.path().join("folder");
        std::fs::write(&image, b"image").unwrap();
        std::fs::write(&pdf, b"pdf").unwrap();
        std::fs::create_dir(&folder).unwrap();
        let paths = vec![image.clone(), pdf.clone(), folder.clone()];

        let supported = RootView::check_attachment_paths(paths.clone(), true, true);
        assert_eq!(supported.attachments.len(), 3);
        assert!(supported.error.is_none());
        assert_eq!(supported.attachments.iter().map(|item| item.path.clone()).collect::<Vec<_>>(), paths);
        assert!(supported.attachments[2].is_dir);

        let unsupported = RootView::check_attachment_paths(vec![image.clone(), pdf.clone(), folder.clone()], false, true);
        assert_eq!(unsupported.attachments.len(), 2);
        assert_eq!(unsupported.attachments.iter().map(|item| item.path.clone()).collect::<Vec<_>>(), [pdf, folder]);
        assert!(unsupported.attachments[1].is_dir);
        assert_eq!(unsupported.error.as_deref(), Some(hisyocode_core::agent::IMAGE_UNSUPPORTED));
    }

    fn complete_model_picker_fixture(root: &mut RootView, prefs: ModelPrefs) {
        root.refresh.frame.model_prefs = Some((root.settings.data_generation, Arc::new(prefs)));
        let source = root.model_rows_source().unwrap();
        let (_, rows) = source.filter.rows(root.composer_catalog(), &source.prefs);
        root.picker.model_source = Some(source);
        root.picker.rows = Arc::new(rows);
        root.picker.rows_list = root.shown_model_list();
    }

    #[test]
    fn attachment_jobs_apply_in_request_order_and_do_not_touch_a_replaced_draft() {
        let target = |epoch| AttachmentTarget {
            scope: super::super::file_preview::FileTabScope::Unselected,
            location: Location::Native, remote: None, epoch, queue_edit: None,
        };
        let make = |name: &str| AttachmentResult {
            attachments: vec![Attachment { path: name.into(), bytes: 1, is_dir: false }],
            ..Default::default()
        };
        let mut jobs = AttachmentJobs::default();
        let first = jobs.begin(target(1));
        let second = jobs.begin(target(1));
        assert!(jobs.finish(second, &target(1), make("second")).is_empty());
        let ordered = jobs.finish(first, &target(1), make("first"));
        assert_eq!(ordered.into_iter().map(|outcome| outcome.attachments[0].path.clone()).collect::<Vec<_>>(),
            [PathBuf::from("first"), PathBuf::from("second")]);
        let previous = jobs.begin(target(1));
        let current = jobs.begin(target(2));
        assert!(jobs.finish(previous, &target(2), make("obsolete")).is_empty());
        let outcome = jobs.finish(current, &target(2), make("current"));
        assert_eq!(outcome[0].attachments[0].path, PathBuf::from("current"));
    }

    #[gpui::test]
    fn send_waits_for_earlier_attachment_validation(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("instruction.txt");
        std::fs::write(&path, "detail").unwrap();
        let view = cx.new(|_| {
            let row = super::super::tests::session("attach-and-send", "添付", TurnStatus::Running);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.composer.set_draft("添付を読んでください");
            root
        });
        view.update(cx, |root, cx| {
            let path = path.clone();
            root.schedule_attachment(cx, move || RootView::check_attachment_paths(vec![path], true, false));
            root.dispatch("composer.send").unwrap();
            assert!(root.queue_items().is_empty());
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            let items = root.queue_items();
            assert_eq!(items.len(), 1);
            assert!(items[0].text.contains(path.to_str().unwrap()));
            assert!(root.composer.attachments.is_empty());
        });
    }

    #[gpui::test]
    fn model_picker_only_activates_rows_from_the_current_query(cx: &mut gpui::TestAppContext) {
        let clock = cx.executor();
        let view = cx.new(|_| {
            let mut root = RootView::new();
            catalog(&mut root, "codex", Location::Native, vec![
                model("first-model", "First Model", true),
                model("second-model", "Second Model", false),
            ]);
            root.open_model_picker();
            root
        });
        view.update(cx, |root, cx| {
            root.set_picker_query("first".into());
            root.sync_settings_data(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| root.sync_model_picker(cx));
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        let old = view.update(cx, |root, cx| {
            let rows = root.current_model_rows();
            assert_eq!(rows.len(), 1);
            root.set_picker_query("second".into());
            assert!(!root.model_rows_current(&rows));
            root.handle_key("ctrl-1").unwrap();
            assert!(root.composer.model.is_none());
            root.sync_model_picker(cx);
            rows
        });
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert!(!root.model_rows_current(&old));
            root.handle_key("ctrl-1").unwrap();
            assert_eq!(root.composer.model.as_deref(), Some("second-model"));
        });
    }

    #[gpui::test]
    fn model_rows_stay_visible_and_clickable_while_the_catalog_reloads(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.live = fake_live();
            root.open_new_thread().unwrap();
            catalog(&mut root, "codex", Location::Native, vec![
                model("first-model", "First Model", true),
                model("second-model", "Second Model", false),
            ]);
            root.open_model_picker();
            root.picker.tab = Some(ProviderId("codex".into()));
            root
        });
        cx.simulate_resize(gpui::size(px(1024.), px(720.)));
        view.update(cx, |root, cx| {
            complete_model_picker_fixture(root, ModelPrefs::default());
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("picker-row-1").is_some());

        view.update(cx, |root, cx| {
            root.models.revision += 1;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| assert!(root.picker.model_job.is_some()));
        let row = cx.debug_bounds("picker-row-1").expect("前の行").center();
        cx.simulate_click(row, gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.composer.model.as_deref(), Some("second-model")));
    }

    fn model(id: &str, name: &str, is_default: bool) -> Model {
        Model {
            id: id.into(),
            name: name.into(),
            is_default,
            resolved_id: None,
            efforts: vec!["low".into(), "high".into()],
            default_effort: None,
            ..Model::default()
        }
    }

    #[test]
    fn saved_thread_permission_reaches_queue_sends_and_reconnects() {
        use hisyocode_core::session::{AgentKind, SessionId};
        let mut session = hisyocode_core::event_replay::session_from_events("h-agy", None, &[]);
        session.id = SessionId("h-agy".into());
        session.agent = AgentKind::Other("agy".into());
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        // アプリを起動し直した直後: turn_options も前回の起動情報も無い。
        assert!(root.turn_options.get(&key).is_none());
        root.save_thread_permission(key.clone(), PermissionMode::FullAccess);
        assert_eq!(root.thread_turn_options(&key).permission_mode, Some(PermissionMode::FullAccess));
        assert_eq!(root.session_permission(&session), PermissionMode::FullAccess);
    }

    #[test]
    fn reopened_claude_session_restores_effort_and_keeps_explicit_permission() {
        use hisyocode_core::{session::{AgentKind, SessionId}, ui_prefs::NewThreadChoice};
        let mut session = hisyocode_core::event_replay::session_from_events("h-claude", None, &[]);
        session.id = SessionId("h-claude".into());
        session.agent = AgentKind::Claude;
        let key = ThreadKey::of(&session);
        let mut before = RootView::with_sessions(vec![session.clone()]);
        before.save_thread_model_effort(key.clone(), Some("opus".into()), Some("high".into()));
        before.save_thread_permission(key.clone(), PermissionMode::Supervised);
        let saved = serde_json::to_string(&before.sidebar.store).unwrap();

        let mut after = RootView::with_sessions(vec![session]);
        after.list.select(0);
        after.fill.prefs.new_thread = Some(NewThreadChoice {
            project: None,
            account_profile: None, location: Location::Native, remote: None,
            provider: Some(ProviderId("claude".into())), model: None, effort: None, service_tier: None, ultracode: false,
            permission: PermissionMode::Auto,
        });
        assert_eq!(after.current_permission(), PermissionMode::Auto);
        assert_eq!(after.thread_turn_options(&key).permission_mode, Some(PermissionMode::Auto));

        after.sidebar.store = serde_json::from_str(&saved).unwrap();
        assert_eq!(after.current_permission(), PermissionMode::Supervised);
        assert_eq!(after.current_model_id().as_deref(), Some("opus"));
        assert_eq!(after.chosen_effort().as_deref(), Some("high"));
        assert_eq!(after.thread_turn_options(&key).effort.as_deref(), Some("high"));
    }

    #[test]
    fn reopened_wsl_model_uses_the_catalog_display_name() {
        use hisyocode_core::session::{AgentKind, SessionId};
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let mut session = hisyocode_core::event_replay::session_from_events("h-model", None, &[]);
        session.id = SessionId("h-model".into());
        session.agent = AgentKind::Codex;
        session.location = Some(location.clone());
        session.model.model = Some("gpt-6.2-sol".into());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        catalog(&mut root, "codex", location, vec![Model {
            id: "sol".into(), resolved_id: Some("gpt-6.2-sol".into()), name: "GPT-6.2-Sol".into(),
            is_default: false, efforts: Vec::new(),
            default_effort: None,
            ..Model::default()
        }]);
        assert_eq!(root.current_model_label().as_deref(), Some("GPT-6.2-Sol"));
        root.list.sessions[0].model.model = Some("unknown-model".into());
        assert_eq!(root.current_model_label().as_deref(), Some("unknown-model"));
    }

    #[test]
    fn claude_alias_shows_its_resolved_version_in_the_composer_and_picker_model() {
        use hisyocode_core::session::{AgentKind, SessionId};
        let mut session =
            hisyocode_core::event_replay::session_from_events("h-claude-model", None, &[]);
        session.id = SessionId("h-claude-model".into());
        session.agent = AgentKind::Claude;
        session.model.model = Some("opus".into());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        let opus = Model {
            id: "opus".into(),
            name: "Opus 5.5".into(),
            resolved_id: Some("claude-opus-5-5".into()),
            ..Model::default()
        };
        catalog(&mut root, "claude", Location::Native, vec![opus.clone()]);

        assert_eq!(root.current_model_label().as_deref(), Some("Opus 5.5"));
        assert_eq!(opus.display_name(), "Opus 5.5");
        assert_eq!(root.list.sessions[0].model.model.as_deref(), Some("opus"));
    }

    fn catalog(root: &mut RootView, provider: &str, location: Location, models: Vec<Model>) {
        root.models.entries.push(ModelList {
            provider: provider.into(),
            location,
            models,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: None,
        });
    }

    fn fake_live() -> LivePanel {
        let mut script = FakeScript::new("native");
        script.provider_id = Some("codex".into());
        LivePanel::fake(script)
    }

    #[test]
    fn sakana_can_be_selected_without_a_model() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        root.new_thread.cwd = "/tmp/example".into();
        root.composer.set_model(Some("previous-model".into()));
        root.composer.effort = Some(parse_reasoning_effort("high".into()));
        let sakana = ProviderId("sakana".into());
        catalog(&mut root, "sakana", Location::Native, Vec::new());
        root.open_model_picker();
        root.browse_provider(Some(sakana.clone()));
        root.picker.focus = PickerFocus::Providers;
        root.handle_key("enter").unwrap();
        let (provider, params) = root.fresh_start_params().unwrap();
        assert_eq!(provider, sakana);
        assert_eq!(params.model, None);
        assert_eq!(params.effort, None);
        assert_eq!(root.composer_menu, None);
    }

    #[gpui::test]
    fn account_profile_picker_sets_launch_and_saved_thread(cx: &mut gpui::TestAppContext) {
        let _choice = CLAUDE_ACCOUNT_CHOICE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for (provider_name, selector) in [("codex", "codex-profile-2"), ("claude", "claude-profile-2")] {
            let home = hisyocode_core::sys::home_dir();
            let profiles = home.join(".hisyocode").join(format!("{provider_name}-profiles"));
            for name in ["personal", "work"] { std::fs::create_dir_all(profiles.join(name)).unwrap(); }
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut root = RootView::with_sessions(vec![]);
                let mut script = FakeScript::new("native");
                script.provider_id = Some(provider_name.into());
                root.live = LivePanel::fake(script);
                root.open_new_thread().unwrap();
                root.new_thread.cwd = home.display().to_string();
                catalog(&mut root, provider_name, Location::Native, vec![model("ready", "Ready", true)]);
                root.open_model_picker();
                root.browse_provider(Some(ProviderId(provider_name.into())));
                root
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            view.read_with(cx, |root, _| assert!(root.fresh_start_params().unwrap().1.account_profile.is_none()));
            let work = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(work.center(), gpui::Modifiers::default());
            view.read_with(cx, |root, _| {
                let (provider, params) = root.fresh_start_params().unwrap();
                let prefs_home = tempfile::tempdir().unwrap();
                hisyocode_core::ui_prefs::save(prefs_home.path(), &root.fill.prefs).unwrap();
                let prefs = hisyocode_core::ui_prefs::load(prefs_home.path());
                assert_eq!(prefs.new_thread.unwrap().account_profile, params.account_profile);
                assert_eq!(params.account_profile.as_deref(), Some("work"));
                let thread = ThreadId(format!("h-profile-{provider_name}"));
                let meta = RootView::fresh_thread_meta(&thread, &provider, &params);
                hisyocode_core::event_replay::save_meta(&home, &meta).unwrap();
                let session = root.provisional_session(&meta);
                let (restored, _, _) = hisyocode_core::event_replay::owned_restart_params(
                    &home, &thread, &session, PermissionMode::Supervised,
                ).unwrap();
                assert_eq!(restored.account_profile, params.account_profile);
            });
            if provider_name == "claude" {
                assert_eq!(hisyocode_core::account_profiles::last_claude(&home, &Location::Native).as_deref(), Some("work"));
                let normal = cx.debug_bounds("claude-profile-0").unwrap();
                cx.simulate_click(normal.center(), gpui::Modifiers::default());
                assert_eq!(hisyocode_core::defaults::load(&home).providers["claude"].account.as_deref(), Some(""));
                assert_eq!(hisyocode_core::event_replay::load_meta(&home, "h-profile-claude").unwrap().account_profile.as_deref(), Some("work"));
            }
        }
    }

    #[test]
    fn repeated_account_picks_run_only_the_last_one_after_the_current_switch() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.desktop_services = true;
        root.picker.thread_account = Some(ThreadAccount {
            thread: ThreadId("h-missing".into()), provider: ProviderId("codex".into()), location: Location::Native,
            cwd: "/work".into(), native_id: "native".into(), current: None,
        });
        let pick = |root: &mut RootView, name: Option<&str>| root.switch_thread_account(name.map(str::to_owned)).unwrap();
        let finish = |root: &mut RootView| {
            let (name, run) = root.manual_jobs.pop_front().unwrap();
            assert_eq!(name, "thread.account");
            let apply = run().ok().unwrap();
            apply(root)
        };
        pick(&mut root, None);
        assert!(root.manual_jobs.is_empty() && root.switching_account().is_none());

        for name in ["work", "work", "spare", "sub", "sub"] { pick(&mut root, Some(name)); }
        assert_eq!(root.manual_jobs.len(), 1);
        assert_eq!(root.switching_account(), Some(Some("sub")));
        // 途中の失敗は出さず、最後に選んだ方へ進む。
        finish(&mut root).unwrap();
        assert_eq!(root.manual_jobs.len(), 1);
        assert_eq!(root.switching_account(), Some(Some("sub")));

        // 元のアカウントに戻したら、続きは無い。
        pick(&mut root, None);
        assert_eq!(root.switching_account(), Some(None));
        let _ = finish(&mut root);
        assert!(root.manual_jobs.is_empty() && root.switching_account().is_none());
        assert_eq!(root.picker.thread_account.as_ref().unwrap().current, None);
    }

    #[test]
    fn provider_switch_restores_saved_account_for_the_selected_provider() {
        use hisyocode_core::ui_prefs::NewThreadChoice;

        let home = tempfile::tempdir().unwrap();
        let mut root = RootView::with_startup(
            vec![], Default::default(), Settings::with_pairing_file(home.path().join(".hisyocode/pairing")),
        );
        root.load_phone_test_home(home.path().to_path_buf());
        root.live = fake_live();
        root.live.providers.push(hisyocode_core::agent::ProviderInfo {
            id: ProviderId("claude".into()),
            ..root.live.providers[0].clone()
        });
        root.fill.prefs.new_thread = Some(NewThreadChoice {
            project: None,
            service_tier: None,
            account_profile: Some("work".into()),
            location: Location::Native,
            remote: None,
            provider: Some(ProviderId("codex".into())),
            model: Some("gpt".into()),
            effort: Some("medium".into()),
            ultracode: false,
            permission: PermissionMode::Auto,
        });
        root.refresh.frame.defaults.providers.insert("codex".into(), hisyocode_core::defaults::ProviderDefaults {
            account: Some("other".into()),
            ..Default::default()
        });
        root.open_new_thread().unwrap();
        assert_eq!(root.new_thread.account_profile.as_deref(), Some("work"));
        root.new_thread.cwd = home.path().display().to_string();
        catalog(&mut root, "claude", Location::Native, vec![model("opus", "Opus", true)]);
        catalog(&mut root, "codex", Location::Native, vec![model("gpt", "GPT", true)]);
        root.open_model_picker();

        assert!(root.activate_model_row(0, PickerRow::Model(ModelRow {
            provider: ProviderId("claude".into()),
            model: model("opus", "Opus", true),
            favorite: false,
            recent_rank: None,
            recent_order_rank: None,
        })));
        assert_eq!(root.new_thread.account_profile, None);
        assert!(root.activate_model_row(0, PickerRow::Model(ModelRow {
            provider: ProviderId("codex".into()),
            model: model("gpt", "GPT", true),
            favorite: false,
            recent_rank: None,
            recent_order_rank: None,
        })));
        assert_eq!(root.new_thread.account_profile.as_deref(), Some("work"));
    }

    #[gpui::test]
    fn account_picker_moves_an_existing_conversation_to_another_account(cx: &mut gpui::TestAppContext) {
        let _choice = CLAUDE_ACCOUNT_CHOICE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        use hisyocode_core::session::AgentKind;
        let home = hisyocode_core::sys::home_dir();
        let profiles = home.join(".hisyocode/claude-profiles");
        for name in ["personal", "work"] { std::fs::create_dir_all(profiles.join(name)).unwrap(); }
        hisyocode_core::account_profiles::AccountHome::for_location(&home, &Location::Native).unwrap()
            .set_label("claude", Some("work"), "仕事用").unwrap();
        let native = "7d1c2f4e-5a6b-4c8d-9e0f-1a2b3c4d5e6f";
        let cwd = home.join("switch-account-project");
        let project: String = cwd.to_string_lossy().chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let claude = hisyocode_core::provider_paths::ProviderPaths::native(&home).claude().to_owned();
        let transcript = claude.join("projects").join(&project).join(format!("{native}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();
        let thread = ThreadId("h-switch-account".into());
        let meta = hisyocode_core::event_replay::ThreadMeta {
            side_session: false,
            account_profile: None, thread_id: thread.0.clone(), agent: "claude".into(),
            cwd: Some(cwd.to_string_lossy().into_owned()), location: Some(Location::Native), title: None,
            native_session_id: Some(native.into()), model: None, parent: None,
        };
        hisyocode_core::event_replay::save_meta(&home, &meta).unwrap();
        let mut session = hisyocode_core::event_replay::session_from_events(&thread.0, Some(&meta), &[]);
        session.id.0 = thread.0.clone();
        session.agent = AgentKind::Claude;
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session.clone()]);
            let mut script = FakeScript::new(native);
            script.provider_id = Some("claude".into());
            root.live = LivePanel::fake(script);
            root.list.select(0);
            catalog(&mut root, "claude", Location::Native, vec![model("ready", "Ready", true)]);
            root.open_model_picker();
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        draw(cx);
        view.read_with(cx, |root, _| assert_eq!(root.account_label("claude", Some("work")), "仕事用"));
        let work = cx.debug_bounds("claude-profile-2").expect("accounts in an existing thread");
        cx.simulate_click(work.center(), gpui::Modifiers::default());
        let saved = hisyocode_core::event_replay::load_meta(&home, &thread.0).unwrap();
        assert_eq!(saved.account_profile.as_deref(), Some("work"));
        let copied = profiles.join("work/projects").join(&project).join(format!("{native}.jsonl"));
        assert_eq!(std::fs::read(&copied).unwrap(), std::fs::read(&transcript).unwrap());
        let (params, _) = hisyocode_core::event_replay::owned_start_params(
            &home, &thread, &session, PermissionMode::Supervised, &Default::default(), true,
        ).unwrap();
        assert_eq!(params.account_profile.as_deref(), Some("work"));
        assert_eq!(params.resume_native_id.as_deref(), Some(native));

        // The next send resumes with the new account. Switching back stops that process first.
        view.update(cx, |root, _| {
            root.live.resume_session_with_options(&home, &session, &Default::default(), PermissionMode::Supervised).unwrap();
            let supervisor = root.live.supervisor_handle().unwrap();
            assert_eq!(supervisor.start_meta(&thread).unwrap().1.account_profile.as_deref(), Some("work"));
            assert_eq!(root.picker.thread_account.as_ref().unwrap().current.as_deref(), Some("work"));
        });
        draw(cx);
        let default = cx.debug_bounds("claude-profile-0").unwrap();
        cx.simulate_click(default.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            let supervisor = root.live.supervisor_handle().unwrap();
            assert!(supervisor.status(&thread).unwrap().is_exited());
            assert!(supervisor.start_meta(&thread).unwrap().1.account_profile.is_none());
            assert!(root.live.thread_info(&thread.0).is_some_and(|row| !row.status.is_exited()));
            assert!(root.last_error.is_none());
        });
        view.update(cx, |root, _| {
            assert_eq!(root.live.resume_session_with_options(
                &home, &session, &Default::default(), PermissionMode::Supervised,
            ).unwrap(), thread);
            assert!(!root.live.supervisor_handle().unwrap().status(&thread).unwrap().is_exited());
        });
        assert!(hisyocode_core::event_replay::load_meta(&home, &thread.0).unwrap().account_profile.is_none());

        // A missing record keeps the account.
        std::fs::remove_file(&transcript).unwrap();
        std::fs::remove_file(&copied).unwrap();
        let work = cx.debug_bounds("claude-profile-2").unwrap();
        cx.simulate_click(work.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert_eq!(root.last_error.as_deref(), Some("Claude の会話ファイルが見つかりません"));
        });
        assert!(hisyocode_core::event_replay::load_meta(&home, &thread.0).unwrap().account_profile.is_none());
    }

    #[test]
    fn effort_is_blank_when_the_model_reports_no_default() {
        let mut root = RootView::with_sessions(vec![]);
        root.open_new_thread().unwrap();
        root.new_thread.provider = Some(ProviderId("claude".into()));
        // Claude はモデルの既定の思考量を返さない。
        catalog(&mut root, "claude", Location::Native, vec![model("opus", "Opus 5.5", true)]);
        assert_eq!(root.current_effort(), None);
        assert_eq!(root.displayed_effort().as_deref(), Some(""));
        root.composer.effort = Some(parse_reasoning_effort("high".into()));
        assert_eq!(root.displayed_effort().as_deref(), Some("high"));
        let mut root = RootView::with_sessions(vec![]);
        root.open_new_thread().unwrap();
        root.new_thread.provider = Some(ProviderId("claude".into()));
        catalog(&mut root, "claude", Location::Native, vec![Model { efforts: Vec::new(), ..model("haiku", "Haiku", true) }]);
        assert_eq!(root.displayed_effort(), None);
    }

    #[test]
    fn wsl_account_follows_the_selected_location_into_start_and_resume() {
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        root.set_fresh_target(None, location.clone());
        root.new_thread.cwd = "/home/me/work".into();
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.new_thread.account_profile = Some("work".into());
        catalog(&mut root, "codex", location.clone(), vec![model("ready", "Ready", true)]);
        let (provider, params) = root.fresh_start_params().unwrap();
        assert_eq!(params.location, location);
        assert_eq!(params.account_profile.as_deref(), Some("work"));
        let thread = ThreadId("h-wsl-account".into());
        let meta = RootView::fresh_thread_meta(&thread, &provider, &params);
        let home = tempfile::tempdir().unwrap();
        hisyocode_core::event_replay::save_meta(home.path(), &meta).unwrap();
        let session = root.provisional_session(&meta);
        let (restored, _, _) = hisyocode_core::event_replay::owned_restart_params(
            home.path(), &thread, &session, PermissionMode::Supervised,
        ).unwrap();
        assert_eq!(restored.location, location);
        assert_eq!(restored.account_profile, params.account_profile);
        root.set_fresh_target(None, Location::Wsl { distro: "Debian".into() });
        assert!(root.new_thread.account_profile.is_none());
    }

    #[gpui::test]
    fn test_window_raw_handles_are_reported_as_unsupported(cx: &mut gpui::TestAppContext) {
        let (_view, cx) = cx.add_window_view(|_, _| RootView::new());
        let (window_handle, display_handle) = cx.update(|window, _| {
            (
                raw_window_handle::HasWindowHandle::window_handle(window).err(),
                raw_window_handle::HasDisplayHandle::display_handle(window).err(),
            )
        });

        assert!(matches!(window_handle, Some(raw_window_handle::HandleError::NotSupported)));
        assert!(matches!(display_handle, Some(raw_window_handle::HandleError::NotSupported)));
    }

    #[gpui::test]
    fn provider_rows_keep_equal_height_below_location_in_light_and_dark(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.live = fake_live();
            root.open_new_thread().unwrap();
            let location = Location::Wsl { distro: "Ubuntu-with-a-long-name".into() };
            root.new_thread.location = location.clone();
            catalog(&mut root, "codex", location.clone(), vec![model("ready", "Ready", true)]);
            for provider in ["agy", "claude"] {
                root.models.entries.push(ModelList {
                    provider: provider.into(),
                    location: location.clone(),
                    models: Vec::new(),
                    state: ModelState::Unavailable,
                    failure: Some("not_installed".into()),
                    fetched_at_ms: None,
                });
            }
            root.open_model_picker();
            root
        });
        for (light, width) in [(false, 1024.), (true, 520.)] {
            cx.simulate_resize(gpui::size(px(width), px(720.)));
            view.update(cx, |root, _| root.settings.light = light);
            let control_height = cx.update(|window, cx| {
                window.draw(cx).clear();
                crate::theme::CONTROL_H.to_pixels(window.rem_size())
            });
            let place = cx.debug_bounds("model-picker-place").unwrap();
            let mut rows = ["picker-provider-agy", "picker-provider-claude", "picker-provider-codex"]
                .map(|id| cx.debug_bounds(id).unwrap());
            rows.sort_by(|a, b| a.top().partial_cmp(&b.top()).unwrap());
            for row in rows {
                assert_eq!(row.size.height, control_height);
                assert!(row.top() >= place.bottom());
            }
            assert!(rows.windows(2).all(|pair| pair[0].bottom() <= pair[1].top()));
        }
    }

    #[test]
    fn picker_search_ranks_exact_names_matches_provider_slug_and_all_tokens() {
        let rows = vec![
            ModelRow {
                provider: ProviderId("opencode".into()),
                model: model("openai/gpt-6-mini", "GPT 6 Mini", false),
                favorite: true,
            recent_rank: None,
            recent_order_rank: None,
            },
            ModelRow {
                provider: ProviderId("codex".into()),
                model: model("gpt-6", "GPT 6", true),
                favorite: false,
            recent_rank: None,
            recent_order_rank: None,
            },
            ModelRow {
                provider: ProviderId("opencode".into()),
                model: model("anthropic/sonnet", "Sonnet", true),
                favorite: false,
            recent_rank: None,
            recent_order_rank: None,
            },
        ];
        let ids = |query| {
            ranked_models(rows.clone(), query)
                .into_iter()
                .map(|row| row.model.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(" GPT 6 "), ["gpt-6", "openai/gpt-6-mini"]);
        assert_eq!(ids("opencode sonnet"), ["anthropic/sonnet"]);
        assert_eq!(ids("openai mini"), ["openai/gpt-6-mini"]);
        assert!(ids("sonnet missing").is_empty());
    }

    #[test]
    fn picker_provider_shortcuts_skip_disabled_and_model_keys_skip_group_headings() {
        let codex = ProviderId("codex".into());
        let opencode = ProviderId("opencode".into());
        let devin = ProviderId("devin".into());
        let tabs = vec![
            ProviderTab {
                id: codex.clone(),
                disabled: None,
                missing: false,
                in_scope: true,
            },
            ProviderTab {
                id: devin,
                disabled: Some("利用できません".into()),
                missing: false,
                in_scope: true,
            },
            ProviderTab {
                id: opencode.clone(),
                disabled: None,
                missing: false,
                in_scope: true,
            },
        ];
        assert_eq!(
            adjacent_provider(&tabs, Some(&codex), true),
            Some(opencode.clone())
        );
        assert_eq!(adjacent_provider(&tabs, Some(&codex), false), None);
        assert_eq!(
            adjacent_provider(&tabs, None, false),
            Some(opencode.clone())
        );
        let rows = vec![
            PickerRow::Group("openai".into(), true, 1),
            PickerRow::Model(ModelRow {
                provider: opencode,
                model: model("openai/gpt-6", "GPT 6", false),
                favorite: false,
            recent_rank: None,
            recent_order_rank: None,
            }),
        ];
        assert_eq!(jump_row(&rows, 1), Some(1));
        assert_eq!(jump_row(&rows, 0), None);
        assert_eq!(jump_row(&rows, 2), None);
    }

    #[test]
    fn picker_fresh_can_switch_and_existing_thread_keeps_provider_and_location() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        let codex = ProviderId("codex".into());
        let opencode = ProviderId("opencode".into());
        let info = root.live.providers[0].clone();
        root.live
            .providers
            .push(hisyocode_core::agent::ProviderInfo {
                id: opencode.clone(),
                ..info
            });
        root.open_new_thread().unwrap();
        assert!(root
            .composer_provider_tabs()
            .iter()
            .any(|tab| tab.id.as_str() == "devin" && tab.disabled.is_some()));
        catalog(
            &mut root,
            "Codex",
            Location::Native,
            vec![model("gpt-6", "GPT 6", true)],
        );
        catalog(
            &mut root,
            "OpenCode",
            Location::Native,
            vec![model("openai/gpt-6", "GPT 6", true)],
        );
        root.toggle_composer_menu(ComposerMenu::Model);
        root.handle_key("ctrl-shift-down").unwrap();
        assert_eq!(root.picker.tab.as_ref(), Some(&opencode));
        assert_eq!(root.composer_provider().as_ref(), Some(&codex));
        root.type_text("opencode");
        complete_model_picker_fixture(&mut root, ModelPrefs::default());
        root.handle_key("ctrl-1").unwrap();
        assert_eq!(root.composer_provider().as_ref(), Some(&opencode));
        assert_eq!(root.focus, Focus::Composer);
        assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
        root.close_new_thread();

        root.live.cwd = "/tmp/example".into();
        root.live.start().unwrap();
        root.live.select_thread(0);
        root.toggle_composer_menu(ComposerMenu::Model);
        root.type_text("opencode");
        let tabs = root.composer_provider_tabs();
        assert!(tabs
            .iter()
            .any(|tab| tab.id == opencode && tab.disabled.is_some()));
        assert!(root.picker_rows(&tabs, &ModelPrefs::default()).is_empty());
        assert_eq!(root.composer_provider().as_ref(), Some(&codex));
        assert_eq!(root.composer_location(), Location::Native);
    }

    #[test]
    fn provider_switch_picker_opens_confirmation_from_an_existing_local_thread() {
        let home = tempfile::tempdir().unwrap();
        let session = super::super::tests::session("base", "会話", hisyocode_core::session::TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(home.path().to_owned());
        root.list.select(0);
        root.live = fake_live();
        let provider = ProviderId("claude".into());
        let info = root.live.providers[0].clone();
        root.live.providers.push(hisyocode_core::agent::ProviderInfo { id: provider.clone(), ..info });
        catalog(&mut root, "claude", Location::Native, vec![model("sonnet", "Sonnet", true)]);

        root.open_provider_switch_picker().unwrap();
        assert_eq!(root.picker.tab.as_ref(), Some(&provider));
        let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
        let (index, row) = rows.into_iter().enumerate()
            .find(|(_, row)| matches!(row, PickerRow::Model(model) if model.provider == provider)).unwrap();
        assert!(root.activate_model_row(index, row));
        assert_eq!(root.composer_provider().unwrap().as_str(), "codex");
        assert!(root.pending_provider_switch().is_none());
        root.handle_key("enter").unwrap();
        assert_eq!(root.composer_provider().as_ref(), Some(&provider));
        assert_eq!(root.current_model_id().as_deref(), Some("sonnet"));
    }

    #[test]
    fn picker_previews_catalog_efforts_and_stays_open_when_selecting() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        let claude = ProviderId("claude".into());
        root.live.providers.push(hisyocode_core::agent::ProviderInfo {
            id: claude.clone(),
            ..root.live.providers[0].clone()
        });
        root.open_new_thread().unwrap();
        let codex_levels = ["low", "medium", "high", "xhigh", "max", "ultra"];
        let opus_levels = ["low", "medium", "high", "xhigh", "max"];
        let sonnet_levels = ["low", "medium", "high", "max"];
        let fixture = |id, levels: &[&str], default: Option<&str>| Model {
            efforts: levels.iter().map(|level| (*level).into()).collect(),
            default_effort: default.map(str::to_owned),
            ..model(id, id, false)
        };
        catalog(&mut root, "codex", Location::Native, vec![
            fixture("gpt-6-sol", &codex_levels, Some("medium")),
        ]);
        catalog(&mut root, "claude", Location::Native, vec![
            fixture("opus", &opus_levels, Some("high")),
            fixture("sonnet", &sonnet_levels, Some("medium")),
            fixture("no-effort", &[], None),
        ]);
        root.open_model_picker();
        root.browse_provider(Some(ProviderId("codex".into())));
        complete_model_picker_fixture(&mut root, ModelPrefs::default());
        root.handle_key("down").unwrap();
        root.handle_key("enter").unwrap();
        assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
        assert_eq!(root.current_model_id().as_deref(), Some("gpt-6-sol"));
        assert_eq!(root.current_effort().as_deref(), Some("medium"));
        root.handle_key("tab").unwrap();
        assert!(root.picker.focus == PickerFocus::Effort);
        root.handle_key("u").unwrap();
        root.handle_key("enter").unwrap();
        assert_eq!(root.chosen_effort().as_deref(), Some("ultra"));

        let preview = |root: &RootView| {
            let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
            let (_, row) = root.picker_effort_model(&rows).unwrap();
            (row.model.id.clone(), row.model.efforts.clone())
        };
        assert_eq!(preview(&root), ("gpt-6-sol".into(), codex_levels.map(str::to_owned).to_vec()));
        root.browse_provider(Some(claude));
        complete_model_picker_fixture(&mut root, ModelPrefs::default());
        assert_eq!(preview(&root), ("opus".into(), opus_levels.map(str::to_owned).to_vec()));
        assert_eq!(root.current_model_id().as_deref(), Some("gpt-6-sol"));
        root.handle_key("enter").unwrap();
        assert_eq!(root.chosen_effort().as_deref(), Some("high"));
        root.handle_key("down").unwrap();
        assert_eq!(preview(&root), ("sonnet".into(), sonnet_levels.map(str::to_owned).to_vec()));
        root.handle_key("enter").unwrap();
        assert_eq!(root.current_model_id().as_deref(), Some("sonnet"));
        assert_eq!(root.chosen_effort().as_deref(), Some("high"));
        assert_eq!(root.composer_menu, Some(ComposerMenu::Model));

        root.handle_key("down").unwrap();
        assert_eq!(preview(&root), ("no-effort".into(), vec![]));
        root.handle_key("tab").unwrap();
        assert!(root.picker.focus == PickerFocus::Search);
        root.handle_key("enter").unwrap();
        assert!(root.chosen_effort().is_none());
        root.handle_key("escape").unwrap();
        assert_eq!(root.composer_menu, None);
    }

    #[test]
    fn codex_speed_is_restored_for_the_addressed_thread() {
        let mut codex = hisyocode_core::event_replay::session_from_events("c", None, &[]);
        codex.agent = AgentKind::Codex;
        let mut claude = codex.clone();
        claude.agent = AgentKind::Claude;
        let codex_key = ThreadKey::of(&codex);
        let claude_key = ThreadKey::of(&claude);
        let sessions = vec![codex, claude];
        let mut root = RootView::with_sessions(sessions.clone());
        root.save_thread_speed(codex_key.clone(), CodexSpeed::Priority);
        let saved = serde_json::to_vec(&root.sidebar.store).unwrap();
        let mut reopened = RootView::with_sessions(sessions);
        reopened.sidebar.store = serde_json::from_slice(&saved).unwrap();
        assert_eq!(reopened.thread_turn_options(&codex_key).service_tier, Some(CodexSpeed::Priority));
        assert_eq!(reopened.thread_turn_options(&claude_key).service_tier, None);
    }

    #[test]
    fn codex_speed_picker_is_independent_and_provider_scoped() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.live.providers.push(hisyocode_core::agent::ProviderInfo {
            id: ProviderId("claude".into()), ..root.live.providers[0].clone()
        });
        root.open_new_thread().unwrap();
        root.new_thread.cwd = "/tmp".into();
        let supported = Model {
            efforts: vec!["high".into()], default_effort: Some("high".into()),
            service_tiers: vec![CodexSpeed::Priority, CodexSpeed::Ultrafast],
            ..model("supported", "Supported", true)
        };
        catalog(&mut root, "codex", Location::Native, vec![supported.clone(), model("plain", "Plain", false)]);
        catalog(&mut root, "claude", Location::Native, vec![supported.clone()]);
        root.open_model_picker();
        for (provider, id) in [("codex", "supported"), ("codex", "plain"), ("claude", "supported")] {
            root.browse_provider(Some(ProviderId(provider.into())));
            complete_model_picker_fixture(&mut root, ModelPrefs::default());
            let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
            let (index, row) = rows.iter().enumerate().find_map(|(index, row)| match row {
                PickerRow::Model(row) if row.model.id == id => Some((index, row.clone())),
                _ => None,
            }).unwrap();
            assert!(root.activate_model_row(index, PickerRow::Model(row.clone())));
            if provider == "codex" && id == "supported" { root.pick_model_effort(index, &row, 0); }
            for speed in [CodexSpeed::Normal, CodexSpeed::Priority, CodexSpeed::Ultrafast] {
                root.pick_speed(index, &row, speed);
                let (_, params) = root.fresh_start_params().unwrap();
                assert_eq!(params.model.as_deref(), Some(id));
                if provider == "codex" && id == "supported" {
                    assert_eq!(params.service_tier, Some(speed));
                    assert_eq!(params.effort.as_deref(), Some("high"));
                    assert_eq!(root.fill.prefs.new_thread.as_ref().unwrap().service_tier, Some(speed));
                } else {
                    assert_eq!(params.service_tier, None);
                }
            }
        }
    }

    #[test]
    fn ultracode_is_a_toggle_kept_across_effort_changes_on_claude_xhigh_models() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        let claude = ProviderId("claude".into());
        root.live.providers.push(hisyocode_core::agent::ProviderInfo {
            id: claude.clone(),
            ..root.live.providers[0].clone()
        });
        root.open_new_thread().unwrap();
        let fixture = |id, levels: &[&str]| Model {
            efforts: levels.iter().map(|level| (*level).into()).collect(),
            default_effort: Some("high".into()),
            ..model(id, id, false)
        };
        catalog(&mut root, "claude", Location::Native, vec![
            fixture("opus", &["low", "medium", "high", "xhigh", "max"]),
            fixture("sonnet", &["low", "medium", "high", "max"]),
        ]);
        root.open_model_picker();
        root.browse_provider(Some(claude));
        complete_model_picker_fixture(&mut root, ModelPrefs::default());
        let rows = root.picker_rows(&root.composer_provider_tabs(), &ModelPrefs::default());
        let (index, row) = rows.iter().enumerate().find_map(|(index, row)| match row {
            PickerRow::Model(row) if row.model.id == "opus" => Some((index, row.clone())),
            _ => None,
        }).unwrap();
        assert!(!row.model.efforts.contains(&"ultracode".into()));

        root.toggle_model_ultracode(index, &row);
        assert_eq!(root.current_model_id().as_deref(), Some("opus"));
        assert!(root.displayed_ultracode());
        root.pick_model_effort(index, &row, 4);
        assert_eq!(root.chosen_effort().as_deref(), Some("max"));
        assert!(root.displayed_ultracode(), "思考量を変えても ultracode は保つ");
        assert_eq!(root.fresh_ultracode(), Some(true));
        assert_eq!(root.fill.prefs.new_thread.as_ref().map(|choice| choice.ultracode), Some(true));

        let sonnet = rows.iter().enumerate().find_map(|(index, row)| match row {
            PickerRow::Model(row) if row.model.id == "sonnet" => Some((index, row.clone())),
            _ => None,
        }).unwrap();
        root.activate_model_row(sonnet.0, PickerRow::Model(sonnet.1));
        assert!(!root.ultracode_available());
        assert!(!root.displayed_ultracode());
        assert_eq!(root.fresh_ultracode(), None);

        root.activate_model_row(index, PickerRow::Model(row.clone()));
        root.toggle_model_ultracode(index, &row);
        assert!(!root.displayed_ultracode());
    }

    #[test]
    fn thread_ultracode_is_saved_and_sent_with_every_turn() {
        let mut root = RootView::with_sessions(vec![]);
        let key = ThreadKey("t".into());
        root.save_thread_ultracode(key.clone(), true);
        assert_eq!(root.thread_turn_options(&key).ultracode, Some(true));
        root.turn_options.insert(key.clone(), TurnOptions { effort: Some("low".into()), ..TurnOptions::default() });
        assert_eq!(root.thread_turn_options(&key).ultracode, Some(true), "思考量を変えても保つ");
        assert_eq!(root.thread_turn_options(&key).effort.as_deref(), Some("low"));
        let saved = serde_json::to_string(&root.sidebar.store).unwrap();
        let mut after = RootView::with_sessions(vec![]);
        after.sidebar.store = serde_json::from_str(&saved).unwrap();
        assert_eq!(after.thread_turn_options(&key).ultracode, Some(true));
    }

    #[test]
    fn favorite_models_stay_in_their_environment_and_are_first_in_their_provider() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        catalog(
            &mut root,
            "Codex",
            Location::Native,
            vec![
                model("gpt-6", "GPT 6", true),
                model("gpt-6-fast", "GPT 6 Fast", false),
                model("gpt-6-other", "GPT 6 Other", false),
            ],
        );
        root.toggle_composer_menu(ComposerMenu::Model);
        let provider = ProviderId("codex".into());
        root.browse_provider(Some(provider.clone()));
        let mut prefs = ModelPrefs::default();
        prefs
            .favorites
            .push(root.scoped_model(&provider, "gpt-6-fast"));
        prefs.favorites.push(FavoriteModel {
            remote: Some("other-pc".into()),
            ..root.scoped_model(&provider, "gpt-6-other")
        });
        let tabs = root.composer_provider_tabs();
        let ids = |rows: Vec<PickerRow>| {
            rows.into_iter()
                .filter_map(|row| match row {
                    PickerRow::Model(row) => Some(row.model.id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(root.picker_rows(&tabs, &prefs)),
            ["gpt-6-fast", "gpt-6", "gpt-6-other"]
        );
        root.browse_provider(None);
        assert_eq!(ids(root.picker_rows(&tabs, &prefs)), ["gpt-6-fast"]);
    }

    #[test]
    fn recent_models_are_ranked_and_the_recent_tab_filters_to_recent_models() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        let provider = ProviderId("codex".into());
        catalog(&mut root, "codex", Location::Native, vec![model("a", "A", false), model("b", "B", false)]);
        root.toggle_composer_menu(ComposerMenu::Model);
        root.browse_provider(Some(provider.clone()));
        let a = root.scoped_model(&provider, "a");
        let b = root.scoped_model(&provider, "b");
        let mut prefs = ModelPrefs::default();
        prefs.recent = vec![b, a.clone()];
        root.picker.recent_order = prefs.recent.clone();
        let ids = |rows: Vec<PickerRow>| rows.into_iter().filter_map(|row| match row { PickerRow::Model(row) => Some(row.model.id), _ => None }).collect::<Vec<_>>();
        assert_eq!(ids(root.picker_rows(&root.composer_provider_tabs(), &prefs)), ["b", "a"]);
        root.picker.recent = true;
        assert_eq!(ids(root.picker_rows(&root.composer_provider_tabs(), &prefs)), ["b", "a"]);
        let row = root.picker_rows(&root.composer_provider_tabs(), &prefs).into_iter().find_map(|row| match row {
            PickerRow::Model(row) if row.model.id == "a" => Some(row), _ => None,
        }).unwrap();
        assert!(root.activate_model_row(0, PickerRow::Model(row)));
        assert_eq!(root.frame_data().model_prefs.as_ref().unwrap().1.recent[0], a);
    }

    #[test]
    fn fast_toggle_sets_and_rejects_unsupported_tiers() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        let mut fast_model = model("gpt", "GPT", true);
        fast_model.service_tiers = vec![CodexSpeed::Priority, CodexSpeed::Ultrafast];
        catalog(&mut root, "codex", Location::Native, vec![fast_model]);
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.composer.set_model(Some("gpt".into()));
        root.toggle_or_set_fast_speed("").unwrap();
        assert_eq!(root.composer.service_tier, Some(CodexSpeed::Priority));
        root.toggle_or_set_fast_speed("off").unwrap();
        assert_eq!(root.composer.service_tier, Some(CodexSpeed::Normal));
        root.toggle_or_set_fast_speed("fast").unwrap();
        assert_eq!(root.composer.service_tier, Some(CodexSpeed::Priority));
        root.toggle_or_set_fast_speed("ultrafast").unwrap();
        assert_eq!(root.composer.service_tier, Some(CodexSpeed::Ultrafast));
        root.dispatch_inner("composer.toggleFast").unwrap();
        assert_eq!(root.composer.service_tier, Some(CodexSpeed::Normal));
        let mut unsupported = RootView::with_sessions(vec![]);
        unsupported.live = fake_live();
        unsupported.open_new_thread().unwrap();
        catalog(&mut unsupported, "codex", Location::Native, vec![model("slow", "Slow", true)]);
        unsupported.new_thread.provider = Some(ProviderId("codex".into()));
        unsupported.composer.set_model(Some("slow".into()));
        let error = unsupported.toggle_or_set_fast_speed("").unwrap_err();
        assert!(error.contains("対応していません"), "{error}");
    }

    #[test]
    fn provider_switch_routes_composer_options_to_the_active_segment() {
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};

        let home = tempfile::tempdir().unwrap();
        let anchor = super::super::tests::session("anchor", "会話", TurnStatus::Completed);
        let key = ThreadKey::of(&anchor);
        let mut root = RootView::with_sessions(vec![anchor.clone()]);
        root.term_base = Some(home.path().into());
        root.live = fake_live();
        root.list.select(0);

        let mut claude = anchor.clone();
        claude.id.0 = "claude-segment".into();
        claude.agent = AgentKind::Claude;
        let claude_key = ThreadKey::of(&claude);
        root.list.push(claude);
        let segment = |key: &ThreadKey, provider: &str, model: Option<&str>| SwitchSegment {
            key: key.clone(), provider: provider.into(), model: model.map(str::to_owned), started_at: None,
        };
        root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
            anchor: key.clone(),
            segments: vec![segment(&key, "codex", None), segment(&claude_key, "claude", Some("opus"))],
            pending: None,
        });
        root.turn_options.entry(claude_key.clone()).or_default().ultracode = Some(true);
        root.set_ultracode(false);
        assert!(!root.chosen_ultracode());
        assert_eq!(root.thread_turn_options(&key).ultracode, Some(false));
        root.set_ultracode(true);
        assert!(root.chosen_ultracode());
        assert_eq!(root.sidebar.store.threads[&claude_key].ultracode, Some(true));

        let mut codex = anchor;
        codex.id.0 = "codex-segment".into();
        codex.model.model = Some("fast-model".into());
        let codex_key = ThreadKey::of(&codex);
        root.list.push(codex);
        root.provider_switch.store.chains.get_mut(&key).unwrap().segments
            .push(segment(&codex_key, "codex", Some("fast-model")));
        let mut fast_model = model("fast-model", "GPT", true);
        fast_model.service_tiers = vec![CodexSpeed::Priority, CodexSpeed::Ultrafast];
        catalog(&mut root, "codex", Location::Native, vec![fast_model.clone()]);

        root.composer.set_draft("/fast fast");
        root.send_composer().unwrap();
        assert_eq!(root.thread_turn_options(&key).service_tier, Some(CodexSpeed::Priority));
        let row = ModelRow {
            provider: ProviderId("codex".into()), model: fast_model, favorite: false,
            recent_rank: None, recent_order_rank: None,
        };
        root.pick_speed(0, &row, CodexSpeed::Ultrafast);
        assert_eq!(root.chosen_speed(), Some(CodexSpeed::Ultrafast));
        assert_eq!(root.thread_turn_options(&key).service_tier, Some(CodexSpeed::Ultrafast));
        assert_eq!(root.sidebar.store.threads[&codex_key].service_tier, Some(CodexSpeed::Ultrafast));
        assert!(root.sidebar.store.threads.get(&key).is_none_or(|meta| {
            meta.ultracode.is_none() && meta.service_tier.is_none()
        }));
    }

    #[test]
    fn uninstalled_provider_cannot_select_cached_models_at_that_location() {
        let mut root = RootView::with_sessions(Vec::new());
        root.live = fake_live();
        catalog(&mut root, "codex", Location::Native, vec![model("available-model", "Available", true)]);
        root.open_new_thread().unwrap();
        let entry = root.models.entries.iter_mut().find(|entry| entry.provider.eq_ignore_ascii_case("codex")).unwrap();
        entry.state = model_catalog::ModelState::Unavailable;
        entry.failure = Some("not_installed".into());
        root.toggle_composer_menu(ComposerMenu::Model);
        let tabs = root.composer_provider_tabs();
        let codex = tabs.iter().find(|tab| tab.id.as_str() == "codex").unwrap();
        assert_eq!(codex.disabled.as_deref(), Some("この PC には未導入"));
        assert!(root.visible_models(codex, &ModelPrefs::default()).is_empty());
        assert_ne!(adjacent_provider(&tabs, None, true), Some(codex.id.clone()));
        assert!(root.composer_menu_key("ctrl-1"));
        assert_ne!(root.composer_provider(), Some(codex.id.clone()));
    }

    #[test]
    fn wsl_fresh_thread_still_requires_a_folder() {
        let mut root = RootView::with_sessions(Vec::new());
        root.live = fake_live();
        root.open_new_thread().unwrap();
        root.set_fresh_location(None, Location::Wsl { distro: "Ubuntu".into() });
        assert_eq!(root.fresh_start_params().unwrap_err(), "フォルダを選んでください");
    }

    #[test]
    fn remote_fresh_thread_still_requires_a_folder() {
        let mut root = RootView::with_sessions(Vec::new());
        root.live = fake_live();
        root.open_new_thread().unwrap();
        root.new_thread.remote = Some("pc".into());
        assert_eq!(root.fresh_start_params().unwrap_err(), "フォルダを選んでください");
    }

    #[test]
    fn prepare_fresh_context_ignores_a_saved_scratch_folder() {
        let mut root = RootView::with_sessions(Vec::new());
        root.live = fake_live();
        root.fill.prefs.last_folder = Some(hisyocode_core::ui_prefs::FolderChoice {
            cwd: "/home/user/.hisyocode/scratch/h-thread".into(),
            location: Location::Native,
            remote: None,
        });
        root.open_new_thread().unwrap();
        assert!(root.new_thread.cwd.is_empty());
    }

    #[test]
    fn quoted_scratch_message_opens_with_no_folder() {
        let mut session = super::super::test_session("scratch-source", "Source", hisyocode_core::session::TurnStatus::Completed);
        session.cwd = Some(PathBuf::from("/home/user/.hisyocode/scratch/h-thread"));
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.open_new_thread_from_message("引用").unwrap();
        assert!(root.new_thread.cwd.is_empty());
        assert_eq!(root.fill.prefs.last_folder, None);
    }

    #[test]
    fn new_thread_restores_the_last_folder_and_distro_after_reload() {
        let scratch = hisyocode_core::sys::home_dir();
        let home = scratch.join(format!("folder-choice-{}", std::process::id()));
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let mut root = RootView::with_sessions(Vec::new());
        root.live.locations = vec![Location::Native, location.clone()];
        root.open_new_thread().unwrap();
        root.set_fresh_location(None, location.clone());
        root.set_fresh_folder("/home/user/project".into());
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.composer.set_model(Some("saved-model".into()));
        root.composer.effort = Some(parse_reasoning_effort("high".into()));
        root.set_composer_permission(PermissionMode::AutoEdits);
        hisyocode_core::ui_prefs::save(&home, &root.fill.prefs).unwrap();

        let mut reopened = RootView::with_sessions(Vec::new());
        reopened.fill.prefs = hisyocode_core::ui_prefs::load(&home);
        // Location indexes may change between launches.
        reopened.live.locations = vec![location.clone(), Location::Native];
        reopened.sync_empty_composer();
        assert_eq!(reopened.current_model_id().as_deref(), Some("saved-model"));
        assert_eq!(reopened.chosen_effort().as_deref(), Some("high"));
        assert_eq!(reopened.current_permission(), PermissionMode::AutoEdits);
        reopened.open_new_thread().unwrap();
        assert_eq!(reopened.new_thread.cwd, "/home/user/project");
        assert_eq!(reopened.composer_location(), location);
        assert_eq!(reopened.new_thread.provider, Some(ProviderId("codex".into())));
        assert_eq!(reopened.current_model_id().as_deref(), Some("saved-model"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn new_thread_starts_with_the_last_picked_permission_after_restart() {
        let home = hisyocode_core::sys::home_dir().join(format!("last-permission-{}", std::process::id()));
        let thread = super::super::tests::session("picked", "既存", hisyocode_core::session::TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![thread.clone()]);
        root.list.select(0);
        assert_eq!(root.current_permission(), PermissionMode::Supervised);
        assert!(root.composer_permissions().contains(&PermissionMode::AutoReview));
        // 既存スレッドで選んでも、新規スレッドの初期値として覚える。
        root.set_composer_permission(PermissionMode::AutoReview);
        assert_eq!(root.fill.prefs.last_permission("codex"), Some(PermissionMode::AutoReview));
        root.open_new_thread().unwrap();
        assert_eq!(root.current_permission(), PermissionMode::AutoReview);
        root.set_composer_permission(PermissionMode::FullAccess);
        root.close_new_thread();
        // 既存スレッドは自分の権限のまま。
        assert_eq!(root.current_permission(), PermissionMode::AutoReview);
        hisyocode_core::ui_prefs::save(&home, &root.fill.prefs).unwrap();

        let mut reopened = RootView::with_sessions(vec![thread]);
        reopened.fill.prefs = hisyocode_core::ui_prefs::load(&home);
        reopened.list.select(0);
        reopened.open_new_thread().unwrap();
        assert_eq!(reopened.current_permission(), PermissionMode::FullAccess);
        reopened.close_new_thread();

        // プロバイダーの前回値が設定の既定より優先される。
        reopened.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
        reopened.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
        reopened.open_new_thread().unwrap();
        assert_eq!(reopened.current_permission(), PermissionMode::FullAccess);
        let mut claude_default = RootView::with_sessions(Vec::new());
        claude_default.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
        claude_default.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
        claude_default.new_thread.provider = Some(ProviderId("claude".into()));
        catalog(&mut claude_default, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
        claude_default.composer.set_model(Some("claude-model".into()));
        claude_default.apply_fresh_defaults();
        assert_eq!(claude_default.current_permission(), PermissionMode::AutoEdits);

        let mut agy = RootView::with_sessions(Vec::new());
        agy.fill.prefs.remember_permission("agy", PermissionMode::Auto);
        agy.open_new_thread().unwrap();
        agy.new_thread.provider = Some(ProviderId("codex".into()));
        catalog(&mut agy, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
        agy.composer.set_model(Some("codex-model".into()));
        catalog(&mut agy, "agy", Location::Native, vec![model("agy-model", "Agy", true)]);
        let row = PickerRow::Model(ModelRow {
            provider: ProviderId("agy".into()),
            model: model("agy-model", "Agy", true),
            favorite: false,
            recent_rank: None,
            recent_order_rank: None,
        });
        assert!(agy.activate_model_row(0, row));
        assert_eq!(agy.current_permission(), PermissionMode::Auto);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn unpicked_new_thread_permission_does_not_override_configured_default() {
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.last_permissions.clear();
        root.fill.prefs.new_thread = Some(hisyocode_core::ui_prefs::NewThreadChoice {
            project: None,
            account_profile: None,
            location: Location::Native,
            remote: None,
            provider: Some(ProviderId("codex".into())),
            model: None,
            effort: None,
            permission: PermissionMode::Supervised,
            service_tier: None,
            ultracode: Default::default(),
        });
        root.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
        root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
        root.new_thread.provider = Some(ProviderId("codex".into()));
        catalog(&mut root, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
        root.open_new_thread().unwrap();
        assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
    }

    #[test]
    fn fresh_provider_switch_restores_picked_permission_and_applies_default() {
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.last_permissions.clear();
        root.fill.prefs.new_thread = None;
        root.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
        root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
        root.new_thread.provider = Some(ProviderId("codex".into()));
        catalog(&mut root, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
        catalog(&mut root, "claude", Location::Native, vec![
            model("claude-model", "Claude", true), model("claude-model-2", "Claude 2", true),
        ]);
        root.open_new_thread().unwrap();
        root.composer.set_model(Some("codex-model".into()));
        let claude = |id: &str| PickerRow::Model(ModelRow {
            provider: ProviderId("claude".into()), model: model(id, "Claude", true), favorite: false,
            recent_rank: None, recent_order_rank: None,
        });
        assert!(root.activate_model_row(0, claude("claude-model")));
        assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
        root.composer.permission = PermissionMode::Auto;
        assert!(root.activate_model_row(0, claude("claude-model-2")));
        assert_eq!(root.current_permission(), PermissionMode::Auto);

        let mut remote = RootView::with_sessions(Vec::new());
        remote.fill.prefs.last_permissions.clear();
        remote.fill.prefs.new_thread = None;
        remote.new_thread.remote = Some("remote-pc".into());
        remote.new_thread.provider = Some(ProviderId("codex".into()));
        catalog(&mut remote, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
        catalog(&mut remote, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
        remote.composer.permission = PermissionMode::AutoEdits;
        let claude = PickerRow::Model(ModelRow {
            provider: ProviderId("claude".into()), model: model("claude-model", "Claude", true), favorite: false,
            recent_rank: None, recent_order_rank: None,
        });
        assert!(remote.activate_model_row(0, claude.clone()));
        assert_eq!(remote.current_permission(), PermissionMode::AutoEdits);

        let mut unsupported = RootView::with_sessions(Vec::new());
        unsupported.fill.prefs.last_permissions.clear();
        unsupported.fill.prefs.new_thread = None;
        unsupported.new_thread.remote = Some("remote-pc".into());
        unsupported.new_thread.provider = Some(ProviderId("codex".into()));
        catalog(&mut unsupported, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
        catalog(&mut unsupported, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
        unsupported.composer.permission = PermissionMode::AutoReview;
        assert!(unsupported.activate_model_row(0, claude.clone()));
        assert_eq!(unsupported.current_permission(), PermissionMode::Supervised);

        let mut unsupported_default = RootView::with_sessions(Vec::new());
        unsupported_default.fill.prefs.last_permissions.clear();
        unsupported_default.fill.prefs.new_thread = None;
        unsupported_default.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoReview);
        unsupported_default.refresh.frame.default_permission = Some(PermissionMode::AutoReview);
        unsupported_default.new_thread.provider = Some(ProviderId("codex".into()));
        catalog(&mut unsupported_default, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
        catalog(&mut unsupported_default, "claude", Location::Native, vec![model("claude-model", "Claude", true)]);
        unsupported_default.composer.permission = PermissionMode::AutoReview;
        assert!(unsupported_default.activate_model_row(0, claude));
        assert_eq!(unsupported_default.current_permission(), PermissionMode::Supervised);
    }

    #[test]
    fn empty_composer_applies_default_permission_after_frame_load() {
        let mut root = RootView::with_sessions(Vec::new());
        root.fill.prefs.last_permissions.clear();
        root.fill.prefs.new_thread = Some(hisyocode_core::ui_prefs::NewThreadChoice {
            project: None,
            account_profile: None,
            location: Location::Native,
            remote: None,
            provider: Some(ProviderId("codex".into())),
            model: None,
            effort: None,
            permission: PermissionMode::Supervised,
            service_tier: None,
            ultracode: Default::default(),
        });
        root.new_thread.provider = Some(ProviderId("codex".into()));
        catalog(&mut root, "codex", Location::Native, vec![model("codex-model", "Codex", true)]);
        root.composer.set_model(Some("codex-model".into()));
        root.composer.permission = PermissionMode::Supervised;
        root.refresh.frame.default_permission = None;
        root.sync_empty_composer();
        assert_eq!(root.current_permission(), PermissionMode::Supervised);
        assert!(root.new_thread.waiting_default_permission);

        root.refresh.frame.default_permission = Some(PermissionMode::AutoEdits);
        root.refresh.frame.defaults.set_permission_mode(PermissionMode::AutoEdits);
        assert_eq!(root.composer_provider(), Some(ProviderId("codex".into())));
        assert!(root.composer_permissions().contains(&PermissionMode::AutoEdits));
        root.sync_empty_composer();
        assert!(!root.new_thread.waiting_default_permission);
        assert_eq!(root.current_permission(), PermissionMode::AutoEdits);
    }

    #[test]
    fn cancelling_a_fresh_thread_restores_the_selected_chat_and_its_draft() {
        let session = super::super::tests::session("previous", "前のスレッド", hisyocode_core::session::TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        let previous = root.selected_key();
        root.composer.set_draft("前の下書き");
        root.handle_key("ctrl-n").unwrap();
        assert!(root.displayed_key().is_none());
        assert!(root.composer.draft.is_empty());
        root.composer.set_draft("新規の退避");
        root.dispatch("composer.stash").unwrap();
        root.type_text("新規の下書き");
        root.handle_key("escape").unwrap();
        assert_eq!(root.displayed_key(), previous);
        assert_eq!(root.composer.draft, "前の下書き");
        assert_eq!(root.composer.prompt_stashes()[0].draft, "新規の退避");
    }

    #[test]
    fn composer_draft_stays_with_each_thread() {
        use hisyocode_core::session::TurnStatus;
        let mut root = RootView::with_sessions(vec![
            super::super::tests::session("a", "A", TurnStatus::Completed),
            super::super::tests::session("b", "B", TurnStatus::Completed),
        ]);
        let a = ThreadKey::of(&root.list.sessions[0]);
        let b = ThreadKey::of(&root.list.sessions[1]);
        let image = Attachment { path: PathBuf::from("/tmp/a.png"), bytes: 1, is_dir: false };
        root.select_key(&a);
        root.type_text("Aの下書き");
        root.composer.attachments.push(image.clone());

        root.select_key(&b);
        assert_eq!(root.displayed_key(), Some(b.clone()));
        assert!(root.composer.draft.is_empty());
        assert!(root.composer.attachments.is_empty());
        root.type_text("Bの下書き");

        root.select_key(&a);
        assert_eq!(root.composer.draft, "Aの下書き");
        assert_eq!(root.composer.attachments, vec![image]);

        root.handle_key("ctrl-n").unwrap();
        assert!(root.composer.draft.is_empty());
        assert!(root.composer.attachments.is_empty());
        root.type_text("新規の下書き");
        root.select_key(&b);
        assert_eq!(root.composer.draft, "Bの下書き");
        root.composer.take_sent().unwrap();

        root.handle_key("ctrl-n").unwrap();
        assert_eq!(root.composer.draft, "新規の下書き");
        root.select_key(&b);
        assert!(root.composer.draft.is_empty());
        root.select_key(&a);
        assert_eq!(root.composer.draft, "Aの下書き");
    }

    #[test]
    fn fresh_remote_send_starts_once_then_sends_the_same_draft() {
        use serde_json::{json, Value};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let exchange = |response: Value| {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                let request: Value = serde_json::from_slice(&bytes).unwrap();
                let body = json!({"id":"1","body":response,"error":null}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                request
            };
            [
                exchange(json!({"threadId": "remote-id"})),
                exchange(json!({"ok": true})),
            ]
        });
        let mut root = RootView::with_sessions(vec![]);
        let id = "pc";
        let mut remote = RemotePanel::new(Remote {
            id: id.into(),
            name: "PC".into(),
            origin,
            token: "test-token".into(),
            routes: Vec::new(),
        });
        remote.state = crate::remote::RemoteState::Connected;
        let launch_route = remote.connected_route().unwrap().clone();
        remote.panel = fake_live();
        root.remotes.push(remote);
        root.live = fake_live();
        root.open_new_thread().unwrap();
        let cwd = "/remote/project";
        root.set_fresh_location(Some(id.to_owned()), Location::Native);
        root.set_fresh_folder(cwd.into());
        assert!(!root.has_pending_remote_job());
        root.type_text("接続先へ送る");
        root.dispatch("composer.send").unwrap();
        assert!(root.fresh_starting);
        // 開始中にもう一度送っても二重には始めず、エラーも出さない。
        root.dispatch("composer.send").unwrap();
        assert!(root.last_error.is_none());
        let job = root.take_remote_job().unwrap();
        job().unwrap()(&mut root).unwrap();
        let [start, send] = server.join().unwrap();
        assert_eq!(start["method"], "agent.start");
        assert_eq!(start["body"]["cwd"], cwd);
        assert_eq!(start["body"]["provider"], "codex");
        assert_eq!(send["method"], "agent.sendPrompt");
        assert_eq!(send["body"]["threadId"], "remote-id");
        assert_eq!(send["body"]["parts"][0]["text"], "接続先へ送る");
        assert_eq!(
            root.remote_selected,
            Some((id.into(), ThreadId("remote-id".into())))
        );
        let key = ThreadKey(format!("@{id}:remote-id"));
        let next_route = hisyocode_core::links::Route::direct("http://100.64.0.5:17475".into());
        root.remotes[0].switch_route(next_route.clone());
        root.remotes[0].state = crate::remote::RemoteState::Connected;
        assert_eq!(root.remotes[0].connected_route(), Some(&next_route));
        assert_eq!(root.remote_launch_route(&key), Some(&launch_route));
        let saved = serde_json::to_value(root.sidebar.store.threads.get(&key).unwrap()).unwrap();
        let restored: hisyocode_core::threads::ThreadMeta = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.launch_route, Some(launch_route));
        assert!(!root.new_thread.open);
        assert!(root.composer.draft.is_empty());
    }

    #[gpui::test]
    fn workspace_plus_presets_the_fresh_view_and_launch_without_starting_it(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.live = fake_live();
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Work".into(),
                folder: std::env::temp_dir().join("work").to_string_lossy().into_owned(),
                additional_folders: vec!["/shared data".into()],
                ..Default::default()
            });
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let header = cx.debug_bounds("section-workspace:1").unwrap();
        cx.simulate_mouse_move(header.center(), None, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let plus = cx.debug_bounds("workspace-new-1").unwrap();
        cx.simulate_click(plus.center(), gpui::Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear());
        let main_path = std::env::temp_dir().join("work");
        let main = cx.debug_bounds("fresh-workspace-folder-0").unwrap();
        let extra = cx.debug_bounds("fresh-workspace-folder-1").unwrap();
        let heading = cx.debug_bounds("fresh-heading").unwrap();
        assert!(heading.bottom() <= main.top());
        assert!(main.bottom() <= extra.top());
        view.read_with(cx, |root, _| {
            assert!(root.new_thread.open);
            assert!(root.live.threads.is_empty());
            assert_eq!(root.new_thread.workspace, Some(1));
            let (_, params) = root.fresh_start_params().unwrap();
            assert_eq!(params.cwd, main_path);
            assert_eq!(params.location, Location::Native);
            assert_eq!(params.additional_folders, ["/shared data"]);
        });
    }

    #[gpui::test]
    fn workspace_folder_notice_tracks_the_selected_provider_before_send(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.live = fake_live();
            for id in ["grok", "devin", "opencode"] {
                root.live.providers.push(hisyocode_core::agent::ProviderInfo {
                    id: ProviderId(id.into()), ..root.live.providers[0].clone()
                });
            }
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Work".into(),
                folder: std::env::temp_dir().join("work").to_string_lossy().into_owned(),
                additional_folders: vec!["/shared data".into()],
                ..Default::default()
            });
            root.open_workspace_thread(1).unwrap();
            root
        });
        // GPUI は描画済みの debug selector を保持するため、表示されるケースを最後に確認する。
        for (id, notice_visible) in [("opencode", false), ("devin", false), ("grok", true)] {
            view.update(cx, |root, cx| {
                root.new_thread.provider = Some(ProviderId(id.into()));
                let (provider, params) = root.fresh_start_params().unwrap();
                assert_eq!(provider.as_str(), id);
                if notice_visible {
                    assert!(params.additional_folders.is_empty());
                } else {
                    assert_eq!(params.additional_folders, ["/shared data"]);
                }
                cx.notify();
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            assert_eq!(cx.debug_bounds("workspace-folder-notice").is_some(), notice_visible, "{id}");
        }
    }

    #[gpui::test]
    fn workspace_folder_picker_keeps_registered_folders_and_detaches_for_an_outside_folder(cx: &mut gpui::TestAppContext) {
        let temp = std::env::temp_dir().join(format!("hisyocode-workspace-picker-{}", std::process::id()));
        let main = temp.join("project");
        let extra = temp.join("shared");
        let outside = temp.join("outside");
        for folder in [&main, &extra, &outside] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let main_path = main.to_string_lossy().into_owned();
        let extra_path = extra.to_string_lossy().into_owned();
        let outside_path = outside.to_string_lossy().into_owned();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.live = fake_live();
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "Work".into(),
                folder: main_path.clone(),
                additional_folders: vec![extra_path.clone()],
                ..Default::default()
            });
            root.open_workspace_thread(1).unwrap();
            root
        });

        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            cx.update(|window, cx| window.draw(cx).clear());
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        };
        click(cx, "fresh-folder");
        click(cx, "workspace-folder-option-1");
        view.update(cx, |root, _| {
            assert_eq!(root.new_thread.workspace, Some(1));
            assert_eq!(root.new_thread.cwd, extra_path);
            assert_eq!(root.composer_menu, None);
            let (_, params) = root.fresh_start_params().unwrap();
            assert_eq!(params.cwd, extra);
            assert_eq!(params.additional_folders, [main_path.as_str()]);
            root.record_recent_folder(&Location::Native, None, &outside_path);
        });

        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("fresh-folder-label-shared").is_some());
        assert!(cx.debug_bounds("fresh-folder-label-outside").is_none());
        for selector in ["fresh-folder", "workspace-folder-other", "recent-folder-0"] {
            click(cx, selector);
        }
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("fresh-folder-label-outside").is_some());
        view.read_with(cx, |root, _| {
            assert_eq!(root.new_thread.workspace, None);
            assert_eq!(root.new_thread.cwd, outside_path);
            assert_eq!(root.composer_menu, None);
            let (_, params) = root.fresh_start_params().unwrap();
            assert_eq!(params.cwd, outside);
            assert!(params.additional_folders.is_empty());
        });
        click(cx, "fresh-folder");
        click(cx, "fresh-folder-scratch");
        view.update(cx, |root, _| {
            assert!(root.new_thread.cwd.is_empty());
            assert_eq!(root.new_thread.workspace, None);
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("fresh-folder-label-フォルダなし").is_some());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn acp_picker_keeps_the_model_and_effort_wire_values() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        let provider = ProviderId("devin".into());
        root.live.providers.push(hisyocode_core::agent::ProviderInfo {
            id: provider.clone(), ..root.live.providers[0].clone()
        });
        let model = Model {
            efforts: vec!["budget:3000".into()],
            effort_labels: [("budget:3000".into(), "Deep thinking".into())].into(),
            ..model("wire/model", "Example", false)
        };
        catalog(&mut root, "devin", Location::Native, vec![model.clone()]);
        root.open_new_thread().unwrap();
        root.set_fresh_folder(std::env::temp_dir().display().to_string());
        let row = ModelRow { provider: provider.clone(), model, favorite: false, recent_rank: None, recent_order_rank: None };
        root.pick_model_effort(0, &row, 0);
        let (selected_provider, params) = root.fresh_start_params().unwrap();
        assert_eq!(selected_provider, provider);
        assert_eq!(params.model.as_deref(), Some("wire/model"));
        assert_eq!(params.effort.as_deref(), Some("budget:3000"));
        assert_eq!(row.model.effort_label("budget:3000"), "Deep thinking");
    }

    #[test]
    fn fresh_first_send_creates_one_thread_with_the_selected_model_effort_and_prompt() {
        let mut root = RootView::with_sessions(vec![]);
        root.live = fake_live();
        catalog(
            &mut root,
            "Codex",
            Location::Native,
            vec![model("gpt-6", "GPT 6", true)],
        );
        root.handle_key("ctrl-n").unwrap();
        // 空の入力欄で Enter を押しても、エラーを出さずに何もしない。
        assert_eq!(root.handle_key("enter"), Ok(()));
        assert_eq!(root.handle_key("ctrl-shift-enter"), Ok(()));
        assert!(root.last_error.is_none());
        assert!(root.new_thread.open);
        let folder = std::env::temp_dir();
        root.open_folder_picker();
        root.select_browser_folder(folder.to_str().unwrap().to_owned());
        assert!(root.live.threads.is_empty());
        root.toggle_composer_menu(ComposerMenu::Model);
        complete_model_picker_fixture(&mut root, ModelPrefs::default());
        root.composer.set_draft("選択中は送らない");
        root.handle_key("ctrl-enter").unwrap();
        assert!(root.live.threads.is_empty());
        root.composer.set_draft("");
        root.handle_key("enter").unwrap();
        assert_eq!(root.composer_menu, Some(ComposerMenu::Model));
        assert_eq!(root.focus, Focus::Composer);
        root.handle_key("tab").unwrap();
        root.handle_key("down").unwrap();
        root.handle_key("enter").unwrap();
        root.handle_key("escape").unwrap();
        assert!(root.new_thread.open);
        root.type_text("最初の質問");
        root.handle_key("enter").unwrap();

        let thread = &root.live.threads[0];
        let (_, params, _) = root
            .live
            .supervisor_handle()
            .unwrap()
            .start_meta(&thread.thread_id)
            .unwrap();
        assert_eq!(root.live.threads.len(), 1);
        assert_eq!(
            root.list.selected_session().unwrap().id.0,
            thread.thread_id.0
        );
        assert_eq!(params.cwd, folder);
        assert_eq!(params.model.as_deref(), Some("gpt-6"));
        assert_eq!(params.effort.as_deref(), Some("high"));
        assert_eq!(thread.prompt_title.as_deref(), Some("最初の質問"));
        assert!(root.composer.draft.is_empty());
        assert!(!root.new_thread.open);
    }

    fn complete_fresh_reservation(root: &mut RootView) {
        assert!(root.fresh_reservations.contains_key(&root.selection_revision));
        assert!(root.new_thread.open);
        assert!(root.fresh_launches.values().all(FreshLaunch::sent));
        let (name, reserve) = root.local_jobs.pop().expect("reservation should be queued");
        assert_eq!(name, "supervisor.reserve");
        std::thread::spawn(reserve).join().unwrap().unwrap()(root).unwrap();
        assert!(root.fresh_reservations.is_empty());
    }

    #[gpui::test]
    fn fresh_launch_keeps_the_selected_permission_while_starting(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        use std::sync::Arc;

        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            let mut script = FakeScript::new("fresh-launch-permission");
            script.provider_id = Some("codex".into());
            root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
                Arc::new(FakeAdapter::new(script)),
            ])));
            root.term_base = Some(home.path().to_owned());
            root.refresh.home = Some(home.path().to_owned());
            root.open_new_thread().unwrap();
            root.set_fresh_folder(home.path().display().to_string());
            root.set_composer_permission(PermissionMode::FullAccess);
            root.composer.set_draft("承認方法を維持");
            root.desktop_services = true;
            root
        });
        view.update(cx, |root, _| {
            root.dispatch("composer.send").unwrap();
            complete_fresh_reservation(root);
            let key = root.displayed_key().unwrap();
            assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Starting));
            assert_eq!(root.local_jobs.len(), 1);
            assert_eq!(root.current_permission(), PermissionMode::FullAccess);
            root.set_composer_permission(PermissionMode::AutoReview);
            assert_eq!(root.current_permission(), PermissionMode::AutoReview);
            let job = root.local_jobs.pop().unwrap().1;
            let finish = job().unwrap();
            finish(root).unwrap();
            assert_eq!(root.current_permission(), PermissionMode::AutoReview);
            assert_eq!(root.saved_thread_permission(&key), Some(PermissionMode::AutoReview));
        });

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            let mut script = FakeScript::new("fresh-launch-agy-permission");
            script.provider_id = Some("agy".into());
            root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
                Arc::new(FakeAdapter::new(script)),
            ])));
            root.term_base = Some(home.path().to_owned());
            root.refresh.home = Some(home.path().to_owned());
            root.open_new_thread().unwrap();
            root.set_fresh_folder(home.path().display().to_string());
            root.set_composer_permission(PermissionMode::Auto);
            root.composer.set_draft("自動判定を維持");
            root.desktop_services = true;
            root
        });
        view.update(cx, |root, _| {
            root.dispatch("composer.send").unwrap();
            complete_fresh_reservation(root);
            let key = root.displayed_key().unwrap();
            assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Starting));
            assert_eq!(root.current_permission(), PermissionMode::Auto);
        });
    }

    #[gpui::test]
    fn fresh_launch_permission_changes_reach_start_and_live(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, Capabilities, FakeAdapter, FakeScript, Live, PromptPart};
        use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}, mpsc};

        #[derive(Default)]
        struct Calls {
            starts: Vec<PermissionMode>,
            changes: Vec<PermissionMode>,
        }
        struct RecordingAdapter {
            inner: FakeAdapter,
            calls: Arc<Mutex<Calls>>,
            fail_first_start: bool,
            start_count: AtomicUsize,
        }
        struct RecordingLive {
            inner: Box<dyn Live>,
            calls: Arc<Mutex<Calls>>,
        }
        impl Adapter for RecordingAdapter {
            fn id(&self) -> ProviderId { self.inner.id() }
            fn capabilities(&self) -> Capabilities { self.inner.capabilities() }
            fn probe(&self) -> Availability { self.inner.probe() }
            fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
                self.calls.lock().unwrap().starts.push(params.permission_mode.clone());
                if self.fail_first_start && self.start_count.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(AgentError::Rejected { message: "first start fails".into() });
                }
                Ok(Box::new(RecordingLive { inner: self.inner.start(params, events)?, calls: self.calls.clone() }))
            }
        }
        impl Live for RecordingLive {
            fn native_session_id(&self) -> Option<String> { self.inner.native_session_id() }
            fn supports_images(&self) -> bool { self.inner.supports_images() }
            fn send(&self, text: &str) -> Result<(), AgentError> { self.inner.send(text) }
            fn send_prompt_with_options(&self, parts: &[PromptPart], options: &TurnOptions) -> Result<(), AgentError> {
                self.inner.send_prompt_with_options(parts, options)
            }
            fn steer(&self, text: &str) -> Result<(), AgentError> { self.inner.steer(text) }
            fn interrupt(&self) -> Result<(), AgentError> { self.inner.interrupt() }
            fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.inner.respond(id, decision) }
            fn stop(&self) -> Result<(), AgentError> { self.inner.stop() }
            fn set_permission_mode(&self, mode: &PermissionMode) -> Result<(), AgentError> {
                self.calls.lock().unwrap().changes.push(mode.clone());
                Ok(())
            }
        }

        let home = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Calls::default()));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            let mut script = FakeScript::new("recording-fresh-launch");
            script.provider_id = Some("codex".into());
            root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(RecordingAdapter {
                inner: FakeAdapter::new(script), calls: calls.clone(), fail_first_start: false,
                start_count: AtomicUsize::new(0),
            })])));
            root.term_base = Some(home.path().to_owned());
            root.refresh.home = Some(home.path().to_owned());
            root.open_new_thread().unwrap();
            root.set_fresh_folder(home.path().display().to_string());
            root.set_composer_permission(PermissionMode::FullAccess);
            root.composer.set_draft("起動中に承認方法を変更");
            root.desktop_services = true;
            root
        });
        view.update(cx, |root, _| {
            root.dispatch("composer.send").unwrap();
            complete_fresh_reservation(root);
            let key = root.displayed_key().unwrap();
            assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Starting));
            root.set_composer_permission(PermissionMode::AutoReview);
            let job = root.local_jobs.pop().unwrap().1;
            job().unwrap()(root).unwrap();
            assert_eq!(calls.lock().unwrap().starts, [PermissionMode::FullAccess]);
            assert!(calls.lock().unwrap().changes.is_empty());
            let remote = root.take_remote_job().unwrap();
            remote().unwrap()(root).unwrap();
            assert_eq!(calls.lock().unwrap().changes, [PermissionMode::AutoReview]);
        });

        let calls_retry = Arc::new(Mutex::new(Calls::default()));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            let mut script = FakeScript::new("failed-fresh-launch");
            script.provider_id = Some("codex".into());
            root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(RecordingAdapter {
                inner: FakeAdapter::new(script), calls: calls_retry.clone(), fail_first_start: true,
                start_count: AtomicUsize::new(0),
            })])));
            root.term_base = Some(home.path().to_owned());
            root.refresh.home = Some(home.path().to_owned());
            root.open_new_thread().unwrap();
            root.set_fresh_folder(home.path().display().to_string());
            root.set_composer_permission(PermissionMode::FullAccess);
            root.composer.set_draft("失敗後に承認方法を変更");
            root.desktop_services = true;
            root
        });
        view.update(cx, |root, _| {
            root.dispatch("composer.send").unwrap();
            complete_fresh_reservation(root);
            let key = root.displayed_key().unwrap();
            let job = root.local_jobs.pop().unwrap().1;
            job().unwrap()(root).unwrap();
            assert!(matches!(&root.fresh_launches[&key].state, FreshLaunchState::Failed { .. }));
            root.set_composer_permission(PermissionMode::AutoReview);
            root.retry_local_fresh(key.clone(), false).unwrap();
            let job = root.local_jobs.pop().unwrap().1;
            job().unwrap()(root).unwrap();
            assert_eq!(calls_retry.lock().unwrap().starts, [PermissionMode::FullAccess, PermissionMode::AutoReview]);
        });
    }

    #[gpui::test]
    fn local_scratch_fresh_send_shows_preview_then_hands_off_the_same_selected_thread(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, FakeAdapter, ItemKind, Live, PromptPart};
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        struct QueueAdapter(FakeAdapter);
        struct QueueLive(Box<dyn Live>);

        impl Adapter for QueueAdapter {
            fn id(&self) -> ProviderId { self.0.id() }
            fn capabilities(&self) -> Capabilities { self.0.capabilities() }
            fn probe(&self) -> Availability { self.0.probe() }
            fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
                Ok(Box::new(QueueLive(self.0.start(params, events)?)))
            }
        }

        impl Live for QueueLive {
            fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
            fn supports_images(&self) -> bool { self.0.supports_images() }
            fn send(&self, text: &str) -> Result<(), AgentError> { self.0.send(text) }
            fn send_prompt_with_options(&self, parts: &[PromptPart], _: &TurnOptions) -> Result<(), AgentError> {
                self.0.send_prompt(parts)
            }
            fn steer(&self, text: &str) -> Result<(), AgentError> { self.0.steer(text) }
            fn interrupt(&self) -> Result<(), AgentError> { self.0.interrupt() }
            fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.0.respond(id, decision) }
            fn stop(&self) -> Result<(), AgentError> { self.0.stop() }
        }

        let image = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/logo-32.png");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            let mut script = FakeScript::new("fresh-launch");
            script.provider_id = Some("codex".into());
            script.capabilities.images = true;
            root.live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![
                Arc::new(QueueAdapter(FakeAdapter::new(script))),
            ])));
            root.open_new_thread().unwrap();
            root.new_thread.cwd.clear();
            root.fill.prefs.last_folder = None;
            root.composer.set_draft("最初の質問");
            root.composer.attach(&image).unwrap();
            root.remember_fresh_choice();
            root.desktop_services = true;
            root
        });
        let (key, supervisor, scratch_path) = view.update(cx, |root, cx| {
            root.dispatch("composer.send").unwrap();
            root.composer.set_draft("続きの質問です");
            root.dispatch("composer.send").unwrap();
            complete_fresh_reservation(root);
            let key = root.displayed_key().unwrap();
            assert!(!root.new_thread.open);
            assert!(root.visible_sidebar_keys().contains(&key));
            assert_eq!(root.local_jobs.len(), 1);
            assert!(root.composer.draft.is_empty());
            assert!(root.composer.attachments.is_empty());
            let session = root.transcript_session().unwrap();
            assert_eq!(session.title.as_deref(), Some("最初の質問"));
            let scratch_path = session.cwd.as_ref().unwrap().clone();
            assert!(hisyocode_core::worktrees::is_scratch_path_str(&scratch_path.display().to_string()));
            assert!(scratch_path.is_dir());
            assert_eq!(root.fill.prefs.last_folder, None);
            assert!(root.recent_folders().is_empty());
            assert_eq!(workspaces::folder_name(&scratch_path.display().to_string()), "一時作業");
            let (group, label) = super::super::sidebar_index::SidebarRequest::capture(root)
                .group(&key, Some(session), &Location::Native, None);
            assert_eq!(group, "folder:local:native:scratch");
            assert_eq!(label, "一時作業");
            let prompt = &root.pending_prompts[&key][0];
            assert!(matches!(&prompt.item, TurnItem::UserMessage { text } if text == "最初の質問"));
            assert_eq!(prompt.images, [image]);
            let supervisor = root.live.supervisor_handle().unwrap();
            assert!(supervisor.list().is_empty());
            cx.notify();
            (key, supervisor, scratch_path)
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("fresh-starting").is_some());
        assert!(cx.debug_bounds("user-message-bubble").is_some());
        assert!(cx.debug_bounds("pending-user-message").is_some());
        assert!(cx.debug_bounds("transcript-attachment-thumb").is_some());

        let (completed, events) = mpsc::channel();
        supervisor.subscribe(Arc::new(move |record| {
            if matches!(&record.event, AgentEvent::Item { kind: ItemKind::UserMessage, .. } | AgentEvent::TurnCompleted { .. }) {
                let _ = completed.send(record.event.clone());
            }
        }));
        let start = view.update(cx, |root, cx| {
            assert_eq!(root.composer.send_mode, "now");
            assert_eq!(root.queue.list(&key)[0].text, "続きの質問です");
            assert!(root.composer.draft.is_empty());
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.is_empty());
            root.local_jobs.pop().unwrap().1
        });
        let finish = start().unwrap();
        assert!(matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(),
            AgentEvent::Item { text, .. } if text == "最初の質問"));
        assert!(matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(), AgentEvent::TurnCompleted { .. }));
        view.update(cx, |root, cx| {
            finish(root).unwrap();
            let info = supervisor.list().pop().unwrap();
            assert_eq!(root.displayed_key().as_ref(), Some(&key));
            assert_eq!(root.transcript_session().unwrap().id.0, info.thread_id.0);
            assert_eq!(PathBuf::from(&root.live.cwd), scratch_path);
            assert_eq!(root.list.sessions.len(), 1);
            assert!(root.fresh_launches[&key].sent());
            root.live.refresh();
            root.flush_queue_background(cx);
            assert!(root.refresh.queue_sending.contains_key(&key), "{info:?}");
            cx.notify();
        });
        cx.run_until_parked();
        assert!(matches!(events.recv_timeout(Duration::from_secs(2)).unwrap(),
            AgentEvent::Item { text, .. } if text == "続きの質問です"));
        view.update(cx, |root, _| {
            super::refresh::wait_agent_jobs(root);
            assert!(root.queue.list(&key).is_empty());
            assert_eq!(root.displayed_key().as_ref(), Some(&key));
            assert!(root.fresh_launches.get(&key).is_some_and(|launch| launch.sent()));
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("user-message-bubble").is_some());
        let second_scratch = view.update(cx, |root, _| {
            root.open_new_thread().unwrap();
            assert!(root.new_thread.cwd.is_empty());
            assert_eq!(root.fill.prefs.last_folder, None);
            root.composer.set_draft("別の相談");
            root.dispatch("composer.send").unwrap();
            complete_fresh_reservation(root);
            let path = root.transcript_session().unwrap().cwd.as_ref().unwrap().clone();
            assert!(hisyocode_core::worktrees::is_scratch_path_str(&path.display().to_string()));
            assert_ne!(path, scratch_path);
            assert!(path.is_dir());
            assert_eq!(root.fill.prefs.last_folder, None);
            path
        });
        std::fs::remove_dir_all(scratch_path).unwrap();
        std::fs::remove_dir_all(second_scratch).unwrap();
    }

    #[gpui::test]
    fn failed_local_fresh_start_restores_the_first_draft_in_its_thread(cx: &mut gpui::TestAppContext) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.live = fake_live();
            root.open_new_thread().unwrap();
            root.set_fresh_folder(std::env::temp_dir().display().to_string());
            root.composer.set_draft("最初の質問");
            root.composer.attach(&path).unwrap();
            root.remember_fresh_choice();
            root.desktop_services = true;
            root
        });
        view.update(cx, |root, cx| {
            root.dispatch("composer.send").unwrap();
            complete_fresh_reservation(root);
            let key = root.displayed_key().unwrap();
            root.composer.set_draft("キューで待つ質問");
            root.dispatch("composer.send").unwrap();
            root.composer.set_draft("編集中");
            root.queue_edit().unwrap();
            root.composer.set_draft("キューの編集後");
            root.live.supervisor_handle().unwrap().shutdown();
            let job = root.local_jobs.pop().unwrap().1;
            job().unwrap()(root).unwrap();
            assert_eq!(root.displayed_key(), Some(key.clone()));
            assert_eq!(root.composer.draft, "キューの編集後");
            root.queue_apply_edit().unwrap();
            assert_eq!(root.composer.draft, "最初の質問\n\n編集中");
            assert_eq!(root.composer.attachments[0].path, path);
            assert!(root.fresh_launch_failed(&key));
            assert!(!root.new_thread.open);
            assert_eq!(root.queue.list(&key)[0].text, "キューの編集後");
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("fresh-start-error").is_some());
        assert!(cx.debug_bounds("fresh-starting").is_none());
        assert!(cx.debug_bounds("user-message-bubble").is_none());
    }
}
