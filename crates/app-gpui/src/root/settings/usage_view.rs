use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    div, point, px, relative, rgb, size, AnimationExt, App, AvailableSpace, Bounds, ClickEvent, Context, Div,
    FontWeight, Pixels, Point, ScrollHandle, SharedString, Size, Window,
};
use hisyocode_core::agent::{
    location::Location, probe_limit_at, Availability, LimitEvent, LimitEvents, LocatedLimit, ProviderId,
    RateLimitSnapshot, RateWindow, UsageState,
};
use hisyocode_core::session::{AgentKind, ModelSelection, Session, TokenUsage};
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::usage::{format_exact_tokens, Forecast, format_usage_tokens, format_usage_usd, quote_usage};
use hisyocode_core::usage::usage_history::{
    self, day_label, AgyCache, Day, LimitCache, ModelSummary, Project, ThreadUsage, Totals,
    StampedUsage, UsageFileStamp, UsageReader, UsageReport, UsageThread,
};
use hisyocode_core::{providers::account_profiles, dlog, event_replay, events, providers::model_prefs, sys, project::workspaces::Workspaces};

use super::{Focus, RootView};
use crate::live::{location_label, provider_label, LivePanel};
use crate::session_list::{display_title, runtime_name};
use crate::theme::{self, Theme};

mod chart;
mod limits;

use chart::{breakdown, card, choice, trend};
#[cfg(test)]
use chart::{cost_note, nice_tick};
pub(in crate::root) use chart::amount;
use limits::{
    drop_removed_account_limits, remote_limit_probes, same_limit_location, start_stale_limit_probes,
    sync_limit_probes, AccountNames, LIMIT_BACKGROUND_INTERVAL, LIMIT_VISIBLE_INTERVAL, LimitProbe,
};
#[cfg(test)]
use limits::{limit_refresh_due, limit_reset_passed, LIMIT_ERROR_DURATION, LIMIT_TURN_INTERVAL};
pub(crate) use limits::ThreadLimit;

#[derive(Default)]
pub(in crate::root) struct UsagePage {
    pub open: bool,
    return_focus: Option<Focus>,
    long_range: bool,
    pub(in crate::root) tab: Tab,
    metric: Metric,
    breakdown: Breakdown,
    chart_animation_revision: u64,
    hovered: Option<UsageHover>,
    scroll: ScrollHandle,
    data: Option<PageData>,
    pub(in crate::root) data_revision: u64,
    pub(in crate::root) agy: Arc<Mutex<AgyCache>>,
    busy: bool,
    report_job: u64,
    local_usage_cache: LocalUsageCache,
    next_refresh: Option<Instant>,
    limits: LimitCache,
    limit_cache_loaded: bool,
    limit_cache_loading: bool,
    limit_cache_dirty: bool,
    limit_cache_saving: bool,
    limit_events: Option<LimitEvents>,
    limit_providers: Vec<ProviderId>,
    limit_probes: Vec<LimitProbe>,
    limit_accounts: Vec<(Location, ProviderId, AccountNames)>,
}

impl UsagePage {
    pub(in crate::root) fn with_tab(tab: Tab) -> Self { Self { tab, ..Default::default() } }

    fn start_report(&mut self, now: Instant) -> Option<u64> {
        if self.busy || (self.data.is_some() && self.next_refresh.is_some_and(|at| now < at)) {
            return None;
        }
        self.busy = true;
        self.report_job += 1;
        self.next_refresh = Some(now);
        Some(self.report_job)
    }

    fn finish_report(&mut self, job: u64, data: Option<PageData>, cache: LocalUsageCache, now: Instant) -> bool {
        if !self.busy || job != self.report_job {
            return false;
        }
        self.busy = false;
        self.local_usage_cache = cache;
        // An explicit refresh requested mid-flight stays due on the next render.
        if self.next_refresh.is_some() {
            self.next_refresh = Some(now + Duration::from_secs(if self.open { 4 } else { 10 }));
        }
        if let Some(data) = data {
            self.merge_history_limits(&data.local.threads);
            self.data = Some(data);
            self.data_revision += 1;
        }
        true
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::root) enum Tab {
    #[default]
    Trend,
    Breakdown,
    Limits,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Metric {
    #[default]
    Total,
    Input,
    Cached,
    Output,
    Cost,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Breakdown {
    #[default]
    Provider,
    Model,
    Project,
    Thread,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UsageHover {
    Stat(&'static str),
    Day(i64),
    Row(usize),
}

struct PageData {
    reports: [Option<UsageReport>; 2],
    summary: ModelSummary,
    local: Arc<LocalUsage>,
    inputs: Option<Arc<ReportInputs>>,
}

#[derive(PartialEq)]
struct ReportInputs {
    workspaces: Workspaces,
    opencode: BTreeMap<ThreadKey, (TokenUsage, ModelSelection)>,
    remote: Vec<Source>,
    prefs: model_prefs::ModelPrefs,
    rates: Option<Arc<hisyocode_core::usage::Rates>>,
    day: Option<i64>,
    // The day stays the same while a future-dated receipt becomes reportable.
    at_ms: u64,
    next_record: Option<u64>,
}

impl ReportInputs {
    fn matches(&self, next: &Self) -> bool {
        self.day.is_some()
            && self.day == next.day
            && self.at_ms <= next.at_ms
            && self.next_record.is_none_or(|at| at > next.at_ms)
            && self.workspaces == next.workspaces
            && self.opencode == next.opencode
            && self.remote == next.remote
            && self.prefs == next.prefs
            && match (&self.rates, &next.rates) {
                (Some(rates), Some(next_rates)) if Arc::ptr_eq(rates, next_rates) => true,
                _ => self.rates == next.rates,
            }
    }
}

#[derive(Clone, Default, PartialEq)]
struct LocalUsage {
    threads: Vec<Source>,
    skipped: usize,
}

#[derive(Clone)]
struct Source {
    key: ThreadKey,
    title: String,
    provider: String,
    tier: Option<String>,
    cwd: Option<std::path::PathBuf>,
    location: Location,
    remote: Option<String>,
    account: Option<String>,
    usage: Arc<ThreadUsage>,
    /// Antigravity の会話の ID と、このスレッドの記録。
    agy: Option<(String, UsageFileStamp)>,
}

impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.title == other.title && self.provider == other.provider
            && self.tier == other.tier && self.cwd == other.cwd && self.location == other.location
            && self.remote == other.remote && self.account == other.account
            && self.agy.as_ref().map(|(id, _)| id) == other.agy.as_ref().map(|(id, _)| id)
            && (Arc::ptr_eq(&self.usage, &other.usage) || self.usage == other.usage)
    }
}

impl Source {
    fn from_session(session: &Session, key: ThreadKey, usage: Arc<ThreadUsage>, account: Option<String>) -> Self {
        Self {
            key,
            title: display_title(session).to_owned(),
            provider: runtime_name(&session.agent).to_owned(),
            tier: session.model.service_tier.clone(),
            cwd: session.cwd.clone(),
            location: session.location.clone().unwrap_or_default(),
            remote: None,
            account,
            usage,
            agy: None,
        }
    }

    fn project(&self, workspaces: &hisyocode_core::project::workspaces::Workspaces) -> Project {
        if let Some(workspace) = workspaces.membership(
            &self.key,
            self.cwd.as_deref(),
            &self.location,
            self.remote.as_deref(),
        ) {
            return Project {
                key: format!("workspace:{}", workspace.id),
                name: workspace.name.clone(),
                detail: Some(workspace.folder.clone()),
            };
        }
        let path = self.cwd.as_ref().map(|path| path.to_string_lossy());
        // リモートの Windows パスも、表示中の OS に依存せず末尾を取る。
        let name = path
            .as_deref()
            .and_then(|path| {
                path.trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
            })
            .filter(|name| !name.is_empty())
            .unwrap_or("その他");
        Project {
            key: format!("{:?}:{:?}:{path:?}", self.remote, self.location),
            name: name.to_owned(),
            detail: path.map(|path| path.into_owned()),
        }
    }

    fn thread<'a>(&'a self, project: &'a Project) -> UsageThread<'a> {
        UsageThread {
            key: &self.key,
            title: &self.title,
            provider: &self.provider,
            tier: self.tier.as_deref(),
            usage: &self.usage,
            project,
        }
    }
}

pub(in crate::root) fn load_thread_usage(home: &Path, id: &str) -> Result<(Session, ThreadUsage, Option<String>), String> {
    let records = events::load(home, id).map_err(|error| error.to_string())?;
    let meta = event_replay::load_meta(home, id);
    let inherited = meta
        .as_ref()
        .and_then(|meta| meta.parent.as_deref())
        .filter(|parent| *parent != id)
        .and_then(|parent| events::load(home, parent).ok())
        .map_or(0, |parent| usage_history::inherited_prefix(&records, &parent));
    let (session, usage) = usage_history::from_events(id, meta.as_ref(), &records, inherited);
    Ok((session, usage, meta.and_then(|meta| meta.account_profile)))
}

#[derive(Clone, PartialEq, Eq)]
struct ThreadStamp {
    log: UsageFileStamp,
    meta: Option<UsageFileStamp>,
}

struct CachedThreadUsage {
    stamp: ThreadStamp,
    parent: Option<PathBuf>,
    parent_stamp: Option<ThreadStamp>,
    reader: Option<UsageReader>,
    stamped_usage: Option<StampedUsage>,
    source: Source,
    opencode: Option<(ThreadKey, TokenUsage, ModelSelection)>,
}

#[derive(Default)]
struct LocalUsageCache {
    home: Option<PathBuf>,
    threads: BTreeMap<String, CachedThreadUsage>,
}

impl LocalUsageCache {
    fn opencode_usage(&self) -> BTreeMap<ThreadKey, (TokenUsage, ModelSelection)> {
        self.threads.values().filter_map(|cached| cached.opencode.as_ref().map(|(key, usage, model)| {
            (key.clone(), (usage.clone(), model.clone()))
        })).collect()
    }

    fn load(&mut self, home: Option<&Path>, mut warm: impl FnMut(&Path, &str) -> Option<(Session, ThreadUsage)>) -> (LocalUsage, usize) {
        if self.home.as_deref() != home {
            self.threads.clear();
            self.home = home.map(Path::to_owned);
        }
        let Some(home) = home else { return (LocalUsage::default(), 0) };
        let ids = event_replay::list_thread_ids(home);
        let present: BTreeSet<_> = ids.iter().map(String::as_str).collect();
        self.threads.retain(|id, _| present.contains(id.as_str()));
        let mut local = LocalUsage::default();
        let mut reads = 0;
        let mut prefixes = BTreeMap::new();
        for id in &ids {
            let Ok(path) = events::log_path(home, id) else {
                local.skipped += 1;
                continue;
            };
            let loaded = (|| -> Result<_, String> {
                let log = UsageFileStamp::read(&path).map_err(|error| error.to_string())?;
                let meta = UsageFileStamp::read(&path.with_extension("meta.json")).ok();
                let stamp = ThreadStamp { log, meta };
                if self.threads.get(id).is_none_or(|cached| cached.stamp != stamp) {
                    let meta = event_replay::load_meta(home, id);
                    let parent_id = meta.as_ref().and_then(|meta| meta.parent.as_deref()).filter(|parent| *parent != id);
                    let parent = parent_id.and_then(|parent| events::log_path(home, parent).ok());
                    let warm_result = parent_id.is_none().then(|| warm(home, id)).flatten()
                        .filter(|(session, _)| session.title.is_some());
                    let (reader, session, usage, stamped_usage) = if let Some((session, usage)) = warm_result {
                        // Warm history has current usage; any cached reader belongs to an older stamp.
                        (None, session, Arc::new(usage), None)
                    } else {
                        let (reader, resume) = self.threads.get_mut(id).map_or_else(|| (None, false), |cached| {
                            (cached.reader.take(), cached.stamp.meta == stamp.meta)
                        });
                        let had_reader = reader.is_some();
                        let mut reader = reader.unwrap_or_default();
                        reads += 1;
                        let (session, stamped_usage) = match reader.read(&path, id, meta.as_ref(), resume) {
                            Ok(read) => read,
                            Err(error) => {
                                if had_reader {
                                    if let Some(cached) = self.threads.get_mut(id) { cached.reader = Some(reader); }
                                }
                                return Err(error.to_string());
                            }
                        };
                        let usage = stamped_usage.after_prefix(0);
                        (Some(reader), session, usage, Some(stamped_usage))
                    };
                    let agy = (usage_history::is_agy(runtime_name(&session.agent)) && session.id.0 != *id)
                        .then(|| (session.id.0.clone(), stamp.log.clone()));
                    let (session, _) = crate::session_list::finish_owned_thread(home, id, session);
                    let opencode = (session.agent == AgentKind::OpenCode && session.usage != TokenUsage::default())
                        .then(|| (ThreadKey::of(&session), session.usage.clone(), session.model.clone()));
                    let mut source = Source::from_session(
                        &session, ThreadKey::of(&session), usage,
                        meta.and_then(|meta| meta.account_profile),
                    );
                    source.agy = agy;
                    self.threads.insert(id.clone(), CachedThreadUsage {
                        stamp: stamp.clone(), parent, parent_stamp: None, reader, stamped_usage, source, opencode,
                    });
                }
                Ok(())
            })();
            if let Err(error) = loaded {
                dlog::err("app.usage.history", &format!("thread={id} {error}"));
            }
            // 読めなかった会話は、前に読めた分で集計を続ける。
            match self.threads.get(id) {
                Some(cached) => {
                    if let Some(reader) = &cached.reader {
                        prefixes.insert(path, (cached.stamp.clone(), reader.prefix.clone()));
                    }
                }
                None => local.skipped += 1,
            }
        }
        let referenced_parents: BTreeSet<_> = self.threads.values().filter_map(|cached| cached.parent.clone()).collect();
        for id in &ids {
            let Some(path) = events::log_path(home, id).ok() else { continue };
            let Some(cached) = self.threads.get_mut(id) else { continue };
            if !referenced_parents.contains(&path) || cached.reader.is_some() { continue; }
            let meta = event_replay::load_meta(home, id);
            let mut reader = UsageReader::default();
            match reader.read(&path, id, meta.as_ref(), false) {
                Ok(_) => {}
                Err(error) => {
                    dlog::err("app.usage.history", &format!("thread={id} {error}"));
                    continue;
                }
            }
            prefixes.insert(path, (cached.stamp.clone(), reader.prefix.clone()));
            cached.reader = Some(reader);
            reads += 1;
        }
        for id in &ids {
            let Some(cached) = self.threads.get_mut(id) else { continue };
            let parent = cached.parent.as_ref().and_then(|path| prefixes.get(path));
            let parent_stamp = parent.map(|(stamp, _)| stamp);
            if cached.parent_stamp.as_ref() != parent_stamp {
                let inherited = parent.zip(cached.reader.as_ref())
                    .map_or(0, |((_, prefix), own)| own.prefix.inherited_from(prefix));
                if let Some(stamped_usage) = &cached.stamped_usage {
                    cached.source.usage = stamped_usage.after_prefix(inherited);
                }
                cached.parent_stamp = parent_stamp.cloned();
            }
            local.threads.push(cached.source.clone());
        }
        (local, reads)
    }
}

impl RootView {
    pub(in crate::root) fn open_usage(&mut self) {
        if !self.usage_page.open {
            self.usage_page.return_focus =
                Some(if self.settings.open || self.focus == Focus::Palette {
                    self.settings.return_focus
                } else {
                    self.focus
                });
            self.usage_page.next_refresh = None;
        }
        if self.settings.open {
            self.close_settings();
        }
        self.palette.close();
        self.composer_menu = None;
        self.project_git.picker = false;
        self.pending_confirm = None;
        self.find.close();
        self.usage_page.open = true;
        self.focus = Focus::List;
    }

    pub(in crate::root) fn close_usage(&mut self) {
        self.usage_page.open = false;
        self.usage_page.hovered = None;
        self.focus = self.usage_page.return_focus.take().unwrap_or(Focus::List);
    }

    pub(in crate::root) fn refresh_usage_on_render(&mut self, active: bool, cx: &mut Context<Self>) {
        if active || self.usage_page.next_refresh.is_none() {
            self.refresh_usage(cx);
        }
    }

    pub(in crate::root) fn refresh_usage(&mut self, cx: &mut Context<Self>) {
        if !self.usage_visible() {
            return;
        }
        let home = self.term_base.clone().filter(|_| self.desktop_services);
        if !self.usage_page.limit_cache_loaded {
            if let Some(home) = home {
                self.refresh_limit_cache(home, cx);
                return;
            }
        }
        self.refresh_usage_report(home, cx);
    }

    pub(in crate::root) fn usage_visible(&self) -> bool {
        if self.fullscreen_terminal() {
            return false;
        }
        if self.settings.open {
            self.desktop_services && self.settings.page() == crate::settings::Page::Data
        } else {
            self.usage_page.open || self.show_thread_info_cost()
        }
    }

    pub(in crate::root) fn trim_usage_report(&mut self) -> bool {
        if self.usage_visible() {
            return false;
        }
        let page = &mut self.usage_page;
        let trimmed = !page.local_usage_cache.threads.is_empty() || page.data.is_some();
        page.local_usage_cache = LocalUsageCache::default();
        page.data = None;
        trimmed
    }

    fn refresh_usage_report(&mut self, home: Option<std::path::PathBuf>, cx: &mut Context<Self>) {
        let page = &mut self.usage_page;
        let Some(job) = page.start_report(cx.background_executor().now()) else { return };
        let revision = self.refresh.revision;
        let warm_reader = self.refresh.usage_reader();
        let mut local_cache = std::mem::take(&mut page.local_usage_cache);
        let previous_local = page.data.as_ref().map(|data| data.local.clone());
        let previous_inputs = page.data.as_ref().and_then(|data| data.inputs.clone());
        let agy = page.agy.clone();
        let now = self.sidebar.now_ms;
        let workspaces = self.workspaces.clone();
        let remote: Vec<_> = self
            .remotes
            .iter()
            .flat_map(|remote| {
                remote.panel.threads.iter().filter_map(|thread| {
                    let session = remote.session(&thread.thread_id)?;
                    let usage = remote.usage_history(&thread.thread_id)?;
                    let mut source =
                        Source::from_session(session, remote.key(&thread.thread_id), usage, thread.account_profile.clone());
                    source.provider.clone_from(&thread.provider.0);
                    source.remote = Some(remote.remote.id.clone());
                    Some(source)
                })
            })
            .collect();
        for host in &self.remotes {
            for limit in remote_limit_probes(&host.panel) {
                page.limit_cache_dirty |= page.limits.merge(
                    Some(&host.remote.id), &limit.location, limit.provider.as_str(), limit.account.as_deref(), &limit.state,
                );
            }
        }
        page.merge_history_limits(&remote);
        let previous_accounts = page.limit_accounts.clone();
        let mut account_locations: Vec<_> = self.live.locations.clone();
        for limit in &page.limits.local {
            if !account_locations.iter().any(|location| same_limit_location(location, &limit.location)) {
                account_locations.push(limit.location.clone());
            }
        }
        cx.spawn(async move |root, cx| {
            let (data, accounts, local_cache) = cx
                .background_executor()
                .spawn(async move {
                    let started = Instant::now();
                    let (mut local, reads) = local_cache.load(home.as_deref(), warm_reader);
                    let opencode_usage = local_cache.opencode_usage();
                    if let Some(home) = home.as_deref() {
                        for source in &mut local.threads {
                            if let Some((native_id, log)) = &source.agy {
                                let records = agy.lock().unwrap().read(home, &source.location, native_id, Some(log));
                                if records != source.usage.records {
                                    source.usage = Arc::new(ThreadUsage {
                                        records,
                                        limits: source.usage.limits.clone(),
                                    });
                                }
                            }
                        }
                    }
                    for source in &local.threads {
                        if !account_locations.iter().any(|location| same_limit_location(location, &source.location)) {
                            account_locations.push(source.location.clone());
                        }
                    }
                    let mut accounts = Vec::new();
                    if let Some(home) = home.as_deref() {
                        for location in account_locations {
                            let account_home = match account_profiles::AccountHome::for_location_cached(home, &location) {
                                Ok(account_home) => account_home,
                                Err(error) => {
                                    dlog::err("app.usage.accounts", &error);
                                    for provider in account_profiles::PROVIDERS {
                                        accounts.extend(previous_accounts.iter().find(|(place, id, _)| {
                                            id.as_str() == provider && same_limit_location(place, &location)
                                        }).cloned());
                                    }
                                    continue;
                                }
                            };
                            for provider in account_profiles::PROVIDERS {
                                let names = account_home.names(provider).map(|names| AccountNames {
                                    labels: account_home.labels(provider),
                                    names,
                                });
                                match names {
                                    Ok(names) => accounts.push((location.clone(), ProviderId(provider.into()), names)),
                                    Err(error) => {
                                        dlog::err("app.usage.accounts", &error);
                                        accounts.extend(previous_accounts.iter().find(|(place, id, _)| {
                                            id.as_str() == provider && same_limit_location(place, &location)
                                        }).cloned());
                                    }
                                }
                            }
                        }
                    }
                    let prefs = home
                        .as_deref()
                        .map(model_prefs::load_from)
                        .unwrap_or_default();
                    let rates = crate::usage_pricing::rates();
                    let mut inputs = ReportInputs {
                        workspaces,
                        opencode: opencode_usage,
                        remote,
                        prefs,
                        rates,
                        day: usage_history::local_day(now, sys::local_utc_offset(now)),
                        at_ms: now,
                        next_record: None,
                    };
                    if previous_local.as_deref() == Some(&local)
                        && previous_inputs.as_ref().is_some_and(|previous| previous.matches(&inputs))
                    {
                        return (None, accounts, local_cache);
                    }
                    let sources: Vec<_> = local
                        .threads
                        .iter()
                        .chain(&inputs.remote)
                        .map(|source| (source, source.project(&inputs.workspaces)))
                        .collect();
                    let prefs = &inputs.prefs;
                    let rates = inputs.rates.as_deref();
                    let (mut summary, reports, next_record) = usage_history::collect_reports(
                        sources.iter().map(|(source, project)| source.thread(project)),
                        now, sys::local_utc_offset, prefs, rates,
                    );
                    inputs.next_record = next_record;
                    // 設定では、OpenCode のネイティブ履歴から一覧に補われた使用量も集計する。
                    for source in &local.threads {
                        let Some((usage, model)) = inputs.opencode.get(&source.key) else { continue };
                        let extra = usage.saturating_sub(&source.usage.tokens());
                        if extra != TokenUsage::default() {
                            let quote = model.model.as_deref().and_then(|id| {
                                quote_usage(rates, id, &extra, model.service_tier.as_deref(), prefs, None)
                            });
                            summary.add(model.model.as_deref(), &extra, quote);
                        }
                    }
                    let reports = match reports {
                        Ok(reports) => reports.map(Some),
                        Err(at_ms) => {
                            dlog::kv("app.usage.local_time_error", &[("at_ms", &at_ms.to_string())]);
                            [None, None]
                        }
                    };
                    dlog::kv(
                        "app.usage.aggregate",
                        &[
                            ("revision", &revision.to_string()),
                            ("local", &local.threads.len().to_string()),
                            ("log_reads", &reads.to_string()),
                            ("remote", &inputs.remote.len().to_string()),
                            ("skipped", &local.skipped.to_string()),
                            ("priced_table", if rates.is_some() { "yes" } else { "no" }),
                            ("ms", &started.elapsed().as_millis().to_string()),
                        ],
                    );
                    (Some(PageData {
                        reports,
                        summary,
                        local: Arc::new(local),
                        inputs: Some(Arc::new(inputs)),
                    }), accounts, local_cache)
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                let page = &mut root.usage_page;
                let data_changed = data.is_some();
                if page.finish_report(job, data, local_cache, cx.background_executor().now()) {
                    let accounts_changed = page.limit_accounts != accounts;
                    if accounts_changed {
                        page.limit_accounts = accounts;
                    }
                    if data_changed || accounts_changed || page.next_refresh.is_none() || page.data.is_none() {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn today_usage(&self) -> Option<&Totals> {
        self.usage_page.data.as_ref()?.reports[0].as_ref()?.days.last().map(|day| &day.total)
    }

    pub(crate) fn saved_usage_summary(&self) -> Option<&ModelSummary> {
        self.usage_page.data.as_ref().map(|data| &data.summary)
    }

    pub(in crate::root) fn settings_usage_input(&self) -> crate::settings::UsageInput {
        use crate::settings::UsageInput;
        if let Some(summary) = self.saved_usage_summary() {
            UsageInput::Saved(ModelSummary { total: summary.total.clone(), models: summary.models.clone() })
        } else if self.desktop_services {
            UsageInput::Pending
        } else {
            UsageInput::Sessions(self.list.sessions.clone())
        }
    }

    fn refresh_limit_cache(&mut self, home: std::path::PathBuf, cx: &mut Context<Self>) {
        let page = &mut self.usage_page;
        if !page.limit_cache_loaded {
            if page.limit_cache_loading {
                return;
            }
            page.limit_cache_loading = true;
            cx.spawn(async move |root, cx| {
                let limits = cx.background_executor().spawn(async move { LimitCache::load(&home) }).await;
                let _ = root.update(cx, |root, cx| {
                    let page = &mut root.usage_page;
                    page.limits = limits;
                    page.limit_cache_loaded = true;
                    page.limit_cache_loading = false;
                    cx.notify();
                });
            }).detach();
        } else if page.limit_cache_dirty && !page.limit_cache_saving {
            page.limit_cache_dirty = false;
            page.limit_cache_saving = true;
            let limits = page.limits.clone();
            cx.spawn(async move |root, cx| {
                cx.background_executor().spawn(async move {
                    if let Err(error) = limits.save(&home) {
                        dlog::err("app.usage.cache_write", &error);
                    }
                }).await;
                let _ = root.update(cx, |root, cx| {
                    root.usage_page.limit_cache_saving = false;
                    if root.usage_page.limit_cache_dirty {
                        cx.notify();
                    }
                });
            }).detach();
        }
    }

    pub(in crate::root) fn start_limit_refresh(&mut self) {
        if let Some(supervisor) = self.live.supervisor_handle() {
            self.usage_page.limit_events = Some(supervisor.limit_events());
            self.usage_page.limit_providers = supervisor.limit_probe_providers();
        }
    }

    pub(in crate::root) fn refresh_limits(&mut self, active: bool, cx: &mut Context<Self>) {
        let Some(home) = self.term_base.clone().filter(|_| self.desktop_services) else {
            return;
        };
        self.refresh_limit_cache(home, cx);
        if let Some(providers) = self.live.supervisor_handle().map(|supervisor| supervisor.limit_probe_providers())
            .filter(|providers| !providers.is_empty())
        {
            self.usage_page.limit_providers = providers;
        }
        let show_thread_info = self.thread_limits_can_appear();
        let fresh = self.new_thread.open && self.composer_remote().is_none();
        let selected = if fresh {
            show_thread_info.then(|| self.composer_provider()).flatten().map(|provider| (
                if usage_history::is_agy(provider.as_str()) { "agy" } else { provider.as_str() }.to_owned(),
                self.composer_location(),
                self.new_thread.account_profile.clone(),
            ))
        } else {
            (self.remote_selected.is_none() && show_thread_info && !self.new_thread.open)
                .then(|| self.list.selected_session()).flatten()
                .map(|session| (
                    {
                        let provider = runtime_name(&session.agent);
                        if usage_history::is_agy(provider) { "agy" } else { provider }
                    }.to_owned(),
                    self.live.session_location(session),
                    self.thread_account_profile(session).map(str::to_owned),
                ))
        };
        let page = &mut self.usage_page;
        if !page.limit_cache_loaded {
            return;
        }
        sync_limit_probes(&mut page.limit_probes, &self.live.locations, &page.limit_providers, &page.limit_accounts);
        page.limit_cache_dirty |= drop_removed_account_limits(&mut page.limits, &page.limit_accounts);
        let mut cache_changed = false;
        let mut fetching_changed = false;
        for event in page.limit_events.iter().flat_map(|events| events.try_iter()) {
            match event {
                LimitEvent::Observed(limit) => {
                    cache_changed |= page.limits.merge(
                        None, &limit.location, limit.provider.as_str(), limit.account.as_deref(), &limit.state,
                    );
                }
                LimitEvent::TurnCompleted { location, provider, account } => {
                    // Claude の会話は毎ターン get_usage を送る。
                    if provider.as_str() == "claude" || !page.limit_providers.contains(&provider) {
                        continue;
                    }
                    if let Some(probe) = page.limit_probes.iter_mut().find(|probe| probe.matches(&location, &provider, account.as_deref())) {
                        probe.turn_pending = true;
                    } else {
                        let mut probe = LimitProbe::new(location, provider, account);
                        probe.turn_pending = true;
                        page.limit_probes.push(probe);
                    }
                }
            }
        }
        let now = cx.background_executor().now();
        let visible = page.open && !self.settings.open && page.tab == Tab::Limits;
        let interval = if visible { LIMIT_VISIBLE_INTERVAL } else { LIMIT_BACKGROUND_INTERVAL };
        for probe in &mut page.limit_probes {
            let fetching = probe.result.is_some();
            match probe.finish(now) {
                Some(Some(state)) => {
                    cache_changed |= page.limits.merge(
                        None, &probe.location, probe.provider.as_str(), probe.account.as_deref(), &state,
                    );
                }
                Some(None) => {
                    cache_changed |= page.limits.remove_local(&probe.location, probe.provider.as_str(), probe.account.as_deref());
                }
                None => {}
            }
            fetching_changed |= fetching && probe.result.is_none();
            if probe.failed_at.is_some() && !probe.failed(now) {
                probe.failed_at = None;
                fetching_changed = true;
            }
        }
        page.limit_cache_dirty |= cache_changed;
        if active {
            start_stale_limit_probes(
                page.limit_probes.iter_mut().filter(|probe| {
                    visible || probe.turn_pending || selected.as_ref().is_some_and(|(provider, location, account)|
                        probe.provider.as_str() == provider && same_limit_location(&probe.location, location)
                            && probe.account == *account)
                }),
                &page.limits.local,
                now,
                self.sidebar.now_ms,
                interval,
                |location, provider, account| {
                    fetching_changed = true;
                    let (tx, rx) = mpsc::channel();
                    let (location, provider, account) = (location.clone(), provider.clone(), account.map(str::to_owned));
                    std::thread::spawn(move || {
                        let _ = tx.send(probe_limit_at(&location, &provider, account.as_deref()));
                    });
                    rx
                },
            );
        }
        if active && (cache_changed || (visible || show_thread_info) && fetching_changed) {
            cx.notify();
        }
    }

    pub(in crate::root) fn sidebar_footer(
        &self,
        collapsed: bool,
        width: f32,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let navigation = |cx: &mut Context<Self>, command: &'static str, glyph, label: &'static str, active| {
            let button = if collapsed {
                crate::ui::command_icon_button(command, glyph, label, command,
                    crate::ui::ButtonVariant::Ghost, active, true, theme)
            } else {
                crate::ui::compact_button(command, label, crate::ui::ButtonVariant::Ghost,
                    active, true, theme).tooltip(theme::command_tooltip(label.into(), command))
            };
            button.debug_selector(move || command.into()).flex_shrink_0().on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.activate_from_button(command, window, cx);
            }))
        };
        let settings = navigation(cx, "settings.open", crate::ui::Icon::Settings, self.label("設定"), self.settings.open);
        let usage = navigation(cx, "usage.open", crate::ui::Icon::Activity, self.label("使用量"), self.usage_page.open);
        let update = self.sidebar_update(theme, cx).map(IntoElement::into_any_element);
        let inline_update = !collapsed && width >= f32::from(theme::SIDEBAR_FOOTER_INLINE_W);
        let terminal = crate::ui::command_icon_button(
            "sidebar-terminal",
            crate::ui::Icon::Terminal,
            self.label("ターミナル（全画面）"),
            "terminal.fullscreen",
            crate::ui::ButtonVariant::Ghost,
            self.fullscreen_terminal(),
            true,
            theme,
        )
        .debug_selector(|| "sidebar-terminal".into())
        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
            let _ = root.dispatch("terminal.fullscreen");
            root.ensure_focus(cx).focus(window);
            cx.notify();
        }));
        let (inline, above) = if inline_update { (update, None) } else { (None, update) };
        let controls = div()
            .id("sidebar-footer")
            .debug_selector(|| "sidebar-footer".into())
            .flex()
            .flex_shrink_0()
            .w_full()
            .gap_1()
            .px(theme::SP_2)
            .py(theme::SP_2)
            .when(!collapsed, |row| row.h(theme::TOPBAR_H).py_0())
            .items_center()
            .border_t_1()
            .border_color(rgb(theme.line))
            .when(collapsed, |row| row.flex_col())
            .children(inline)
            .child(
                div().flex().items_center().gap_1()
                    .when(collapsed, |controls| controls.flex_col())
                    .when(!collapsed, |controls| controls.flex_1().min_w_0())
                    .child(settings)
                    .child(usage)
                    .when(self.fill.prefs.show_resources && hisyocode_core::desktop::resources::Sampler::SUPPORTED, |controls| {
                        controls.child(self.resource_footer(collapsed, theme, cx))
                    }),
            )
            .child(terminal);
        div().flex().flex_col().flex_shrink_0()
            .when_some(above.filter(|_| !collapsed), |footer, update| footer.child(
                div().flex().px(theme::SP_2).pb(theme::SP_1).child(update)))
            .child(controls)
    }

    pub(in crate::root) fn render_usage(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let page = &self.usage_page;
        let theme = Theme::current();
        let muted = rgb(theme.fg[1]);
        let report = page
            .data
            .as_ref()
            .and_then(|data| data.reports[usize::from(page.long_range)].as_ref());
        let strip = crate::ui::tabs("usage-tabs", theme);
        let tabs = strip.row(
            [
                (Tab::Trend, "推移"),
                (Tab::Breakdown, "内訳"),
                (Tab::Limits, "リミット"),
            ]
            .into_iter()
            .map(|(tab, label)| {
                choice(cx, Some(&strip), "usage-tab", label, page.tab == tab, theme, move |root| {
                    root.usage_page.tab = tab;
                    root.usage_page.scroll.set_offset(gpui::point(px(0.), px(0.)));
                })
            })
            .collect::<Vec<_>>(),
        );
        let segments = crate::ui::segment_control("usage-range", theme);
        let range = segments.row(
            [(false, "7日"), (true, "30日")]
                .into_iter()
                .map(|(long, label)| {
                    choice(cx, Some(&segments), "usage-range", label, page.long_range == long, theme, move |root| {
                        if root.usage_page.long_range != long {
                            root.usage_page.long_range = long;
                            root.usage_page.chart_animation_revision = root.usage_page.chart_animation_revision.wrapping_add(1);
                        }
                    })
                })
                .collect::<Vec<_>>(),
        );
        let body = match (page.tab, report) {
            (Tab::Limits, _) => self.render_limits(theme, cx.background_executor().now()).into_any_element(),
            (_, None) => {
                let status = if page.data.is_some() {
                    Some("日付を変換できません")
                } else if page.busy {
                    Some("読み込み中…")
                } else {
                    None
                };
                div().when_some(status, |pane, status| pane.p_4().text_color(muted).child(status))
                    .into_any_element()
            }
            (Tab::Trend, Some(report)) => {
                trend(report, page.metric, page.hovered, page.chart_animation_revision, theme, cx).into_any_element()
            }
            (Tab::Breakdown, Some(report)) => {
                breakdown(report, page.breakdown, page.hovered, self.fill.prefs.language, theme, cx).into_any_element()
            }
        };
        div()
            .id("usage-page")
            .debug_selector(|| "usage-page".into())
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_6()
                    .h(theme::TOPBAR_H)
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("使用量"))
                    .child(
                        crate::ui::icon_close_button("usage-close", "閉じる · Esc", theme)
                            .debug_selector(|| "usage-close".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                let _ = root.dispatch("usage.close");
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("usage-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&page.scroll)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .mx_auto()
                            .w_full()
                            .max_w(px(1160.))
                            .p(theme::SP_8)
                            .gap_4()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(tabs)
                                    .when(page.tab != Tab::Limits, |row| row.child(range)),
                            )
                            .when(
                                page.tab != Tab::Limits
                                    && page
                                        .data
                                        .as_ref()
                                        .is_some_and(|data| data.local.skipped > 0),
                                |content| {
                                    content.child(
                                        div()
                                            .text_color(rgb(theme.warn))
                                            .child("一部の履歴を読めません"),
                                    )
                                },
                            )
                            .child(body),
                    ),
            )
    }
}

impl UsagePage {
    pub(in crate::root) fn showing_limits(&self) -> bool {
        self.open && self.tab == Tab::Limits
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod limit_tests;
