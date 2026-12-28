use super::*;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProviderTab {
    pub(super) id: ProviderId,
    pub(super) disabled: Option<String>,
    pub(super) missing: bool,
    pub(super) in_scope: bool,
}

#[derive(Clone)]
pub(in crate::root) struct ModelRow {
    pub(super) provider: ProviderId,
    pub(super) model: Model,
    pub(super) favorite: bool,
    pub(super) recent_rank: Option<usize>,
    pub(super) recent_order_rank: Option<usize>,
}

#[derive(Clone)]
pub(super) enum PickerRow {
    Group(String, bool, usize),
    Model(ModelRow),
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum PickerFocus {
    #[default]
    Search,
    Providers,
    Effort,
    Permissions,
}

#[derive(Default)]
pub(in crate::root) struct Picker {
    pub(super) account_profiles: BTreeMap<String, Vec<String>>,
    pub(super) presets: Vec<hisyocode_core::settings::presets::Preset>,
    pub(super) account_target: Option<AccountTarget>,
    /// Display names per provider, keyed by folder name ("" is the default account).
    pub(super) account_labels: BTreeMap<String, BTreeMap<String, String>>,
    pub(super) account_job: Option<gpui::Task<()>>,
    pub(super) thread_account: Option<ThreadAccount>,
    pub(super) account_switches: std::collections::HashMap<ThreadId, AccountSwitch>,
    pub(super) tab: Option<ProviderId>,
    pub(super) favorites: bool,
    pub(super) location_open: bool,
    pub(in crate::root) query: String,
    pub(in crate::root) selected_all: bool,
    pub(super) highlight: Option<usize>,
    pub(super) expanded: BTreeSet<String>,
    pub(super) focus: PickerFocus,
    pub(super) effort_highlight: usize,
    pub(super) permission_highlight: usize,
    pub(super) slash_permission: Option<(ThreadKey, ProviderId, PermissionMode)>,
    pub(super) scroll: UniformListScrollHandle,
    pub(super) folder: FolderBrowser,
    pub(super) workspace_folder_scroll: ScrollHandle,
    pub(super) effort_scroll: ScrollHandle,
    pub(super) auto_favorites: bool,
    pub(super) recent: bool,
    pub(super) recent_order: Vec<FavoriteModel>,
    pub(super) recent_order_loaded: bool,
    pub(super) focus_effort_pending: bool,
    pub(super) model_source: Option<ModelRowsSource>,
    pub(super) input_generation: u64,
    pub(super) model_job: Option<gpui::Task<()>>,
    pub(super) rows: Arc<Vec<PickerRow>>,
    pub(super) rows_list: Option<ShownModelList>,
    pub(super) model_catalog: Option<(Option<String>, u64, Arc<ModelCatalog>)>,
}

/// Where the picker lists accounts. `session` is set for an existing local thread.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct AccountTarget {
    pub(super) location: Location,
    pub(super) session: Option<String>,
}

/// A running account change. The last account picked meanwhile runs after it.
pub(super) struct AccountSwitch {
    pub(super) target: Option<String>,
    pub(super) next: Option<Option<String>>,
    /// Prompts an earlier change in this run took back. They go out once the last one is done.
    pub(super) undelivered: Vec<hisyocode_core::agent::SentPrompt>,
}

/// The saved account of the selected thread, read off the UI thread.
#[derive(Clone)]
pub(super) struct ThreadAccount {
    pub(super) thread: ThreadId,
    pub(super) provider: ProviderId,
    pub(super) location: Location,
    pub(super) cwd: PathBuf,
    pub(super) native_id: String,
    pub(super) current: Option<String>,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct ModelFilter {
    pub(super) location: Location,
    pub(super) remote: Option<String>,
    pub(super) tabs: Vec<ProviderTab>,
    pub(super) tab: Option<ProviderId>,
    pub(super) favorites: bool,
    pub(super) auto_favorites: bool,
    pub(super) recent: bool,
    pub(super) recent_order: Vec<FavoriteModel>,
    pub(super) query: String,
    pub(super) expanded: BTreeSet<String>,
}

/// モデルの行を並べている一覧。同じ一覧のうちは、計算し直しの間も前の行を見せる。
#[derive(PartialEq)]
pub(super) struct ShownModelList {
    pub(super) target: super::super::file_preview::FileTabScope,
    pub(super) location: Location,
    pub(super) remote: Option<String>,
    pub(super) tab: Option<ProviderId>,
    pub(super) favorites: bool,
    pub(super) recent: bool,
}

pub(super) struct ModelRowsSource {
    pub(super) target: super::super::file_preview::FileTabScope,
    pub(super) revision: u64,
    pub(super) input_generation: u64,
    pub(super) prefs: Arc<ModelPrefs>,
    pub(super) filter: ModelFilter,
}

impl PartialEq for ModelRowsSource {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target && self.revision == other.revision
            && self.input_generation == other.input_generation && Arc::ptr_eq(&self.prefs, &other.prefs) && self.filter == other.filter
    }
}

impl ModelFilter {
    pub(super) fn visible_models(&self, catalog: &ModelCatalog, tab: &ProviderTab, prefs: &ModelPrefs) -> Vec<ModelRow> {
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

    pub(super) fn rows(&self, catalog: &ModelCatalog, prefs: &ModelPrefs) -> (bool, Vec<PickerRow>) {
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

pub(super) fn provider_disabled(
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

pub(super) fn model_matches(model: &Model, id: &str) -> bool {
    model.matches_id(id)
}

/// 右列の上からの順番を、見出しも数えた子の位置にする。
pub(super) fn setting_child(model: &Model, setting: usize) -> usize {
    let mut end = model.efforts.len();
    let effort_label = usize::from(end > 0);
    let option_labels = model.options.iter().take_while(|option| {
        let start = end;
        end += option.choices.len();
        setting >= start
    }).count();
    1 + effort_label + option_labels + setting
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

pub(super) fn ranked_models(rows: Vec<ModelRow>, query: &str) -> Vec<ModelRow> {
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

pub(in crate::root) fn ranked_catalog_models(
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

pub(super) fn jump_row(rows: &[PickerRow], number: usize) -> Option<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| matches!(row, PickerRow::Model(_)))
        .nth(number.checked_sub(1)?)
        .map(|(index, _)| index)
}

pub(super) fn adjacent_provider(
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

impl RootView {
    pub(in crate::root) fn scoped_model(&self, provider: &ProviderId, model: &str) -> FavoriteModel {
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

    pub(super) fn model_rows_source(&self) -> Option<ModelRowsSource> {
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

    pub(super) fn model_rows_current(&self, rows: &Arc<Vec<PickerRow>>) -> bool {
        Arc::ptr_eq(rows, &self.picker.rows)
            && self.picker.model_source.as_ref().is_some_and(|source| {
                self.model_rows_source().as_ref() == Some(source)
            })
            && self.picker.model_job.is_none()
    }

    pub(super) fn current_model_rows(&self) -> Arc<Vec<PickerRow>> {
        if self.model_rows_current(&self.picker.rows) {
            self.picker.rows.clone()
        } else {
            Arc::default()
        }
    }

    pub(super) fn shown_model_list(&self) -> Option<ShownModelList> {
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
    pub(super) fn displayed_model_rows(&self) -> Option<Arc<Vec<PickerRow>>> {
        (self.picker.rows_list.is_some() && self.picker.rows_list == self.shown_model_list())
            .then(|| self.picker.rows.clone())
    }

    /// 押した行が、いま画面に出ている行か。
    pub(super) fn model_rows_displayed(&self, rows: &Arc<Vec<PickerRow>>) -> bool {
        self.displayed_model_rows().is_some_and(|shown| Arc::ptr_eq(&shown, rows))
    }

    pub(super) fn account_target(&self) -> Option<AccountTarget> {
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
        self.composer_provider().filter(|id| hisyocode_core::providers::account_profiles::supported(id.as_str()))?;
        Some(AccountTarget { location: self.composer_location(), session: Some(session.id.0.clone()) })
    }

    pub(in crate::root) fn refresh_picker_accounts(&mut self, cx: &mut Context<Self>) {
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
            use hisyocode_core::providers::account_profiles::{AccountHome, PROVIDERS};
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
    pub(in crate::root) fn switching_account(&self) -> Option<Option<&str>> {
        let switch = self.picker.account_switches.get(&self.picker.thread_account.as_ref()?.thread)?;
        Some(switch.next.as_ref().unwrap_or(&switch.target).as_deref())
    }

    /// Carry the conversation into another account. The next send resumes it there.
    pub(in crate::root) fn switch_thread_account(&mut self, name: Option<String>) -> Result<(), String> {
        let account = self.picker.thread_account.clone().ok_or("このスレッドはアカウントを替えられません")?;
        if let Some(switch) = self.picker.account_switches.get_mut(&account.thread) {
            switch.next = (switch.target != name).then_some(name);
            return Ok(());
        }
        if account.current == name {
            if account.provider.as_str() == "claude" {
                hisyocode_core::providers::account_profiles::remember_claude(
                    &hisyocode_core::sys::home_dir(), &account.location, name.as_deref(),
                )?;
            }
            return Ok(());
        }
        self.start_account_switch(account, name, self.selected_key(), Vec::new())
    }

    fn start_account_switch(
        &mut self, account: ThreadAccount, name: Option<String>, key: Option<ThreadKey>, undelivered: Vec<hisyocode_core::agent::SentPrompt>,
    ) -> Result<(), String> {
        let base = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let client = self.live.client();
        let label = self.account_label(account.provider.as_str(), name.as_deref());
        self.picker.account_switches.insert(account.thread.clone(), AccountSwitch { target: name.clone(), next: None, undelivered });
        let (work, target) = (account.clone(), name.clone());
        self.serial_command("thread.account", move || {
            let supervisor = client.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
            let conversation = hisyocode_core::providers::account_transfer::Conversation {
                provider: work.provider.as_str(), location: &work.location,
                cwd: &work.cwd, native_id: &work.native_id,
            };
            let undelivered = supervisor.switch_account(&base, &work.thread, conversation, work.current.as_deref(), target.clone(), true)
                .map_err(|error| error.to_string())?;
            let remembered = if work.provider.as_str() == "claude" {
                hisyocode_core::providers::account_profiles::remember_claude(
                    &hisyocode_core::sys::home_dir(), &work.location, target.as_deref(),
                )
            } else {
                Ok(())
            };
            Ok((undelivered.unwrap_or_default(), remembered))
        }, move |root, result| {
            let (next, mut undelivered) = root.picker.account_switches.remove(&account.thread)
                .map_or((None, Vec::new()), |switch| (switch.next, switch.undelivered));
            let mut account = account;
            let outcome = result.and_then(|(returned, remembered)| {
                undelivered.extend(returned);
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
                return root.start_account_switch(account, next, key, undelivered);
            }
            let key = key.unwrap_or_else(|| ThreadKey::for_runtime(account.provider.as_str(), &account.thread.0));
            root.resend_undelivered(&key, undelivered);
            outcome?;
            root.fill.note(format!("「{label}」に切り替えました"));
            Ok(())
        })
    }

    /// Reloads the picker's accounts the next time it is shown.
    pub(in crate::root) fn picker_accounts_changed(&mut self) {
        self.picker.account_target = None;
    }

    pub(in crate::root) fn account_label(&self, provider: &str, name: Option<&str>) -> String {
        static EMPTY: std::sync::LazyLock<BTreeMap<String, String>> = std::sync::LazyLock::new(BTreeMap::new);
        let labels = self.picker.account_labels.get(provider).unwrap_or(&EMPTY);
        hisyocode_core::providers::account_profiles::display_name(labels, name)
    }

    pub(in crate::root) fn sync_model_picker(&mut self, cx: &mut Context<Self>) {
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
    pub(super) fn picker_rows(&self, tabs: &[ProviderTab], prefs: &ModelPrefs) -> Vec<PickerRow> {
        self.model_filter(tabs.to_vec()).rows(self.composer_catalog(), prefs).1
    }

    #[cfg(test)]
    pub(super) fn visible_models(&self, tab: &ProviderTab, prefs: &ModelPrefs) -> Vec<ModelRow> {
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

    pub(in crate::root) fn toggle_composer_menu(&mut self, menu: ComposerMenu) {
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
                self.picker.presets = hisyocode_core::settings::presets::list(&hisyocode_core::sys::home_dir());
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

    pub(super) fn browse_provider(&mut self, provider: Option<ProviderId>) {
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

    pub(super) fn select_provider_without_model(&mut self, provider: &ProviderId) -> bool {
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

    pub(super) fn activate_model_row(&mut self, index: usize, row: PickerRow) -> bool {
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
                        self.last_error = self.open_provider_switch_dialog(row.provider, row.model.id_with_options(None, None), effort).err();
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
                let current = self.current_model_id().filter(|_| same);
                let model_id = row.model.id_with_options(current.as_deref(), None);
                let recent = self.scoped_model(&row.provider, &row.model.id);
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
                            hisyocode_core::providers::account_profiles::launch_choice_from(
                                &self.frame_data().defaults.clone(),
                                &self.fill.prefs,
                                &hisyocode_core::providers::account_profiles::last_launches(&self.refresh_home()),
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
                    .or_else(|| self.term_base.as_ref().map(|home| hisyocode_core::providers::model_prefs::load_from(home)))
                    .unwrap_or_default();
                next.recent.retain(|item| item != &recent);
                next.recent.insert(0, recent.clone());
                next.recent.truncate(hisyocode_core::providers::model_prefs::RECENT_MODEL_LIMIT);
                if let Some(home) = self.term_base.as_ref() {
                    if let Err(err) = hisyocode_core::providers::model_prefs::record_recent(home, recent) {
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

    pub(super) fn picker_effort_model<'a>(&self, rows: &'a [PickerRow]) -> Option<(usize, &'a ModelRow)> {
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
        if row.model.efforts.is_empty() && row.model.options.is_empty() {
            return;
        }
        let chosen = self.chosen_effort();
        let selected = row.model.effort_or_default(chosen.as_deref());
        self.picker.effort_highlight = row.model.efforts.iter()
            .position(|level| Some(level.as_str()) == selected)
            .unwrap_or(0);
        self.picker.focus = PickerFocus::Effort;
    }

    /// 右列の上からの順番で選ぶ。思考量の下に、モデルの項目が続く。
    pub(super) fn pick_model_setting(&mut self, row_index: usize, row: &ModelRow, index: usize) {
        let efforts = row.model.efforts.len();
        if index < efforts {
            return self.pick_model_effort(row_index, row, index);
        }
        let Some((option, choice)) = row.model.options.iter()
            .flat_map(|option| option.choices.iter().map(move |choice| (option, choice)))
            .nth(index - efforts) else { return };
        let change = Some((option.id.as_str(), choice.value.as_str()));
        if self.can_switch_provider() && self.active_provider_id().as_ref() != Some(&row.provider) {
            let effort = row.model.effort_or_default(self.chosen_effort().as_deref()).map(str::to_owned);
            self.last_error = self.open_provider_switch_dialog(
                row.provider.clone(), row.model.id_with_options(None, change), effort,
            ).err();
            return;
        }
        if !self.new_composer() && !self.live_model_options_supported() {
            return;
        }
        if self.activate_model_row(row_index, PickerRow::Model(row.clone())) {
            let model = row.model.id_with_options(self.current_model_id().as_deref(), change);
            self.set_model_options(model);
            self.picker.focus = PickerFocus::Effort;
            self.picker.effort_highlight = index;
        }
    }

    pub(super) fn pick_model_effort(&mut self, row_index: usize, row: &ModelRow, effort_index: usize) {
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

    pub(in crate::root) fn toggle_model_ultracode(&mut self, row_index: usize, row: &ModelRow) {
        if !self.new_composer() && !self.live_model_options_supported() {
            return;
        }
        if self.activate_model_row(row_index, PickerRow::Model(row.clone())) {
            self.set_ultracode(!self.chosen_ultracode());
        }
    }

    pub(in crate::root) fn focus_model_search(&mut self) {
        self.picker.focus = PickerFocus::Search;
    }

    pub(in crate::root) fn picker_input_field(&self) -> Option<InputField> {
        match self.composer_menu {
            Some(ComposerMenu::Model) if self.picker.focus == PickerFocus::Search => Some(InputField::Model),
            Some(ComposerMenu::Folder) => Some(InputField::Folder),
            _ => None,
        }
    }

    pub(in crate::root) fn set_picker_query(&mut self, query: String) {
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
                let settings = efforts.len() + target.map_or(0, |(_, row)| {
                    row.model.options.iter().map(|option| option.choices.len()).sum::<usize>()
                });
                match key {
                    "left" | "shift-tab" => self.picker.focus = PickerFocus::Search,
                    "up" => {
                        self.picker.effort_highlight =
                            self.picker.effort_highlight.saturating_sub(1)
                    }
                    "down" => {
                        self.picker.effort_highlight =
                            (self.picker.effort_highlight + 1).min(settings.saturating_sub(1))
                    }
                    "enter" | "space" => {
                        if let Some((index, row)) = target {
                            self.pick_model_setting(index, row, self.picker.effort_highlight);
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
                if let Some((_, row)) = target {
                    self.picker.effort_scroll.scroll_to_item(setting_child(&row.model, self.picker.effort_highlight));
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

    pub(in crate::root) fn open_provider_switch_picker(&mut self) -> Result<(), String> {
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

    pub(super) fn open_generic_folder_picker(&mut self) {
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

    pub(in crate::root) fn start_folder_picker(&mut self, folder: String) {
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
