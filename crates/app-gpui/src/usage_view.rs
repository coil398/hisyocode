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
use hisyocode_core::usage_history::{
    self, day_label, AgyCache, Day, LimitCache, ModelSummary, Project, ThreadUsage, Totals,
    ForkPrefix, StampedUsage, UsageFileStamp, UsageLog, UsageReport, UsageThread,
};
use hisyocode_core::{account_profiles, dlog, event_replay, events, model_prefs, sys, workspaces::Workspaces};

use super::{Focus, RootView};
use crate::live::{location_label, provider_label, LivePanel};
use crate::session_list::{display_title, runtime_name};
use crate::theme::{self, Theme};

#[derive(Default)]
pub(super) struct UsagePage {
    pub open: bool,
    return_focus: Option<Focus>,
    long_range: bool,
    pub(super) tab: Tab,
    metric: Metric,
    breakdown: Breakdown,
    chart_animation_revision: u64,
    hovered: Option<UsageHover>,
    scroll: ScrollHandle,
    data: Option<PageData>,
    pub(super) data_revision: u64,
    pub(super) agy: Arc<Mutex<AgyCache>>,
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
    pub(super) fn with_tab(tab: Tab) -> Self { Self { tab, ..Default::default() } }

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

const LIMIT_VISIBLE_INTERVAL: Duration = Duration::from_secs(60);
const LIMIT_BACKGROUND_INTERVAL: Duration = Duration::from_secs(10 * 60);
const LIMIT_TURN_INTERVAL: Duration = Duration::from_secs(30);
const LIMIT_ERROR_DURATION: Duration = Duration::from_secs(15);

type LimitResult = Result<Option<UsageState>, &'static str>;

#[derive(Clone, PartialEq)]
struct AccountNames {
    labels: BTreeMap<String, String>,
    names: Vec<String>,
}

struct LimitProbe {
    location: Location,
    provider: ProviderId,
    account: Option<String>,
    last_started: Option<Instant>,
    result: Option<mpsc::Receiver<LimitResult>>,
    failed_at: Option<Instant>,
    turn_pending: bool,
}

impl LimitProbe {
    fn new(location: Location, provider: ProviderId, account: Option<String>) -> Self {
        Self { location, provider, account, last_started: None, result: None, failed_at: None, turn_pending: false }
    }

    fn matches(&self, location: &Location, provider: &ProviderId, account: Option<&str>) -> bool {
        self.account.as_deref() == account && self.provider == *provider && same_limit_location(&self.location, location)
    }

    fn start(
        &mut self,
        now: Instant,
        interval: Duration,
        run: impl FnOnce(&Location, &ProviderId, Option<&str>) -> mpsc::Receiver<LimitResult>,
    ) {
        let interval = if self.turn_pending { LIMIT_TURN_INTERVAL } else { interval };
        if self.result.is_some() || self.last_started.is_some_and(|last| now - last < interval) {
            return;
        }
        self.last_started = Some(now);
        self.turn_pending = false;
        self.result = Some(run(&self.location, &self.provider, self.account.as_deref()));
    }

    /// 結果が無い・失敗のときは `None`、未ログインなど値が無いときは `Some(None)`。
    fn finish(&mut self, now: Instant) -> Option<Option<UsageState>> {
        let result = match self.result.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                dlog::err("agent.usage.probe", "result=worker_disconnected");
                Err("worker_disconnected")
            }
        };
        self.result = None;
        match result {
            Ok(state) => {
                self.failed_at = None;
                Some(state)
            }
            Err(_) => {
                self.failed_at = Some(now);
                None
            }
        }
    }

    fn failed(&self, now: Instant) -> bool {
        self.failed_at.is_some_and(|at| now - at < LIMIT_ERROR_DURATION)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Tab {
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
    agy_id: Option<String>,
}

impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.title == other.title && self.provider == other.provider
            && self.tier == other.tier && self.cwd == other.cwd && self.location == other.location
            && self.remote == other.remote && self.account == other.account && self.agy_id == other.agy_id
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
            agy_id: None,
        }
    }

    fn project(&self, workspaces: &hisyocode_core::workspaces::Workspaces) -> Project {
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

pub(super) fn load_thread_usage(home: &Path, id: &str) -> Result<(Session, ThreadUsage, Option<String>), String> {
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
    prefix: ForkPrefix,
    stamped_usage: StampedUsage,
    source: Source,
}

#[derive(Default)]
struct LocalUsageCache {
    home: Option<PathBuf>,
    threads: BTreeMap<String, CachedThreadUsage>,
}

impl LocalUsageCache {
    fn load(&mut self, home: Option<&Path>) -> (LocalUsage, usize) {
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
                    reads += 1;
                    let meta = event_replay::load_meta(home, id);
                    let log = UsageLog::load(&path, meta.as_ref().is_some_and(|meta| meta.title.is_some()))
                        .map_err(|error| error.to_string())?;
                    let prefix = log.prefix.clone();
                    let (mut session, stamped_usage) = log.replay(id, meta.as_ref());
                    let parent = meta.as_ref().and_then(|meta| meta.parent.as_deref())
                        .filter(|parent| *parent != id)
                        .and_then(|parent| events::log_path(home, parent).ok());
                    let agy_id = (usage_history::is_agy(runtime_name(&session.agent)) && session.id.0 != *id)
                        .then(|| session.id.0.clone());
                    session.id.0.clone_from(id);
                    if session.title.is_none() {
                        session.title = hisyocode_core::titles::suggest(&session);
                    }
                    let mut source = Source::from_session(
                        &session, ThreadKey::of(&session), stamped_usage.after_prefix(0),
                        meta.and_then(|meta| meta.account_profile),
                    );
                    source.agy_id = agy_id;
                    self.threads.insert(id.clone(), CachedThreadUsage {
                        stamp: stamp.clone(), parent, parent_stamp: None, prefix, stamped_usage, source,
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
                    prefixes.insert(path, (cached.stamp.clone(), cached.prefix.clone()));
                }
                None => local.skipped += 1,
            }
        }
        for id in &ids {
            let Some(cached) = self.threads.get_mut(id) else { continue };
            let parent = cached.parent.as_ref().and_then(|path| prefixes.get(path));
            let parent_stamp = parent.map(|(stamp, _)| stamp);
            if cached.parent_stamp.as_ref() != parent_stamp {
                let inherited = parent.map_or(0, |(_, prefix)| cached.prefix.inherited_from(prefix));
                cached.source.usage = cached.stamped_usage.after_prefix(inherited);
                cached.parent_stamp = parent_stamp.cloned();
            }
            local.threads.push(cached.source.clone());
        }
        (local, reads)
    }
}

impl RootView {
    pub(super) fn open_usage(&mut self) {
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

    pub(super) fn close_usage(&mut self) {
        self.usage_page.open = false;
        self.usage_page.hovered = None;
        self.focus = self.usage_page.return_focus.take().unwrap_or(Focus::List);
    }

    pub(super) fn refresh_usage_on_render(&mut self, active: bool, cx: &mut Context<Self>) {
        if active || self.usage_page.next_refresh.is_none() {
            self.refresh_usage(cx);
        }
    }

    pub(super) fn refresh_usage(&mut self, cx: &mut Context<Self>) {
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

    fn usage_visible(&self) -> bool {
        if self.fullscreen_terminal() {
            return false;
        }
        if self.settings.open {
            self.desktop_services && self.settings.page() == crate::settings::Page::Data
        } else {
            self.usage_page.open || self.show_thread_info_cost()
        }
    }

    pub(super) fn trim_usage_report(&mut self) -> bool {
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
        let mut local_cache = std::mem::take(&mut page.local_usage_cache);
        let previous_local = page.data.as_ref().map(|data| data.local.clone());
        let previous_inputs = page.data.as_ref().and_then(|data| data.inputs.clone());
        let agy = page.agy.clone();
        let now = self.sidebar.now_ms;
        let workspaces = self.workspaces.clone();
        let opencode_usage: BTreeMap<_, _> = self.list.sessions.iter()
            .filter(|session| session.agent == AgentKind::OpenCode && session.usage != TokenUsage::default())
            .map(|session| (ThreadKey::of(session), (session.usage.clone(), session.model.clone())))
            .collect();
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
                    let (mut local, reads) = local_cache.load(home.as_deref());
                    if let Some(home) = home.as_deref() {
                        for source in &mut local.threads {
                            if let Some(native_id) = source.agy_id.as_deref() {
                                let records = agy.lock().unwrap().read(home, &source.location, native_id);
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
                    for location in account_locations.into_iter().filter(|_| home.is_some()) {
                        let account_home = account_profiles::AccountHome::for_location(home.as_deref().unwrap(), &location);
                        for provider in account_profiles::PROVIDERS {
                            let names = account_home.as_ref().map_err(String::clone).and_then(|accounts| Ok(AccountNames {
                                labels: accounts.labels(provider), names: accounts.names(provider)?,
                            }));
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

    pub(super) fn today_usage(&self) -> Option<&Totals> {
        self.usage_page.data.as_ref()?.reports[0].as_ref()?.days.last().map(|day| &day.total)
    }

    pub(crate) fn saved_usage_summary(&self) -> Option<&ModelSummary> {
        self.usage_page.data.as_ref().map(|data| &data.summary)
    }

    pub(super) fn settings_usage_input(&self) -> crate::settings::UsageInput {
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

    pub(super) fn start_limit_refresh(&mut self) {
        if let Some(supervisor) = self.live.supervisor_handle() {
            self.usage_page.limit_events = Some(supervisor.limit_events());
            self.usage_page.limit_providers = supervisor.limit_probe_providers();
        }
    }

    pub(super) fn refresh_limits(&mut self, active: bool, cx: &mut Context<Self>) {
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

    pub(super) fn sidebar_footer(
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
                    .when(self.fill.prefs.show_resources && hisyocode_core::resources::Sampler::SUPPORTED, |controls| {
                        controls.child(self.resource_footer(collapsed, theme, cx))
                    }),
            )
            .child(terminal);
        div().flex().flex_col().flex_shrink_0()
            .when_some(above.filter(|_| !collapsed), |footer, update| footer.child(
                div().flex().px(theme::SP_2).pb(theme::SP_1).child(update)))
            .child(controls)
    }

    pub(super) fn render_usage(&self, cx: &mut Context<Self>) -> impl IntoElement {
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
    pub(super) fn showing_limits(&self) -> bool {
        self.open && self.tab == Tab::Limits
    }
}

impl UsagePage {
    pub(super) fn thread_limit<'a>(
        &'a self,
        host: Option<&str>,
        live: &'a LivePanel,
        location: &Location,
        provider: &str,
        account: Option<&str>,
    ) -> Option<ThreadLimit<'a>> {
        let provider = if usage_history::is_agy(provider) { "agy" } else { provider };
        let cached = match host {
            Some(host) => self.limits.remotes.get(host).map_or(&[][..], Vec::as_slice),
            None => &self.limits.local,
        };
        let cached = cached.iter().find(|limit| {
            limit.provider.as_str() == provider && limit.account.as_deref() == account
                && same_limit_location(&limit.location, location)
        }).map(|limit| &limit.state);
        // The live aggregate has no location.
        let latest = (location == &Location::Native && native_limits_only(live)).then(|| {
            live.usage.iter().find(|(id, profile, _)| {
                (id.as_str() == provider || provider == "agy" && usage_history::is_agy(id.as_str()))
                    && profile.as_deref() == account
            }).map(|(_, _, state)| state)
        }).flatten();
        let (snapshot, at_ms) = cached.into_iter().chain(latest).filter_map(|state| match state {
            UsageState::Known { snapshot, at_ms } if !snapshot.windows.is_empty() => Some((snapshot, *at_ms)),
            _ => None,
        }).max_by_key(|(_, at_ms)| *at_ms)?;
        let fetching = host.is_none() && self.limit_probes.iter().any(|probe| {
            probe.result.is_some() && probe.provider.as_str() == provider && probe.account.as_deref() == account
                && same_limit_location(&probe.location, location)
        });
        Some(ThreadLimit { snapshot, at_ms, fetching })
    }

    fn merge_history_limits(&mut self, sources: &[Source]) {
        for source in sources {
            // 取得と会話中のイベントで届く provider は、記録の古い枠で消した値を戻さない。
            let provider = if usage_history::is_agy(&source.provider) { "agy" } else { source.provider.as_str() };
            if source.remote.is_none() && self.limit_providers.iter().any(|id| id.as_str() == provider) {
                continue;
            }
            if let Some(state) = source.usage.limits.as_ref() {
                self.limit_cache_dirty |= self.limits.merge(
                    source.remote.as_deref(), &source.location, &source.provider, source.account.as_deref(), state,
                );
            }
        }
    }
}

fn choice(
    cx: &mut Context<RootView>,
    strip: Option<&crate::ui::TabStrip>,
    group: &'static str,
    label: &'static str,
    selected: bool,
    theme: Theme,
    change: impl Fn(&mut RootView) + 'static,
) -> gpui::Stateful<Div> {
    let id = SharedString::from(format!("{group}:{label}"));
    strip.map_or_else(
        || crate::ui::compact_button(id.clone(), label, crate::ui::ButtonVariant::Ghost, selected, true, theme),
        |strip| strip.item(id.clone(), label, selected, true),
    )
        .debug_selector(move || id.to_string())
        .flex_shrink_0()
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            root.usage_page.hovered = None;
            let page = &root.usage_page;
            let (previous_tab, range, metric, breakdown) = (page.tab, page.long_range, page.metric, page.breakdown);
            change(root);
            if previous_tab != root.usage_page.tab {
                root.fill.prefs.usage_tab = match root.usage_page.tab {
                    Tab::Trend => hisyocode_core::ui_prefs::UsageTab::Trend,
                    Tab::Breakdown => hisyocode_core::ui_prefs::UsageTab::Breakdown,
                    Tab::Limits => hisyocode_core::ui_prefs::UsageTab::Limits,
                };
                root.last_error = root.save_ui_preferences().err();
            }
            let page = &mut root.usage_page;
            if (previous_tab, range, metric, breakdown) != (page.tab, page.long_range, page.metric, page.breakdown) {
                page.next_refresh = None;
                root.refresh_usage(cx);
            }
            if root.usage_page.tab == Tab::Limits {
                root.refresh_limits(window.is_window_active() || !root.desktop_services, cx);
            }
            cx.notify();
        }))
}

fn card(theme: Theme) -> Div {
    div()
        .rounded(theme::R_MD)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
}

pub(super) fn amount(totals: &Totals, exact: bool) -> String {
    let Some(cost) = totals.cost else { return "—".into() };
    let approximate = totals.estimated || totals.unpriced;
    if exact {
        let precision = format!("{cost:.10}");
        format!("{}${}", if approximate { "約 " } else { "" }, precision.trim_end_matches('0').trim_end_matches('.'))
    } else {
        format!("{}{}", if approximate { "約 " } else { "" }, format_usage_usd(cost))
    }
}

fn cost_note(totals: &Totals) -> Option<String> {
    totals.tier_note().or(totals.estimated.then_some("概算")).map(Into::into)
}

fn exact_cost(totals: &Totals) -> String {
    amount(totals, true)
}

fn exact(totals: &Totals, show_cost: bool) -> String {
    let mut text = format!(
        "入力 {} · キャッシュ {}（読み込み {} / 書き込み {}） · 出力 {}",
        format_exact_tokens(totals.tokens.input),
        format_exact_tokens(totals.cached()),
        format_exact_tokens(totals.tokens.cached_input),
        format_exact_tokens(totals.tokens.cache_write),
        format_exact_tokens(totals.tokens.output),
    );
    if show_cost {
        text.push_str(&format!("\nコスト {}", exact_cost(totals)));
    }
    text
}

impl Metric {
    fn value(self, totals: &Totals) -> f64 {
        match self {
            Self::Total => totals.token_count() as f64,
            Self::Input => totals.tokens.input as f64,
            Self::Cached => totals.cached() as f64,
            Self::Output => totals.tokens.output as f64,
            Self::Cost => totals.cost.unwrap_or_default().max(0.),
        }
    }

    fn axis(self, value: f64, peak: f64) -> String {
        if self == Self::Cost {
            let digits = if peak > 0. && peak < 0.04 { 4 } else { 2 };
            format!("${value:.digits$}")
        } else {
            format_usage_tokens(value.round() as u64)
        }
    }
}

fn track_hover(
    cx: &Context<RootView>,
    target: UsageHover,
) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
    let root = cx.entity().downgrade();
    move |&hovered, _, cx| {
        let _ = root.update(cx, |root, cx| {
            let current = &mut root.usage_page.hovered;
            if hovered {
                *current = Some(target);
                cx.notify();
            } else if *current == Some(target) {
                *current = None;
                cx.notify();
            }
        });
    }
}

const HOVER_TIP_GAP: Pixels = px(6.);

fn hover_tip_origin(
    anchor: Bounds<Pixels>,
    area: Bounds<Pixels>,
    panel: Size<Pixels>,
    beside: bool,
    mouse: Point<Pixels>,
) -> Point<Pixels> {
    let gap = HOVER_TIP_GAP;
    let (x, y) = if beside {
        let right = anchor.right() + gap;
        let x = if right + panel.width <= area.right() {
            right
        } else {
            anchor.left() - gap - panel.width
        };
        (x, anchor.top())
    } else {
        let below = anchor.bottom() + gap;
        let y = if below + panel.height <= area.bottom() {
            below
        } else {
            anchor.top() - gap - panel.height
        };
        (mouse.x, y)
    };
    point(
        x.min(area.right() - panel.width).max(area.left()),
        y.min(area.bottom() - panel.height).max(area.top()),
    )
}

fn defer_hover_tip<T: IntoElement>(
    content: impl Fn(Pixels) -> T,
    anchor: Bounds<Pixels>,
    plot: Option<Bounds<Pixels>>,
    window: &mut Window,
    cx: &mut App,
) {
    let mouse = window.mouse_position();
    let visible = window.content_mask().bounds;
    if !theme::hover_tooltips_visible(cx) || !anchor.intersect(&visible).contains(&mouse) {
        return;
    }
    let mut area = plot.map_or(visible, |plot| plot.intersect(&visible));
    if area.is_empty() {
        return;
    }
    let max_width = if plot.is_some() {
        window.viewport_size().width
    } else {
        area.size.width.min(px(360.))
    };
    let width = if plot.is_some() {
        AvailableSpace::MaxContent
    } else {
        AvailableSpace::Definite(max_width)
    };
    let space = size(width, AvailableSpace::MaxContent);
    let line_height = theme::text_units(16.).to_pixels(window.rem_size());
    let build_panel = |scale| {
        let row_height = line_height * scale;
        theme::tooltip_panel()
            .max_w(max_width)
            .text_size(theme::TEXT_XS * scale)
            .line_height(row_height)
            .debug_selector(|| "usage-hover-tip".into())
            .child(content(row_height))
    };
    let mut panel = build_panel(1.).into_any_element();
    let mut measured = panel.layout_as_root(space, window, cx);
    if measured.height > area.size.height {
        // Dense days can contain several providers. Fit all values into the visible plot.
        let padding = 2. * theme::SP_1_5 + px(2.);
        let scale = (area.size.height - padding).max(px(1.)) / (measured.height - padding);
        panel = build_panel(scale)
            .max_h(area.size.height)
            .overflow_hidden()
            .into_any_element();
        measured = panel.layout_as_root(space, window, cx);
    }
    let side_space = (area.right() - anchor.right()).max(anchor.left() - area.left());
    if plot.is_some() && measured.width + HOVER_TIP_GAP > side_space {
        area.origin.x = px(0.);
        area.size.width = max_width;
    }
    let origin = hover_tip_origin(anchor, area, measured, plot.is_some(), mouse);
    window.defer_draw(panel, origin, crate::theme::Z_INLINE);
}

fn trend(
    report: &UsageReport,
    metric: Metric,
    hovered: Option<UsageHover>,
    animation_revision: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Div {
    let total = &report.total;
    let stats = [
        (
            "入力",
            format_usage_tokens(total.tokens.input),
            format_exact_tokens(total.tokens.input),
        ),
        (
            "キャッシュ",
            format_usage_tokens(total.cached()),
            format!(
                "読み込み {} / 書き込み {}",
                format_exact_tokens(total.tokens.cached_input), format_exact_tokens(total.tokens.cache_write)
            ),
        ),
        (
            "出力",
            format_usage_tokens(total.tokens.output),
            format_exact_tokens(total.tokens.output),
        ),
        ("コスト", amount(total, false), exact_cost(total)),
    ];
    let mut cards = div().flex().gap_2();
    for (index, (label, value, tip)) in stats.into_iter().enumerate() {
        let target = UsageHover::Stat(label);
        if hovered == Some(target) {
            let tip: SharedString = tip.into();
            cards = cards.on_children_prepainted(move |bounds, window, cx| {
                defer_hover_tip(|_| tip.clone(), bounds[index], None, window, cx);
            });
        }
        cards = cards.child(
            card(theme)
                .id(("usage-stat", index))
                .flex_1()
                .min_w_0()
                .p_3()
                .on_hover(track_hover(cx, target))
                .child(
                    div()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(label),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_baseline()
                        .gap_1()
                        .child(
                            theme::single_line(value)
                                .text_size(theme::TEXT_LG)
                                .font_family(theme::font_mono())
                                .text_right()
                                .font_weight(FontWeight::SEMIBOLD),
                        )
                        .when_some(
                            (label == "コスト").then(|| cost_note(total)).flatten(),
                            |line, note| {
                                line.child(
                                    div()
                                        .text_size(theme::TEXT_MICRO)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(note),
                                )
                            },
                        )
                ),
        );
    }
    let segments = crate::ui::segment_control("usage-metric", theme);
    let controls: Vec<_> = [
        (Metric::Total, "合計"),
        (Metric::Input, "入力"),
        (Metric::Cached, "キャッシュ"),
        (Metric::Output, "出力"),
        (Metric::Cost, "コスト"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (item, label))| {
        segments.item(("usage-metric", index as u64), label, metric == item, true)
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.usage_page.hovered = None;
                if root.usage_page.metric != item {
                    root.usage_page.metric = item;
                    root.usage_page.chart_animation_revision = root.usage_page.chart_animation_revision.wrapping_add(1);
                }
                cx.notify();
            }))
    })
    .collect();
    div().flex().flex_col().gap_4().child(cards).child(
        card(theme)
            .flex()
            .flex_col()
            .gap_4()
            .p_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("日別の使用量"),
                    )
                    .child(segments.row(controls)),
            )
            .child(chart(report, metric, hovered, animation_revision, theme, cx))
            .child(
                div()
                    .flex()
                    .gap_3()
                    .flex_wrap()
                    .text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .children(report.providers.keys().map(|provider| {
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(crate::ui::provider_logo(provider, px(14.)))
                            .child(provider_label(provider).to_owned())
                    })),
            ),
    )
}

fn chart(
    report: &UsageReport,
    metric: Metric,
    hovered: Option<UsageHover>,
    animation_revision: u64,
    theme: Theme,
    cx: &Context<RootView>,
) -> Div {
    let height = 205.;
    let peak = report
        .days
        .iter()
        .map(|day| {
            day.providers
                .values()
                .map(|totals| metric.value(totals))
                .sum::<f64>()
        })
        .fold(0., f64::max);
    let axis = nice_tick(peak / 4.) * 4.;
    let grid = div().absolute().inset_0().children((0..=4).map(|step| {
        div()
            .absolute()
            .top(relative(step as f32 / 4.))
            .w_full()
            .h(px(1.))
            .bg(rgb(theme.line))
    }));
    let axis_labels = div()
        .relative()
        .h(px(height))
        .w(px(51.))
        .flex_shrink_0()
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .children((0..=4).map(|step| {
            div()
                .absolute()
                .top(px(height * step as f32 / 4. - 7.))
                .right_2()
                .child(metric.axis(axis * f64::from(4 - step) / 4., axis))
        }));
    let count = report.days.len();
    let dates = div()
        .flex()
        .h(px(18.))
        .pt_1()
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .children(report.days.iter().enumerate().map(|(i, day)| {
            div().relative().flex_1().min_w_0().when(
                i == 0
                    || i == count - 1
                    || (i % (if count > 7 { 7 } else { 2 }) == 0 && i + 2 < count),
                |label| {
                    label.child(
                        div()
                            .absolute()
                            .whitespace_nowrap()
                            .when(i == count - 1, |label| label.right_0())
                            .child(day_label(day.index)),
                    )
                },
            )
        }));
    let animate = !theme::reduce_motion(cx);
    let mut plot = div()
        .debug_selector(|| "usage-chart-plot".into())
        .relative()
        .flex()
        .h(px(height))
        .child(grid);
    for (index, day) in report.days.iter().enumerate() {
        let target = UsageHover::Day(day.index);
        if hovered == Some(target) && !day.providers.is_empty() {
            let day = Day {
                index: day.index,
                total: day.total.clone(),
                providers: day.providers.clone(),
            };
            plot = plot.on_children_prepainted(move |bounds, window, cx| {
                defer_hover_tip(
                    |row_height| day_tip(&day, row_height, theme),
                    bounds[index + 1],
                    Some(bounds[0]),
                    window,
                    cx,
                );
            });
        }
        plot = plot.child(day_bar(day, metric, axis, animation_revision, animate, theme).on_hover(track_hover(cx, target)));
    }
    div().flex().gap_1().child(axis_labels).child(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(plot)
            .child(dates),
    )
}

fn nice_tick(value: f64) -> f64 {
    if !value.is_finite() || value <= 0. { return 1. }
    let magnitude = 10_f64.powf(value.log10().floor());
    let fraction = value / magnitude;
    magnitude * if fraction <= 1. { 1. } else if fraction <= 2. { 2. } else if fraction <= 5. { 5. } else { 10. }
}

fn day_tip(day: &Day, row_height: Pixels, theme: Theme) -> Div {
    // Day indices count from the local date 1970-01-01, a Thursday.
    let weekdays = ["木", "金", "土", "日", "月", "火", "水"];
    let date = format!(
        "{} ({})",
        day_label(day.index),
        weekdays[day.index.rem_euclid(7) as usize],
    );
    let header = div().font_weight(FontWeight::SEMIBOLD).child(date);
    let tip = div().flex().flex_col().gap(row_height / 4.).child(header);

    let show_cost = day.total.cost.is_some() || day.providers.keys().any(|provider| !usage_history::is_agy(provider));
    let rows: Vec<_> = day
        .providers
        .iter()
        .map(|(provider, totals)| (Some(provider.as_str()), totals))
        .chain((day.providers.len() > 1).then_some((None, &day.total)))
        .collect();
    let providers = div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(div().h(row_height))
        .children(rows.iter().map(|(provider, _)| {
            let name = div().h(row_height).flex().items_center().gap_1().min_w_0();
            match provider {
                Some(provider) => name
                    .debug_selector(|| format!("usage-tip-provider-{provider}"))
                    .children(crate::ui::provider_logo(provider, row_height * 0.75))
                    .child(theme::single_line(provider_label(provider).to_owned())),
                None => name
                    .debug_selector(|| "usage-tip-total".into())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("合計"),
            }
        }));
    type TokenCount = fn(&Totals) -> u64;
    let token_columns: [(&str, TokenCount); 4] = [
        ("入力", |totals| totals.tokens.input),
        ("キャッシュ読込", |totals| totals.tokens.cached_input),
        ("キャッシュ書込", |totals| totals.tokens.cache_write),
        ("出力", |totals| totals.tokens.output),
    ];
    let table = div()
        .flex()
        .gap_2()
        .child(providers)
        .children(
            token_columns
                .into_iter()
                .filter(|(_, value)| value(&day.total) != 0)
                .map(|(label, value)| {
                    day_tip_column(
                        day.index,
                        label,
                        &rows,
                        |_, totals| format_usage_tokens(value(totals)),
                        theme,
                    )
                }),
        )
        .when(
            show_cost && (day.total.unpriced || day.total.cost.is_some_and(|cost| cost != 0.)),
            |table| {
                table.child(day_tip_column(
                    day.index,
                    "費用",
                    &rows,
                    |provider, totals| {
                        if totals.cost.is_some() || !provider.is_some_and(usage_history::is_agy) {
                            let value = amount(totals, false);
                            totals.tier_note().map_or(value.clone(), |note| format!("{value}（{note}）"))
                        } else {
                            String::new()
                        }
                    },
                    theme,
                ))
            },
        );
    tip.child(table)
}

fn day_tip_column(
    day: i64,
    label: &str,
    rows: &[(Option<&str>, &Totals)],
    value: impl Fn(Option<&str>, &Totals) -> String,
    theme: Theme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .whitespace_nowrap()
        .text_right()
        .child(
            div()
                .debug_selector(|| format!("usage-tip-column-{day}-{label}"))
                .text_color(rgb(theme.fg[1]))
                .child(label.to_owned()),
        )
        .children(rows.iter().map(|(provider, totals)| {
            div().font_family(theme::font_mono())
                .when(provider.is_none(), |cell| cell.font_weight(FontWeight::SEMIBOLD))
                .child(value(*provider, totals))
        }))
}

fn day_bar(day: &Day, metric: Metric, axis: f64, animation_revision: u64, animate: bool, theme: Theme) -> gpui::Stateful<Div> {
    div()
        .id(("usage-day", day.index as u64))
        .debug_selector(|| format!("usage-day-{}", day.index))
        .relative()
        .h_full()
        .flex_1()
        .min_w_0()
        .px(theme::SP_HALF)
        .flex()
        .flex_col()
        .items_center()
        .justify_end()
        .hover(|column| column.bg(rgb(theme.bg[2])))
        .children(day.providers.iter().filter_map(|(provider, totals)| {
            let value = metric.value(totals);
            (axis > 0. && value > 0.).then(|| {
                let bar = div()
                    .id(SharedString::from(format!("usage-bar:{}:{provider}:{animation_revision}:{}", day.index, metric as u8)))
                    .w_full()
                    .max_w(theme::SP_6)
                    .flex_shrink_0()
                    .bg(rgb(theme.fg[1]));
                let bar: gpui::AnyElement = if animate {
                    bar.with_animation(
                        SharedString::from(format!("usage-bar-height:{}:{provider}:{animation_revision}:{}", day.index, metric as u8)),
                        gpui::Animation::new(theme::MOTION_BASE).with_easing(theme::ease_out),
                        move |bar, progress| bar.h(relative((value / axis) as f32 * progress)),
                    ).into_any_element()
                } else {
                    bar.h(relative((value / axis) as f32)).into_any_element()
                };
                bar
            })
        }))
        .when(metric == Metric::Cost && day.total.unpriced, |column| {
            column.child(
                div()
                    .w_full()
                    .h(px(2.))
                    .bg(rgb(theme.fg[1]))
                    .flex_shrink_0(),
            )
        })
}

struct Row<'a> {
    name: &'a str,
    detail: Option<&'a str>,
    provider: Option<&'a str>,
    thread: Option<&'a ThreadKey>,
    totals: &'a Totals,
}

fn breakdown(
    report: &UsageReport,
    group: Breakdown,
    hovered: Option<UsageHover>,
    lang: hisyocode_core::ui_prefs::UiLanguage,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Div {
    let mut rows: Vec<_> = match group {
        Breakdown::Provider => report
            .providers
            .iter()
            .map(|(id, totals)| Row {
                name: provider_label(id),
                detail: None,
                provider: Some(id),
                thread: None,
                totals,
            })
            .collect(),
        Breakdown::Model => report
            .models
            .iter()
            .map(|((id, model), totals)| Row {
                name: if model == hisyocode_core::usage_history::UNKNOWN_MODEL { "その他" } else { model },
                detail: Some(provider_label(id)),
                provider: Some(id),
                thread: None,
                totals,
            })
            .collect(),
        Breakdown::Project => report
            .projects
            .iter()
            .map(|(project, totals)| Row {
                name: &project.name,
                detail: project.detail.as_deref(),
                provider: None,
                thread: None,
                totals,
            })
            .collect(),
        Breakdown::Thread => report
            .threads
            .iter()
            .map(|(key, (title, totals))| Row {
                name: title,
                detail: None,
                provider: None,
                thread: Some(key),
                totals,
            })
            .collect(),
    };
    rows.sort_by(|a, b| {
        b.totals
            .cost
            .partial_cmp(&a.totals.cost)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.totals.token_count().cmp(&a.totals.token_count()))
            .then_with(|| a.name.cmp(b.name))
    });
    if group == Breakdown::Thread {
        rows.retain(|row| row.totals.cost.is_some());
        rows.truncate(10);
    }
    let segments = crate::ui::segment_control("usage-breakdown", theme);
    let controls: Vec<_> = [
        (Breakdown::Provider, "プロバイダー"),
        (Breakdown::Model, "モデル"),
        (Breakdown::Project, "ワークスペース"),
        (Breakdown::Thread, "スレッド"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (item, label))| {
        segments.item(("usage-breakdown", index as u64), label, group == item, true)
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.usage_page.breakdown = item;
                cx.notify();
            }))
    })
    .collect();
    let title = match group {
        Breakdown::Provider => "プロバイダー",
        Breakdown::Model => "モデル",
        Breakdown::Project => "ワークスペース・フォルダ",
        Breakdown::Thread => "コスト上位 10 スレッド",
    };
    let header = table_row()
        .text_color(rgb(theme.fg[1]))
        .child(theme::single_line(hisyocode_core::i18n::ui_label(lang, title)).flex_1().min_w_0())
        .child(cell("入力", 58.))
        .child(cell("キャッシュ", 66.))
        .child(cell("出力", 58.))
        .child(cell("コスト", 116.));
    let mut table = card(theme).flex().flex_col().child(header);
    for (index, row) in rows.into_iter().enumerate() {
        let totals = row.totals;
        let show_cost = totals.cost.is_some() || !row.provider.is_some_and(usage_history::is_agy);
        let target = UsageHover::Row(index);
        if hovered == Some(target) {
            let tip: SharedString = match row.detail {
                Some(detail) => format!("{}\n{detail}\n{}", row.name, exact(totals, show_cost)),
                None => format!("{}\n{}", row.name, exact(totals, show_cost)),
            }
            .into();
            table = table.on_children_prepainted(move |bounds, window, cx| {
                defer_hover_tip(|_| tip.clone(), bounds[index + 1], None, window, cx);
            });
        }
        let mut line = table_row()
            .id(("usage-breakdown-row", index))
            .border_t_1()
            .border_color(rgb(theme.line))
            .on_hover(track_hover(cx, target))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().flex().items_center().gap_1().min_w_0()
                        .children(row.provider.filter(|_| group == Breakdown::Provider)
                            .and_then(|id| crate::ui::provider_logo(id, px(14.))))
                        .child(theme::single_line(row.name.to_owned())))
                    .when_some(row.detail, |name, detail| {
                        name.child(
                            div().flex().items_center().gap_1().min_w_0()
                                .text_size(theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[1]))
                                .children(row.provider.and_then(|id| crate::ui::provider_logo(id, px(12.))))
                                .child(theme::single_line(detail.to_owned())),
                        )
                    }),
            )
            .child(cell(format_usage_tokens(totals.tokens.input), 58.))
            .child(cell(format_usage_tokens(totals.cached()), 66.))
            .child(cell(format_usage_tokens(totals.tokens.output), 58.))
            .child(
                div()
                    .w(relative(116. / 430.))
                    .max_w(px(116.))
                    .flex_shrink_0()
                    .text_right()
                    .font_family(theme::font_mono())
                    .child(
                        div()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(if show_cost { amount(totals, false) } else { String::new() }),
                    )
                    .text_size(theme::TEXT_XS),
            );
        if let Some(key) = row.thread.cloned() {
            line = line
                .cursor_pointer()
                .hover(|row| row.bg(rgb(theme.bg[2])))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.select_key(&key);
                    cx.notify();
                }));
        }
        table = table.child(line);
    }
    div()
        .flex()
        .flex_col()
        .gap_4()
        .child(segments.row(controls))
        .child(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::TokenUsage;

    #[test]
    fn unpriced_cost_uses_a_dash_and_estimates_say_about() {
        let missing = Totals { unpriced: true, ..Totals::default() };
        assert_eq!(amount(&missing, false), "—");

        let estimated = Totals { cost: Some(0.12), estimated: true, ..Totals::default() };
        assert_eq!(amount(&estimated, false), "約 $0.12");
    }

    #[test]
    fn chart_axis_uses_round_tick_sizes() {
        assert_eq!(nice_tick(85.), 100.);
        assert_eq!(nice_tick(11.), 20.);
        assert_eq!(nice_tick(0.), 1.);
    }

    #[test]
    fn usage_cost_note_shows_thread_tier() {
        let mut totals = Totals { cost: Some(2.5), estimated: true, ..Totals::default() };
        assert_eq!(cost_note(&totals).as_deref(), Some("概算"));
        totals.thread_tier_estimated = true;
        assert_eq!(cost_note(&totals).as_deref(), Some("スレッド区分で概算"));
    }

    #[gpui::test]
    fn chart_hover_shows_provider_rows_and_flips_at_the_right_edge(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let claude = Totals {
                tokens: TokenUsage {
                    input: 102,
                    cached_input: 7_595_788,
                    cache_write: 147_633,
                    output: 23_141,
                    ..TokenUsage::default()
                },
                cost: Some(2.7205506),
                estimated: true,
                ..Totals::default()
            };
            let codex = Totals {
                tokens: TokenUsage {
                    input: 800,
                    output: 96,
                    ..TokenUsage::default()
                },
                unpriced: true,
                ..Totals::default()
            };
            let mut days: Vec<_> = (20_000..20_007)
                .map(|index| Day { index, ..Day::default() })
                .collect();
            days[0].total = claude.clone();
            days[0].providers.insert("claude".into(), claude);
            days[6].total = Totals {
                tokens: TokenUsage {
                    input: 1_600,
                    output: 192,
                    ..TokenUsage::default()
                },
                ..codex.clone()
            };
            days[6].providers =
                BTreeMap::from([("claude".into(), codex.clone()), ("codex".into(), codex)]);
            let mut root = RootView::new();
            root.usage_page.open = true;
            root.usage_page.busy = true;
            root.usage_page.data = Some(PageData {
                reports: [
                    Some(UsageReport {
                        days,
                        ..UsageReport::default()
                    }),
                    None,
                ],
                summary: ModelSummary::default(),
                local: Arc::default(),
                inputs: None,
            });
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        draw(cx);
        let plot = cx.debug_bounds("usage-chart-plot").unwrap();
        let first = cx.debug_bounds("usage-day-20000").unwrap();
        let last = cx.debug_bounds("usage-day-20006").unwrap();
        let move_to = |cx: &mut gpui::VisualTestContext, position| {
            cx.simulate_mouse_move(position, None, gpui::Modifiers::default());
            draw(cx);
        };
        let hovered = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |root, _| root.usage_page.hovered)
        };
        assert_eq!(hovered(cx), None);

        move_to(cx, first.center());
        assert_eq!(hovered(cx), Some(UsageHover::Day(20_000)));
        let tip = cx.debug_bounds("usage-hover-tip").unwrap();
        assert!(
            tip.left() > first.right(),
            "first={first:?}, tip={tip:?}, plot={plot:?}"
        );
        assert!(cx.debug_bounds("usage-tip-provider-claude").is_some());
        assert!(cx.debug_bounds("usage-tip-provider-codex").is_none());
        assert!(cx.debug_bounds("usage-tip-total").is_none());
        for selector in [
            "usage-tip-column-20000-入力",
            "usage-tip-column-20000-キャッシュ読込",
            "usage-tip-column-20000-キャッシュ書込",
            "usage-tip-column-20000-出力",
            "usage-tip-column-20000-費用",
        ] {
            let column = cx.debug_bounds(selector).unwrap();
            assert!(column.left() >= tip.left() && column.right() <= tip.right());
        }

        move_to(cx, last.center());
        assert_eq!(hovered(cx), Some(UsageHover::Day(20_006)));
        let tip = cx.debug_bounds("usage-hover-tip").unwrap();
        assert!(tip.right() < last.left());
        assert!(tip.left() >= plot.left() && tip.right() <= plot.right());
        assert!(tip.top() >= plot.top() && tip.bottom() <= plot.bottom());
        let claude = cx.debug_bounds("usage-tip-provider-claude").unwrap();
        let codex = cx.debug_bounds("usage-tip-provider-codex").unwrap();
        let total = cx.debug_bounds("usage-tip-total").unwrap();
        assert!(claude.bottom() <= codex.top() && codex.bottom() <= total.top());
        assert!(cx.debug_bounds("usage-tip-column-20006-キャッシュ読込").is_none());
        assert!(cx.debug_bounds("usage-tip-column-20006-キャッシュ書込").is_none());
        assert!(cx.debug_bounds("usage-tip-column-20006-費用").is_some());

        move_to(cx, point(last.center().x, plot.bottom() + px(4.)));
        assert_eq!(hovered(cx), None);

        cx.simulate_resize(size(px(720.), px(480.)));
        draw(cx);
        let first = cx.debug_bounds("usage-day-20000").unwrap();
        move_to(cx, point(first.center().x, first.top() + px(4.)));
        assert_eq!(hovered(cx), Some(UsageHover::Day(20_000)));
        let tip = cx.debug_bounds("usage-hover-tip").unwrap();
        assert!(tip.left() >= px(0.) && tip.right() <= px(720.));
        assert!(tip.top() >= px(0.) && tip.bottom() <= px(480.));
        assert!(cx.debug_bounds("usage-tip-column-20000-費用").unwrap().right() <= tip.right());
    }
}

fn table_row() -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .text_size(theme::TEXT_XS)
}

fn cell(text: impl Into<gpui::SharedString>, width: f32) -> Div {
    div()
        .whitespace_nowrap()
        .overflow_hidden()
        .child(text.into())
        .w(relative(width / 430.))
        .max_w(px(width))
        .flex_shrink_0()
        .text_right()
}

impl RootView {
    fn render_limits(&self, theme: Theme, now: Instant) -> impl IntoElement {
        let page = &self.usage_page;
        let hosts = std::iter::once((None, page.limits.local.as_slice())).chain(
            self.remotes.iter().filter_map(|remote| {
                let limits = page.limits.remotes.get(&remote.remote.id)?;
                Some((Some(remote.remote.name.as_str()), limits.as_slice()))
            }),
        );
        let mut cards = Vec::new();
        for (host, limits) in hosts {
            let mut sorted: Vec<_> = limits.iter().collect();
            sorted.sort_by_key(|limit| {
                let distro = match &limit.location {
                    Location::Native => None,
                    Location::Wsl { distro } => Some(distro.to_ascii_lowercase()),
                };
                (distro, limit.provider.as_str(), limit.account.as_deref())
            });

            for limit in sorted {
                let place = limit_place(host, &limit.location);
                let probe = host.is_none().then(|| {
                    page.limit_probes.iter().find(|probe| probe.matches(&limit.location, &limit.provider, limit.account.as_deref()))
                }).flatten();
                let accounts = host.is_none().then(|| page.limit_accounts.iter().find(|(location, provider, _)| {
                    *provider == limit.provider && same_limit_location(location, &limit.location)
                })).flatten().map(|(_, _, names)| names);
                let multiple = accounts.is_some_and(|names| !names.names.is_empty()) || limits.iter().any(|other| {
                    other.provider == limit.provider && other.account != limit.account
                        && same_limit_location(&other.location, &limit.location)
                });
                let provider = limit.provider.as_str();
                let mut heading = provider_label(provider).to_owned();
                if multiple || limit.account.is_some() {
                    let empty = BTreeMap::new();
                    let labels = accounts.map_or(&empty, |names| &names.labels);
                    let account = account_profiles::display_name(labels, limit.account.as_deref());
                    heading.push_str(&format!(" · {account}"));
                }
                if let Some(card) = limit_card(place, heading, limit, self.sidebar.now_ms, probe, now, theme) {
                    let selector = match limit.account.as_deref() {
                        Some(account) => format!("usage-limit-card:{provider}:{account}"),
                        None => format!("usage-limit-card:{provider}"),
                    };
                    cards.push(card.id(("usage-limit-card", cards.len())).debug_selector(move || selector.clone()));
                }
            }
        }
        div().id("usage-limits").debug_selector(|| "usage-limits".into())
            .flex().flex_wrap().gap_2().items_start()
            .children(cards)
    }
}

fn limit_place(host: Option<&str>, location: &Location) -> String {
    match (host, location) {
        (Some(host), Location::Native) => host.to_owned(),
        (Some(host), location) => format!("{host} · {}", location_label(location)),
        (None, location) => location_label(location),
    }
}

fn remote_limit_probes(live: &LivePanel) -> Vec<LocatedLimit> {
    let native_only = native_limits_only(live);
    let mut limits: Vec<_> = live.providers.iter().filter_map(|provider| {
        let location = match &provider.availability {
            Availability::Ready { version } => version.strip_prefix("wsl:")
                .map_or(Location::Native, |distro| Location::Wsl { distro: distro.to_owned() }),
            Availability::Broken { .. } => Location::Native,
            Availability::Missing => return None,
        };
        Some(LocatedLimit { location, provider: provider.id.clone(), account: None, state: UsageState::Unknown })
    }).collect();
    // The remote aggregate has no location; only use it when its origin is unambiguous.
    if native_only {
        for (provider, account, state) in &live.usage {
            let Some(default) = limits.iter_mut().find(|limit| {
                limit.account.is_none() && limit.location == Location::Native && limit.provider == *provider
            }) else { continue };
            if account.is_none() {
                default.state = state.clone();
            } else {
                limits.push(LocatedLimit {
                    location: Location::Native, provider: provider.clone(), account: account.clone(), state: state.clone(),
                });
            }
        }
    }
    limits
}

fn native_limits_only(live: &LivePanel) -> bool {
    live.locations.iter().all(|place| *place == Location::Native)
        && live.threads.iter().all(|thread| thread.location == Location::Native)
}

/// 場所・provider ごとに、既定と追加アカウントの probe をそろえ、一覧から消えたアカウントの probe を捨てる。
fn sync_limit_probes(
    probes: &mut Vec<LimitProbe>,
    locations: &[Location],
    providers: &[ProviderId],
    accounts: &[(Location, ProviderId, AccountNames)],
) {
    for location in locations {
        for provider in providers {
            let names = accounts.iter()
                .find(|(place, id, _)| id == provider && same_limit_location(place, location))
                .map_or(&[][..], |(_, _, names)| names.names.as_slice());
            for account in std::iter::once(None).chain(names.iter().map(|name| Some(name.as_str()))) {
                if !probes.iter().any(|probe| probe.matches(location, provider, account)) {
                    probes.push(LimitProbe::new(location.clone(), provider.clone(), account.map(str::to_owned)));
                }
            }
        }
    }
    probes.retain(|probe| probe.account.as_ref().is_none_or(|account| {
        accounts.iter().any(|(place, id, names)| {
            *id == probe.provider && same_limit_location(place, &probe.location) && names.names.contains(account)
        })
    }));
}

/// 一覧に行があり、そこに名前が無い追加アカウントの値を消す。行が無い場所の値は残す。
fn drop_removed_account_limits(limits: &mut LimitCache, accounts: &[(Location, ProviderId, AccountNames)]) -> bool {
    let removed: Vec<_> = limits.local.iter()
        .filter(|limit| limit.account.as_ref().is_some_and(|account| {
            accounts.iter().any(|(place, id, names)| {
                *id == limit.provider && same_limit_location(place, &limit.location) && !names.names.contains(account)
            })
        }))
        .map(|limit| (limit.location.clone(), limit.provider.clone(), limit.account.clone()))
        .collect();
    let mut changed = false;
    for (location, provider, account) in removed {
        changed |= limits.remove_local(&location, provider.as_str(), account.as_deref());
    }
    changed
}

fn same_limit_location(left: &Location, right: &Location) -> bool {
    match (left, right) {
        (Location::Wsl { distro: left }, Location::Wsl { distro: right }) => left.eq_ignore_ascii_case(right),
        (left, right) => left == right,
    }
}

pub(crate) struct ThreadLimit<'a> {
    pub snapshot: &'a RateLimitSnapshot,
    at_ms: u64,
    fetching: bool,
}

impl ThreadLimit<'_> {
    /// アカウント行のツールチップ。「使用量 Max（5 分前）」の下に枠ごとの使用率。
    pub(crate) fn tooltip_text(&self, now_ms: u64) -> String {
        let age = hisyocode_core::session::relative_time(self.at_ms, now_ms);
        let heading = match self.snapshot.plan.as_deref().and_then(hisyocode_core::usage::plan_label) {
            Some(plan) => format!("使用量 {plan}（{age}）"),
            None => format!("使用量（{age}）"),
        };
        std::iter::once(heading)
            .chain(self.snapshot.windows.iter().map(|window| hisyocode_core::usage::window_summary(window, now_ms)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn render(&self, now_ms: u64, theme: Theme) -> Div {
        div().debug_selector(|| "thread-info-usage".into()).flex().flex_col().gap_2()
            .border_t_1().border_color(rgb(theme.line)).pt_2()
            .child(div().flex().flex_wrap().items_center().justify_between().gap_x_2()
                .child(div().flex().items_center().gap_2()
                    .child("使用量")
                    .children(self.snapshot.plan.as_deref().and_then(hisyocode_core::usage::plan_label).map(|plan| {
                        div().text_color(rgb(theme.fg[1])).child(plan)
                    })))
                .child(limit_timestamp(self.at_ms, now_ms, self.fetching, theme)))
            .children(self.snapshot.windows.iter().enumerate()
                .map(|(index, window)| limit_window(index, window, now_ms, theme)))
    }
}

fn limit_card(
    place: String,
    heading: String,
    limit: &LocatedLimit,
    now_ms: u64,
    probe: Option<&LimitProbe>,
    now: Instant,
    theme: Theme,
) -> Option<Div> {
    let UsageState::Known { snapshot, at_ms } = &limit.state else { return None };
    let provider = limit.provider.as_str();
    let caption = match snapshot.plan.as_deref().and_then(hisyocode_core::usage::plan_label) {
        Some(plan) => format!("{place} · {plan}"),
        None => place,
    };
    Some(card(theme)
        .w(px(264.))
        .max_w_full()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .child(
            div().flex().flex_col().gap_1().child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_x_2()
                    .child(
                        div().flex().items_center().gap_1p5()
                            .children(crate::ui::provider_logo(provider, px(14.)))
                            .child(
                                div().text_size(theme::TEXT_SM).font_weight(FontWeight::SEMIBOLD)
                                    .child(heading),
                            ),
                    )
                    .child(limit_timestamp(*at_ms, now_ms, probe.is_some_and(|probe| probe.result.is_some()), theme)),
            )
            .child(div().text_color(rgb(theme.fg[1])).text_size(theme::TEXT_XS).child(caption)),
        )
        .children(snapshot.windows.iter().enumerate()
            .map(|(index, window)| limit_window(index, window, now_ms, theme)))
        .when(probe.is_some_and(|probe| probe.failed(now)), |card| {
            card.child(div().id("limit-error").debug_selector(|| "limit-error".into())
                .text_color(rgb(theme.danger)).text_size(theme::TEXT_XS).child("取得できませんでした"))
        }))
}

fn limit_timestamp(at_ms: u64, now_ms: u64, fetching: bool, theme: Theme) -> Div {
    let age = hisyocode_core::session::relative_time(at_ms, now_ms);
    let selector = format!("limit-age-{age}");
    div().flex().items_center().gap_1().text_color(rgb(theme.fg[1])).text_size(theme::TEXT_MICRO)
        .debug_selector(move || selector.clone())
        .child(age)
        .when(fetching, |header| {
            let step = now_ms / super::REFRESH_TICK_MS % 6;
            let angle = gpui::radians(step as f32 * std::f32::consts::TAU / 6.);
            header.child(div().id("limit-spinner").debug_selector(|| "limit-spinner".into())
                .child(crate::ui::icon(crate::ui::Icon::LoaderCircle, px(12.), theme.fg[1])
                    .with_transformation(gpui::Transformation::rotate(angle))))
        })
}

fn limit_reset_passed(state: Option<&UsageState>, now_ms: u64) -> bool {
    matches!(state, Some(UsageState::Known { snapshot, at_ms }) if snapshot.windows.iter().any(|window|
        window.resets_at_ms.is_some_and(|at| at > *at_ms && at <= now_ms)))
}

fn limit_refresh_due(state: Option<&UsageState>, now_ms: u64, interval: Duration) -> bool {
    match state {
        Some(UsageState::Known { at_ms, .. }) => now_ms.saturating_sub(*at_ms) >= interval.as_millis() as u64
            || limit_reset_passed(state, now_ms),
        Some(UsageState::Unknown) | None => true,
    }
}

fn start_stale_limit_probes<'a>(
    probes: impl IntoIterator<Item = &'a mut LimitProbe>,
    limits: &[LocatedLimit],
    now: Instant,
    now_ms: u64,
    interval: Duration,
    mut run: impl FnMut(&Location, &ProviderId, Option<&str>) -> mpsc::Receiver<LimitResult>,
) {
    for probe in probes {
        let state = limits
            .iter()
            .find(|limit| probe.matches(&limit.location, &limit.provider, limit.account.as_deref()))
            .map(|limit| &limit.state);
        // 会話中の rate_limit_event にはプラン名が無い。
        let missing_plan = probe.provider.as_str() == "claude"
            && matches!(state, Some(UsageState::Known { snapshot, .. }) if snapshot.plan.is_none());
        if probe.turn_pending || missing_plan || limit_refresh_due(state, now_ms, interval) {
            let probe_interval = if limit_reset_passed(state, now_ms) { interval.min(LIMIT_TURN_INTERVAL) } else { interval };
            probe.start(now, probe_interval, |location, provider, account| run(location, provider, account));
        }
    }
}

fn limit_window(index: usize, window: &RateWindow, now: u64, theme: Theme) -> Div {
    let display = usage_history::limit_display(window, now);
    let label = hisyocode_core::usage::window_label(window).to_owned();
    let fill = if display.used_percent >= 90. {
        theme.danger
    } else if display.used_percent >= 80. {
        theme.warn
    } else {
        theme.fg[1]
    };
    let selector = format!("limit-window-{label}-{}", display.percent);
    div()
        .debug_selector(move || selector.clone())
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_x_2()
                .text_size(theme::TEXT_XS)
                .child(label)
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!("{} 使用", display.percent)),
                ),
        )
        .child(
            div()
                .h(px(6.))
                .rounded_full()
                .bg(rgb(theme.line))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative((display.used_percent / 100.).min(1.)))
                        .bg(rgb(fill)),
                ),
        )
        .when_some(display.reset, |row, reset| row.child(
            div().id(("limit-reset", index)).debug_selector(|| "limit-reset".into())
                .text_color(rgb(theme.fg[1]))
                .text_size(theme::TEXT_XS)
                .child(reset),
        ))
        .when_some(hisyocode_core::usage::forecast(window, now), |row, forecast| {
            let (text, color) = match forecast {
                Forecast::Enough => ("リセットまで足りる見込み".to_owned(), theme.fg[1]),
                Forecast::Exhausts(ms) => (
                    format!("このペースだと {}後に上限", hisyocode_core::session::duration_text(ms)),
                    theme.warn,
                ),
            };
            row.child(div().id(("limit-forecast", index)).debug_selector(|| "limit-forecast".into())
                .text_color(rgb(color)).text_size(theme::TEXT_XS).child(text))
        })
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use hisyocode_core::agent::{RateLimitSnapshot, ThreadEvent};
    use hisyocode_core::event_replay::ThreadMeta;

    #[test]
    fn claude_thread_limits_use_the_account_that_emitted_each_event() {
        use crate::live::LocalAgent;
        use hisyocode_core::agent::{AgentEvent, FakeAdapter, FakeRule, FakeScript, StartParams, ThreadId};
        use hisyocode_core::session::{PermissionMode, TurnStatus};

        let home = super::super::tests::temp_home("thread-limit-accounts");
        let mut script = FakeScript::new("account-limits");
        script.provider_id = Some("claude".into());
        for (text, percent) in [("default", 23.), ("work", 84.)] {
            let UsageState::Known { snapshot, .. } = known_limit(1, percent) else { unreachable!() };
            script.rules.push(FakeRule {
                text: text.into(), events: vec![AgentEvent::RateLimits { snapshot }],
            });
        }
        let mut root = RootView::new();
        root.term_base = Some(home.clone());
        root.live = LivePanel::new(Box::new(LocalAgent::new(vec![Arc::new(FakeAdapter::new(script))])));
        let supervisor = root.live.supervisor_handle().unwrap();
        let feed = supervisor.limit_events();
        let provider = ProviderId("claude".into());
        let mut threads = Vec::new();
        for (text, account) in [("default", None), ("work", Some("work"))] {
            let id = supervisor.start(&provider, StartParams {
                project: None,
                side_session: false,
                account_profile: account.map(str::to_owned), cwd: home.clone(),
                additional_folders: Vec::new(), model: None, permission_mode: PermissionMode::Supervised,
                initial_prompt: None, resume_native_id: None, service_tier: None,
                fork_from_native_id: None, effort: None, location: Location::Native,
            }).unwrap();
            supervisor.send(&id, text).unwrap();
            let LimitEvent::Observed(limit) = feed.recv_timeout(Duration::from_secs(2)).unwrap() else {
                panic!("expected rate limits");
            };
            root.usage_page.limits.merge(None, &limit.location, "claude", limit.account.as_deref(), &limit.state);
            let mut session = super::super::tests::session(&id.0, text, TurnStatus::Completed);
            session.agent = AgentKind::Claude;
            threads.push(session);
        }
        root.list = RootView::with_sessions(threads).list;
        root.live.refresh();
        for (index, expected) in [(0, 23.), (1, 84.)] {
            root.list.select(index);
            let header = root.thread_header_data();
            assert_eq!(header.limits.unwrap().snapshot.windows[0].used_percent, expected);
            assert!(header.usage.unwrap().lines.iter().any(|line| line.contains(&format!("{expected:.1}% 使用"))));
        }

        // The saved thread must resolve the same account without a live ThreadInfo.
        let work = root.list.sessions.iter().find(|session| display_title(session) == "work").unwrap();
        let key = ThreadKey::of(work);
        let work_id = ThreadId(work.id.0.clone());
        event_replay::save_meta(&home, &ThreadMeta {
            side_session: false,
            account_profile: Some("work".into()), thread_id: work_id.0,
            agent: "claude".into(), cwd: None, location: Some(Location::Native),
            title: None, native_session_id: None, model: None, parent: None,
        }).unwrap();
        root.live.threads.clear();
        root.select_key(&key);
        assert_eq!(root.thread_header_data().limits.unwrap().snapshot.windows[0].used_percent, 84.);
        root.usage_page.limits.local.retain(|limit| limit.account.is_none());
        root.live.usage.retain(|(_, account, _)| account.is_none());
        assert!(root.thread_header_data().limits.is_none());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn limits_tab_renders_one_card_for_each_claude_account(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, ThreadId};
        let home = super::super::tests::temp_home("usage-limit-accounts");
        for (id, account, percent) in [("h-work", Some("work"), 84.), ("h-default", None, 23.)] {
            let UsageState::Known { snapshot, .. } = known_limit(123, percent) else { unreachable!() };
            let meta = ThreadMeta {
                side_session: false,
                account_profile: account.map(str::to_owned), thread_id: id.into(),
                agent: "claude".into(), cwd: None, location: Some(Location::Native),
                title: None, native_session_id: None, model: None, parent: None,
            };
            event_replay::persist(&home, &ThreadEvent {
                thread_id: ThreadId(id.into()), seq: 1, at_ms: 123,
                event: AgentEvent::RateLimits { snapshot },
            }, None).unwrap();
            event_replay::save_meta(&home, &meta).unwrap();
        }
        let (local, _) = LocalUsageCache::default().load(Some(&home));
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.usage_page.open = true;
            root.usage_page.tab = Tab::Limits;
            root.usage_page.busy = true;
            root.usage_page.merge_history_limits(&local.threads);
            root
        });
        cx.simulate_resize(size(px(1400.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let default = cx.debug_bounds("usage-limit-card:claude").unwrap();
        let work = cx.debug_bounds("usage-limit-card:claude:work").unwrap();
        assert!(default.right() <= work.left());
        assert!(default.contains(&cx.debug_bounds("limit-window-週間-23.0%").unwrap().center()));
        assert!(work.contains(&cx.debug_bounds("limit-window-週間-84.0%").unwrap().center()));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn thread_info_usage_uses_the_selected_provider_and_location(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session::TurnStatus;

        let (_tx, rx) = mpsc::channel();
        let (view, cx) = cx.add_window_view(|_, _| {
            let location = Location::Wsl { distro: "Ubuntu".into() };
            let mut row = super::super::tests::session("info-usage", "会話", TurnStatus::Completed);
            row.agent = AgentKind::Claude;
            row.location = Some(location.clone());
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.fill.prefs.thread_info.visible = false;
            let now = 1_800_000_000_000;
            root.sidebar.now_ms = now;
            root.usage_page.limits.merge(None, &Location::Native, "claude", None, &known_limit(now, 98.));
            let mut probe = LimitProbe::new(location, ProviderId("claude".into()), None);
            probe.result = Some(rx);
            root.usage_page.limit_probes.push(probe);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let point = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(point, gpui::Modifiers::default());
            draw(cx);
        };
        cx.simulate_resize(size(px(1800.), px(760.)));
        draw(cx);
        click(cx, "thread-info");
        assert!(cx.debug_bounds("thread-info-popover").is_some());
        assert!(cx.debug_bounds("thread-info-usage").is_none());
        assert!(cx.debug_bounds("limit-spinner").is_none());

        view.update(cx, |root, cx| {
            let now = root.sidebar.now_ms;
            let cached = UsageState::Known {
                snapshot: RateLimitSnapshot {
                    plan: Some("Max".into()),
                    windows: vec![
                        RateWindow {
                            label: "5h".into(), used_percent: 32., window_minutes: Some(300),
                            resets_at_ms: Some(now + 22 * 60_000),
                        },
                        RateWindow {
                            label: "7d".into(), used_percent: 13., window_minutes: Some(10_080),
                            resets_at_ms: Some(now + 3 * 24 * 60 * 60_000),
                        },
                    ],
                },
                at_ms: now - 4 * 60_000,
            };
            let location = Location::Wsl { distro: "ubuntu".into() };
            root.usage_page.limits.merge(None, &location, "claude", None, &cached);
            cx.notify();
        });
        draw(cx);
        let panel = cx.debug_bounds("thread-info-popover").unwrap();
        for selector in ["thread-info-usage", "limit-window-5 時間-32.0%", "limit-window-週間-13.0%",
            "limit-age-4 分前", "limit-reset", "limit-spinner"]
        {
            assert!(panel.contains(&cx.debug_bounds(selector).unwrap().center()), "{selector}");
        }
        assert!(cx.debug_bounds("limit-window-週間-98.0%").is_none());
        click(cx, "thread-info-toggle-visible");
        cx.simulate_keystrokes("escape");
        draw(cx);
        let float = cx.debug_bounds("thread-info-float-card").unwrap();
        assert!(float.contains(&cx.debug_bounds("thread-info-usage").unwrap().center()));

        click(cx, "thread-info");
        click(cx, "thread-info-items");
        click(cx, "thread-info-toggle-usage");
        assert!(cx.debug_bounds("thread-info-float-card").unwrap().size.height < float.size.height);
        view.read_with(cx, |root, _| {
            assert!(root.fill.prefs.thread_info.hidden.contains(&super::super::ThreadInfoItem::Usage));
        });
        let panel = cx.debug_bounds("thread-info-popover").unwrap();
        assert!(panel.contains(&cx.debug_bounds("thread-info-usage").unwrap().center()));
    }

    #[gpui::test]
    fn settings_usage_renders_antigravity_counts_and_omits_empty_models(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, ThreadId};

        let home = super::super::tests::temp_home("settings-usage");
        let id = "h-settings-agy";
        let native_id = "11111111-1111-4111-8111-111111111111";
        let agy = home.join(".gemini/antigravity-cli/brain").join(native_id).join(".system_generated/logs");
        std::fs::create_dir_all(&agy).unwrap();
        std::fs::write(agy.join("transcript.jsonl"), include_str!("../../core/tests/fixtures/usage/agy-parent.jsonl")).unwrap();
        event_replay::save_meta(&home, &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: id.into(), agent: "agy".into(), cwd: None,
            location: Some(Location::Native), title: Some("Antigravity".into()),
            native_session_id: Some(native_id.into()), model: None, parent: None,
        }).unwrap();
        event_replay::append(&home, &ThreadEvent {
            thread_id: ThreadId(id.into()),
            seq: 1, at_ms: 1_795_950_000_000,
            event: AgentEvent::Started { native_session_id: native_id.into(), model: "unused".into() },
        }).unwrap();

        let sessions = crate::session_list::load_owned(&home, None).sessions;
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(sessions);
            root.term_base = Some(home.clone());
            root.desktop_services = true;
            root.list.select(0);
            root.settings.open = true;
            root.settings.select_page(crate::settings::Page::Data);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());

        assert!(cx.debug_bounds("settings-usage-summary").is_some());
        view.read_with(cx, |root, _| {
            assert_eq!(root.usage_by_model_text(), concat!(
                "モデル別\n",
                "agy-unpriced · 入力 12.0k · キャッシュ 320 · 出力 10\n",
                "gemini-fixture · 入力 1.2k · キャッシュ 3.0k · 出力 60\n",
                "合計 · 入力 13.2k · キャッシュ 3.3k · 出力 70",
            ));
            let key = root.selected_key().unwrap();
            assert_eq!(root.refresh.usage_for(&key).map(|usage| &usage.total.tokens), Some(&TokenUsage {
                input: 13_200, cached_input: 3320, output: 70, ..TokenUsage::default()
            }));
        });
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn limit_rows_keep_the_latest_snapshot_per_provider_and_location() {
        let mut meta: ThreadMeta = serde_json::from_str(include_str!(
            "../../core/tests/fixtures/usage/h-usage-codex.meta.json"
        )).unwrap();
        let records: Vec<ThreadEvent> = include_str!("../../core/tests/fixtures/usage/h-usage-codex.jsonl")
            .lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let ubuntu = Location::Wsl { distro: "Ubuntu".into() };
        let debian = Location::Wsl { distro: "Debian".into() };
        let mut page = UsagePage::default();
        let mut local = LocalUsage::default();
        for (id, location, at, percent) in [
            ("native", None, 8, 20.),
            ("ubuntu-new", Some(ubuntu.clone()), 9, 60.),
            ("ubuntu-old", Some(Location::Wsl { distro: "ubuntu".into() }), 2, 45.),
        ] {
            meta.location = location;
            let mut records = records.clone();
            for record in &mut records {
                if let hisyocode_core::agent::AgentEvent::RateLimits { snapshot } = &mut record.event {
                    record.at_ms = at;
                    snapshot.windows[0].used_percent = percent;
                }
            }
            let (session, usage) = usage_history::from_events(id, Some(&meta), &records, 0);
            local.threads.push(Source::from_session(&session, ThreadKey(id.into()), Arc::new(usage), None));
        }
        let cached = known_limit(4, 31.);
        page.limits.merge(None, &ubuntu, "codex", None, &cached);
        page.limits.merge(None, &debian, "claude", None, &UsageState::Unknown);
        page.limits.merge(Some("remote"), &Location::Native, "codex", None, &cached);
        page.merge_history_limits(&local.threads);
        // A failed live probe retains the latest known limit.
        page.limits.merge(None, &ubuntu, "codex", None, &UsageState::Unknown);
        let rows: Vec<_> = page.limits.local.iter().map(|limit| {
            let measured = match &limit.state {
                UsageState::Known { snapshot, at_ms } => Some((*at_ms, snapshot.windows[0].used_percent)),
                UsageState::Unknown => None,
            };
            (&limit.location, limit.provider.as_str(), measured)
        }).collect();
        assert_eq!(rows, [
            (&ubuntu, "codex", Some((9, 60.))),
            (&debian, "claude", None),
            (&Location::Native, "codex", Some((8, 20.))),
        ]);
        assert_eq!(page.limits.remotes["remote"][0].state, cached);
        let probed = known_limit(10, 72.);
        assert!(page.limits.merge(None, &ubuntu, "codex", None, &probed));
        assert_eq!(page.limits.local[0].state, probed);
    }

    #[test]
    fn account_usage_tooltips_use_the_selected_account() {
        let mut root = RootView::new();
        let now = root.sidebar.now_ms;
        for (account, percent) in [(None, 23.), (Some("work"), 84.)] {
            let state = known_limit(now, percent);
            root.usage_page.limits.merge(None, &Location::Native, "claude", account, &state);
        }

        let default = root.account_usage_tooltip("claude", None);
        assert!(default.contains("23.0% 使用"), "{default}");
        let work = root.account_usage_tooltip("claude", Some("work"));
        assert!(work.contains("84.0% 使用"), "{work}");
        assert_eq!(root.account_usage_tooltip("claude", Some("other")), "使用量はまだ届いていません");
    }

    #[test]
    fn default_and_added_accounts_get_their_own_probe_and_card_value() {
        let codex = ProviderId("codex".into());
        let accounts = vec![(
            Location::Native,
            codex.clone(),
            AccountNames { labels: BTreeMap::new(), names: vec!["work".into()] },
        )];
        let mut probes = vec![LimitProbe::new(Location::Native, codex.clone(), Some("gone".into()))];
        sync_limit_probes(&mut probes, &[Location::Native], &[codex.clone()], &accounts);
        let found: Vec<_> = probes.iter().map(|probe| probe.account.as_deref()).collect();
        assert_eq!(found, [None, Some("work")]);
        let mut cache = LimitCache::default();
        let start = Instant::now();
        for (probe, used) in probes.iter_mut().zip([10., 70.]) {
            let (tx, rx) = mpsc::channel();
            tx.send(Ok(Some(known_limit(5, used)))).unwrap();
            probe.start(start, LIMIT_VISIBLE_INTERVAL, |_, _, _| rx);
            let state = probe.finish(start).unwrap().unwrap();
            cache.merge(None, &probe.location, probe.provider.as_str(), probe.account.as_deref(), &state);
        }
        assert_eq!(cache.local.len(), 2);
        assert_eq!(cache.local.iter().find(|limit| limit.account.is_none()).unwrap().state, known_limit(5, 10.));
        assert_eq!(cache.local.iter().find(|limit| limit.account.as_deref() == Some("work")).unwrap().state, known_limit(5, 70.));
    }

    #[test]
    fn removed_accounts_and_signed_out_results_drop_only_their_own_value() {
        let codex = ProviderId("codex".into());
        let mut cache = LimitCache::default();
        let wsl = Location::Wsl { distro: "Ubuntu".into() };
        for (location, account) in [(Location::Native, None), (Location::Native, Some("work")), (Location::Native, Some("gone")), (wsl.clone(), Some("gone"))] {
            cache.merge(None, &location, "codex", account, &known_limit(5, 10.));
        }
        let accounts = vec![(
            Location::Native, codex.clone(),
            AccountNames { labels: BTreeMap::new(), names: vec!["work".into()] },
        )];
        assert!(drop_removed_account_limits(&mut cache, &accounts));
        let left: Vec<_> = cache.local.iter().map(|limit| (limit.location.clone(), limit.account.clone())).collect();
        assert_eq!(left, [(Location::Native, None), (Location::Native, Some("work".into())), (wsl, Some("gone".into()))]);
        let mut probe = LimitProbe::new(Location::Native, codex, Some("work".into()));
        let (tx, rx) = mpsc::channel();
        tx.send(Err("rate_probe_failed")).unwrap();
        probe.start(Instant::now(), LIMIT_VISIBLE_INTERVAL, |_, _, _| rx);
        assert_eq!(probe.finish(Instant::now()), None);
        assert_eq!(cache.local.len(), 3);
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(None)).unwrap();
        probe.last_started = None;
        probe.start(Instant::now(), LIMIT_VISIBLE_INTERVAL, |_, _, _| rx);
        assert_eq!(probe.finish(Instant::now()), Some(None));
        assert!(cache.remove_local(&probe.location, probe.provider.as_str(), probe.account.as_deref()));
        assert_eq!(cache.local.len(), 2);
    }

    #[test]
    fn local_history_does_not_restore_probed_providers() {
        let mut page = UsagePage { limit_providers: vec![ProviderId("codex".into()), ProviderId("agy".into())], ..Default::default() };
        let source = |provider: &str, remote: Option<&str>| {
            Source {
                key: ThreadKey("k".into()), title: String::new(), provider: provider.into(), tier: None, cwd: None,
                location: Location::Native, remote: remote.map(str::to_owned), account: None,
                usage: Arc::new(ThreadUsage { records: Vec::new(), limits: Some(known_limit(5, 10.)) }), agy_id: None,
            }
        };
        page.merge_history_limits(&[source("codex", None), source("antigravity", None), source("opencode", None), source("codex", Some("pc"))]);
        let local: Vec<_> = page.limits.local.iter().map(|limit| limit.provider.as_str().to_owned()).collect();
        assert_eq!(local, ["opencode"]);
        assert_eq!(page.limits.remotes["pc"].len(), 1);
    }

    fn known_limit(at_ms: u64, used_percent: f32) -> UsageState {
        UsageState::Known {
            at_ms,
            snapshot: RateLimitSnapshot {
                plan: Some("Plus".into()),
                windows: vec![RateWindow {
                    label: "Weekly".into(),
                    used_percent,
                    window_minutes: Some(10_080),
                    resets_at_ms: None,
                }],
            },
        }
    }

    #[test]
    fn limit_probes_use_visible_and_background_cadence_per_key() {
        let start = Instant::now();
        let mut native = LimitProbe::new(Location::Native, ProviderId("agy".into()), None);
        let mut wsl = LimitProbe::new(Location::Wsl { distro: "Ubuntu".into() }, ProviderId("agy".into()), None);
        let (native_tx, native_rx) = mpsc::channel();
        let (wsl_tx, wsl_rx) = mpsc::channel();
        native.start(start, LIMIT_BACKGROUND_INTERVAL, |_, _, _| native_rx);
        wsl.start(start, LIMIT_BACKGROUND_INTERVAL, |_, _, _| wsl_rx);
        assert!(wsl.matches(&Location::Wsl { distro: "ubuntu".into() }, &ProviderId("agy".into()), None));
        let value = known_limit(9, 35.);
        native_tx.send(Ok(Some(value.clone()))).unwrap();
        assert_eq!(native.finish(start + Duration::from_secs(1)), Some(Some(value)));
        assert_eq!(wsl.finish(start + Duration::from_secs(1)), None);
        native.start(start + LIMIT_BACKGROUND_INTERVAL - Duration::from_secs(1), LIMIT_BACKGROUND_INTERVAL,
            |_, _, _| panic!("too early in background"));
        native.start(start + LIMIT_VISIBLE_INTERVAL - Duration::from_secs(1), LIMIT_VISIBLE_INTERVAL,
            |_, _, _| panic!("too early while visible"));
        let (_next_tx, next_rx) = mpsc::channel();
        native.start(start + LIMIT_VISIBLE_INTERVAL, LIMIT_VISIBLE_INTERVAL, |_, _, _| next_rx);
        assert_eq!(native.last_started, Some(start + LIMIT_VISIBLE_INTERVAL));
        wsl.start(start + LIMIT_BACKGROUND_INTERVAL, LIMIT_BACKGROUND_INTERVAL, |_, _, _| panic!("probe still running"));
        wsl_tx.send(Ok(None)).unwrap();
        assert_eq!(wsl.finish(start + LIMIT_BACKGROUND_INTERVAL), Some(None));
        let (_next_tx, next_rx) = mpsc::channel();
        wsl.start(start + LIMIT_BACKGROUND_INTERVAL, LIMIT_BACKGROUND_INTERVAL, |_, _, _| next_rx);
        assert_eq!(wsl.last_started, Some(start + LIMIT_BACKGROUND_INTERVAL));
    }

    #[test]
    fn visible_limit_refresh_uses_data_age_and_refreshes_stale_agy() {
        let now = 1_800_000_000_000;
        let visible = LIMIT_VISIBLE_INTERVAL;
        let fresh = known_limit(now - 30_000, 20.);
        let stale = known_limit(now - 60 * 60_000, 30.);
        assert!(!limit_refresh_due(Some(&fresh), now, visible));
        assert!(limit_refresh_due(Some(&stale), now, visible));

        let mut agy = LimitProbe::new(Location::Native, ProviderId("agy".into()), None);
        let (tx, rx) = mpsc::channel();
        if limit_refresh_due(Some(&stale), now, visible) {
            agy.start(Instant::now(), visible, |_, _, _| rx);
        }
        assert!(agy.result.is_some());
        tx.send(Ok(Some(known_limit(now, 31.)))).unwrap();
        assert!(agy.finish(Instant::now()).is_some());

        let mut codex = LimitProbe::new(Location::Native, ProviderId("codex".into()), None);
        if limit_refresh_due(Some(&fresh), now, visible) {
            codex.start(Instant::now(), visible, |_, _, _| panic!("fresh data must not trigger a probe"));
        }
        assert!(codex.result.is_none());
    }

    #[test]
    fn limits_refresh_after_window_reset_before_background_interval() {
        let fetched_at = 1_800_000_000_000;
        let reset_at = fetched_at + LIMIT_TURN_INTERVAL.as_millis() as u64 + 1;
        let mut state = known_limit(fetched_at, 90.);
        let UsageState::Known { snapshot, .. } = &mut state else { unreachable!() };
        snapshot.windows[0].resets_at_ms = Some(reset_at);
        let now = reset_at + 1;
        assert!(limit_reset_passed(Some(&state), now));
        assert!(limit_refresh_due(Some(&state), now, LIMIT_BACKGROUND_INTERVAL));

        let mut probe = LimitProbe::new(Location::Native, ProviderId("codex".into()), None);
        let start = Instant::now();
        let (tx, rx) = mpsc::channel();
        let mut rx = Some(rx);
        start_stale_limit_probes(std::iter::once(&mut probe), &[
            LocatedLimit { location: Location::Native, provider: ProviderId("codex".into()), account: None, state: state.clone() }
        ], start, now, LIMIT_BACKGROUND_INTERVAL, |_, _, _| rx.take().unwrap());
        assert_eq!(probe.last_started, Some(start));
        tx.send(Ok(Some(known_limit(now, 10.)))).unwrap();
        assert!(probe.finish(start + Duration::from_millis(1)).is_some());
        assert!(!limit_reset_passed(Some(&known_limit(now, 10.)), now + 1));
        assert!(!limit_refresh_due(Some(&known_limit(now, 10.)), now + 1, LIMIT_BACKGROUND_INTERVAL));
    }

    #[test]
    fn turn_refresh_shares_in_flight_dedupe_and_has_a_cooldown() {
        let start = Instant::now();
        let mut probe = LimitProbe::new(Location::Native, ProviderId("codex".into()), None);
        let (tx, rx) = mpsc::channel();
        probe.start(start, LIMIT_BACKGROUND_INTERVAL, |_, _, _| rx);
        probe.turn_pending = true;
        let due = start + LIMIT_TURN_INTERVAL;
        probe.start(due, LIMIT_BACKGROUND_INTERVAL, |_, _, _| panic!("probe still running"));
        tx.send(Ok(None)).unwrap();
        probe.finish(due - Duration::from_secs(1));
        probe.start(due - Duration::from_secs(1), LIMIT_BACKGROUND_INTERVAL, |_, _, _| panic!("turn cooldown"));
        let (tx, rx) = mpsc::channel();
        probe.start(due, LIMIT_BACKGROUND_INTERVAL, |_, _, _| rx);
        assert!(!probe.turn_pending);
        assert_eq!(probe.last_started, Some(due));
        tx.send(Err("rate_probe_failed")).unwrap();
        assert_eq!(probe.finish(due), None);
        assert!(probe.failed(due));
        assert!(!probe.failed(due + LIMIT_ERROR_DURATION));
    }

    #[gpui::test]
    fn unfocused_usage_page_leaves_limit_probes_stopped(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::new();
            root.term_base = Some(home.path().to_path_buf());
            root.desktop_services = true;
            root.live.locations = vec![Location::Native];
            root.usage_page.open = true;
            root.usage_page.tab = Tab::Limits;
            root.usage_page.limit_cache_loaded = true;
            root.usage_page.limit_providers = vec![ProviderId("codex".into())];
            root
        });
        view.update(cx, |root, cx| {
            root.refresh_limits(false, cx);
            let probe = root.usage_page.limit_probes.first().unwrap();
            assert!(probe.last_started.is_none() && probe.result.is_none());
        });
    }

    #[gpui::test]
    fn refresh_limits_imports_supervisor_providers_after_startup(cx: &mut gpui::TestAppContext) {
        use crate::live::LocalAgent;
        use hisyocode_core::agent::{FakeAdapter, FakeScript};
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("late-limit-provider");
        script.provider_id = Some("codex".into());
        let view = cx.new(|_| {
            let mut root = RootView::new();
            root.term_base = Some(home.path().to_path_buf());
            root.desktop_services = true;
            root.live = LivePanel::new(Box::new(LocalAgent::new(vec![Arc::new(FakeAdapter::new(script))])));
            root.live.locations = vec![Location::Native];
            root.usage_page.limit_cache_loaded = true;
            root
        });
        view.update(cx, |root, cx| {
            assert!(root.usage_page.limit_providers.is_empty());
            root.refresh_limits(false, cx);
            assert_eq!(root.usage_page.limit_providers, [ProviderId("codex".into())]);
            assert_eq!(root.usage_page.limit_probes.len(), 1);
        });
    }

    #[gpui::test]
    fn usage_report_accepts_completion_during_revision_changes_and_throttles(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|_| {
            let mut root = RootView::new();
            root.usage_page.open = true;
            root.sidebar.now_ms = 1_795_780_800_010;
            root
        });
        view.update(cx, |root, cx| {
            root.refresh_usage_report(None, cx);
            assert!(root.usage_page.busy);
            root.refresh.revision += 1;
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.today_usage().is_some());
            assert_eq!(root.usage_page.data_revision, 1);
            assert_eq!(root.usage_page.next_refresh, Some(cx.background_executor().now() + Duration::from_secs(4)));
            let first_job = root.usage_page.report_job;
            root.refresh.revision += 1;
            root.refresh_usage_report(None, cx);
            assert_eq!(root.usage_page.report_job, first_job);
            assert!(!root.usage_page.busy);
            root.usage_page.next_refresh = None;
            root.refresh_usage_report(None, cx);
            assert!(root.usage_page.busy);
            assert!(root.usage_page.report_job > first_job);
            assert!(!root.usage_page.finish_report(first_job, None, LocalUsageCache::default(), Instant::now()));
            root.refresh.revision += 1;
            // A second explicit refresh during the job remains due after it completes.
            root.usage_page.next_refresh = None;
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert!(root.today_usage().is_some());
            assert!(!root.usage_page.busy);
            assert!(root.usage_page.next_refresh.is_none());
        });
        view.update(cx, |root, cx| {
            root.usage_page.open = false;
            root.refresh_usage_report(None, cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert_eq!(root.usage_page.next_refresh, Some(cx.background_executor().now() + Duration::from_secs(10)));
        });
    }

    #[gpui::test]
    fn a_failed_account_read_keeps_the_account_names(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let profiles = home.path().join(".hisyocode/codex-profiles");
        std::fs::create_dir_all(profiles.join("work")).unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::new();
            root.live.locations = vec![Location::Native];
            root.usage_page.open = true;
            root
        });
        let read = |cx: &mut gpui::TestAppContext| {
            view.update(cx, |root, cx| {
                root.usage_page.next_refresh = None;
                root.refresh_usage_report(Some(home.path().to_owned()), cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |root, _| root.usage_page.limit_accounts.iter()
                .find(|(_, provider, _)| provider.as_str() == "codex").map(|(_, _, names)| names.names.clone()))
        };
        assert_eq!(read(cx), Some(vec!["work".to_owned()]));
        std::fs::remove_dir_all(&profiles).unwrap();
        std::fs::write(&profiles, "").unwrap();
        assert_eq!(read(cx), Some(vec!["work".to_owned()]));
        std::fs::remove_file(&profiles).unwrap();
        assert_eq!(read(cx), Some(Vec::new()));
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_log_keeps_the_usage_already_read() {
        use std::os::unix::fs::PermissionsExt;
        use hisyocode_core::agent::{AgentEvent, ThreadEvent, ThreadId};
        let home = tempfile::tempdir().unwrap();
        event_replay::save_meta(home.path(), &ThreadMeta {
            thread_id: "one".into(), agent: "codex".into(), title: Some("one".into()), side_session: false,
            account_profile: None, cwd: None, location: None, native_session_id: None, model: None, parent: None,
        }).unwrap();
        event_replay::append(home.path(), &ThreadEvent {
            thread_id: ThreadId("one".into()), seq: 1, at_ms: 100,
            event: AgentEvent::Usage { usage: TokenUsage { input: 10, ..TokenUsage::default() } },
        }).unwrap();
        let mut cache = LocalUsageCache::default();
        let (before, _) = cache.load(Some(home.path()));
        assert_eq!(before.threads.len(), 1);
        let path = events::log_path(home.path(), "one").unwrap();
        let mut log = std::fs::read(&path).unwrap();
        log.push(b'\n');
        std::fs::write(&path, log).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (after, reads) = cache.load(Some(home.path()));
        assert_eq!(reads, 1);
        assert!(after == before);
    }

    #[test]
    fn usage_cache_reloads_only_changed_logs_and_updates_both_forks() {
        use hisyocode_core::agent::{AgentEvent, DeltaStream, ThreadEvent, ThreadId};
        let home = tempfile::tempdir().unwrap();
        let history = |id: &str, seq, event| ThreadEvent {
            thread_id: ThreadId(id.into()), seq, at_ms: seq * 100, event,
        };
        let delta = |text: &str| AgentEvent::Delta {
            turn_id: "legacy-turn".into(), item_id: "cmd".into(),
            stream: DeltaStream::CommandOutput, text: text.into(),
        };
        let usage = |input| AgentEvent::Usage { usage: TokenUsage { input, ..TokenUsage::default() } };
        for id in ["child-a", "child-b", "parent", "unchanged"] {
            event_replay::save_meta(home.path(), &ThreadMeta {
                thread_id: id.into(), agent: "codex".into(), title: Some(id.into()),
                parent: id.starts_with("child").then(|| "parent".into()),
                side_session: false, account_profile: None, cwd: None, location: None,
                native_session_id: None, model: None,
            }).unwrap();
            for event in [history(id, 1, delta("copied")), history(id, 2, usage(10))] {
                event_replay::append(home.path(), &event).unwrap();
            }
        }
        let mut cache = LocalUsageCache::default();
        let (first, reads) = cache.load(Some(home.path()));
        assert_eq!(reads, 4);
        let tokens = |local: &LocalUsage, title: &str| {
            local.threads.iter().find(|source| source.title == title).unwrap().usage.tokens().input
        };
        assert_eq!(tokens(&first, "child-a"), 0);
        assert_eq!(tokens(&first, "child-b"), 0);
        assert_eq!(cache.load(Some(home.path())).1, 0);

        event_replay::append(home.path(), &history("child-a", 3, usage(15))).unwrap();
        let (updated, reads) = cache.load(Some(home.path()));
        assert_eq!(reads, 1);
        assert_eq!(tokens(&updated, "child-a"), 15);
        assert_eq!(tokens(&updated, "child-b"), 0);
        assert!(Arc::ptr_eq(&first.threads[3].usage, &updated.threads[3].usage));

        let mut meta = event_replay::load_meta(home.path(), "unchanged").unwrap();
        meta.title = Some("new title".into());
        event_replay::save_meta(home.path(), &meta).unwrap();
        let (updated, reads) = cache.load(Some(home.path()));
        assert_eq!(reads, 1);
        assert_eq!(tokens(&updated, "new title"), 10);

        let parent_log = events::log_path(home.path(), "parent").unwrap();
        let modified = std::fs::metadata(&parent_log).unwrap().modified().unwrap();
        let replacement = parent_log.with_extension("replacement");
        let original = std::fs::read_to_string(&parent_log).unwrap();
        let changed = original.replace("copied", "edited");
        assert_ne!(changed, original);
        std::fs::write(&replacement, changed).unwrap();
        std::fs::File::options().write(true).open(&replacement).unwrap().set_modified(modified).unwrap();
        std::fs::rename(replacement, parent_log).unwrap();
        let (updated, reads) = cache.load(Some(home.path()));
        assert_eq!(reads, 1);
        assert_eq!(tokens(&updated, "child-a"), 15);
        assert_eq!(tokens(&updated, "child-b"), 10);

        std::fs::remove_file(events::log_path(home.path(), "unchanged").unwrap()).unwrap();
        std::fs::remove_file(events::log_path(home.path(), "parent").unwrap()).unwrap();
        event_replay::append(home.path(), &history("new", 1, delta("new"))).unwrap();
        let (updated, reads) = cache.load(Some(home.path()));
        assert_eq!(reads, 1);
        assert!(!cache.threads.contains_key("unchanged"));
        assert!(!cache.threads.contains_key("parent"));
        assert!(cache.threads.contains_key("new"));
        assert_eq!(tokens(&updated, "child-b"), 10);
    }

    #[test]
    fn usage_report_is_reused_until_the_day_or_report_inputs_change() {
        let inputs = |day, at_ms| ReportInputs {
            workspaces: Workspaces::default(),
            opencode: BTreeMap::new(),
            remote: Vec::new(),
            prefs: model_prefs::ModelPrefs::default(),
            rates: None,
            day: Some(day),
            at_ms,
            next_record: None,
        };
        let mut previous = inputs(20_000, 10);
        previous.next_record = Some(20);
        assert!(previous.matches(&inputs(20_000, 19)));
        assert!(!previous.matches(&inputs(20_000, 20)));
        assert!(!previous.matches(&inputs(20_000, 9)));
        assert!(!previous.matches(&inputs(20_001, 11)));
        let mut changed = inputs(20_000, 19);
        changed.rates = Some(Arc::new(serde_json::from_value(serde_json::json!({})).unwrap()));
        assert!(!previous.matches(&changed));
    }

    #[gpui::test]
    fn usage_tab_selection_is_saved_and_restored(cx: &mut gpui::TestAppContext) {
        let home = super::super::tests::temp_home("usage-tab-prefs");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.term_base = Some(home.clone());
            root.fill.prefs = hisyocode_core::ui_prefs::load(&home);
            root.start_state_writer(home.clone());
            root.usage_page.open = true;
            root.usage_page.busy = true;
            root
        });
        cx.simulate_resize(size(px(900.), px(640.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let button = cx.debug_bounds("usage-tab:内訳").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |root, _| root.usage_page.tab), Tab::Breakdown);
        let deadline = Instant::now() + Duration::from_secs(2);
        while hisyocode_core::ui_prefs::load(&home).usage_tab != hisyocode_core::ui_prefs::UsageTab::Breakdown {
            assert!(Instant::now() < deadline, "使用量タブの設定が保存されない");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(hisyocode_core::ui_prefs::load(&home).usage_tab, hisyocode_core::ui_prefs::UsageTab::Breakdown);

        view.update(cx, |root, _| root.usage_page.open = false);
        let mut reopened = RootView::new();
        reopened.fill.prefs = hisyocode_core::ui_prefs::load(&home);
        reopened.usage_page = UsagePage::with_tab(match reopened.fill.prefs.usage_tab {
            hisyocode_core::ui_prefs::UsageTab::Trend => Tab::Trend,
            hisyocode_core::ui_prefs::UsageTab::Breakdown => Tab::Breakdown,
            hisyocode_core::ui_prefs::UsageTab::Limits => Tab::Limits,
        });
        assert_eq!(reopened.usage_page.tab, Tab::Breakdown);
    }

    #[gpui::test]
    fn limits_tab_renders_saved_data_without_filler(cx: &mut gpui::TestAppContext) {
        let home = super::super::tests::temp_home("usage-limit");
        let mut limits = LimitCache::default();
        let cached = known_limit(1_000, 32.);
        limits.merge(None, &Location::Native, "codex", None, &cached);
        limits.save(&home).unwrap();

        let clock = cx.executor().now();
        let (tx, rx) = mpsc::channel();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::new();
            root.usage_page.open = true;
            root.usage_page.tab = Tab::Limits;
            root.usage_page.busy = true;
            root.refresh_limit_cache(home.clone(), cx);
            root
        });
        cx.simulate_resize(size(px(520.), px(540.)));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            let page = &mut root.usage_page;
            assert!(page.data.is_none());
            assert_eq!(page.limits.local[0].state, cached);
            let now_ms = 1_800_000_000_000;
            let fresh = known_limit(now_ms - 30_000, 22.);
            page.limits.merge(None, &Location::Native, "agy", None, &fresh);
            page.limit_probes = vec![
                LimitProbe::new(Location::Native, ProviderId("codex".into()), None),
                LimitProbe::new(Location::Native, ProviderId("agy".into()), None),
            ];
            let mut rx = Some(rx);
            start_stale_limit_probes(
                &mut page.limit_probes,
                &page.limits.local,
                clock,
                now_ms,
                LIMIT_VISIBLE_INTERVAL,
                |_, provider, _| {
                    assert_eq!(provider.as_str(), "codex");
                    rx.take().unwrap()
                },
            );
            assert!(page.limit_probes[0].result.is_some());
            assert!(page.limit_probes[1].result.is_none());
            page.limits.merge(None, &Location::Native, "claude", None, &UsageState::Unknown);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());

        let card = cx.debug_bounds("usage-limit-card:codex").unwrap();
        let page = cx.debug_bounds("usage-page").unwrap();
        assert!(card.left() >= page.left() && card.right() <= page.right());
        assert_eq!(cx.debug_bounds("usage-limits").unwrap().bottom(), card.bottom());
        assert!(cx.debug_bounds("limit-spinner").is_some());
        assert!(cx.debug_bounds("usage-limit-card:agy").is_some());
        assert!(cx.debug_bounds("limit-reset").is_none());
        assert!(cx.debug_bounds("usage-limit-card:claude").is_none());
        assert!(cx.debug_bounds("limit-error").is_none());
        assert_eq!(hisyocode_core::session::relative_time(0, 0), "たった今");
        assert_eq!(hisyocode_core::session::relative_time(0, 60_001), "1 分前");
        assert_eq!(hisyocode_core::session::relative_time(0, 4 * 60 * 60_000), "4 時間前");

        tx.send(Err("rate_probe_failed")).unwrap();
        view.update(cx, |root, cx| {
            let page = &mut root.usage_page;
            assert_eq!(page.limit_probes[0].finish(clock), None);
            assert!(page.limit_probes[0].result.is_none());
            assert_eq!(page.limits.local[0].state, cached);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("limit-error").is_some());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn usage_trend_renders_stat_cards_and_metric_choices_without_id_collision(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.usage_page.open = true;
            root.usage_page.tab = Tab::Trend;
            root.usage_page.busy = true;
            root.usage_page.data = Some(PageData {
                reports: [
                    Some(UsageReport {
                        days: (20_000..20_007)
                            .map(|index| Day { index, ..Day::default() })
                            .collect(),
                        ..UsageReport::default()
                    }),
                    None,
                ],
                summary: ModelSummary::default(),
                local: Arc::default(),
                inputs: None,
            });
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        for metric in [Metric::Total, Metric::Input, Metric::Cached, Metric::Output, Metric::Cost] {
            view.update(cx, |root, cx| {
                root.usage_page.metric = metric;
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear());
        }
        assert!(cx.debug_bounds("usage-chart-plot").is_some());
    }
}
