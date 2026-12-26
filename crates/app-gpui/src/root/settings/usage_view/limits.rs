use super::*;

pub(super) const LIMIT_VISIBLE_INTERVAL: Duration = Duration::from_secs(60);

pub(super) const LIMIT_BACKGROUND_INTERVAL: Duration = Duration::from_secs(10 * 60);

pub(super) const LIMIT_TURN_INTERVAL: Duration = Duration::from_secs(30);

pub(super) const LIMIT_ERROR_DURATION: Duration = Duration::from_secs(15);

pub(super) type LimitResult = Result<Option<UsageState>, &'static str>;

#[derive(Clone, PartialEq)]
pub(super) struct AccountNames {
    pub(super) labels: BTreeMap<String, String>,
    pub(super) names: Vec<String>,
}

pub(super) struct LimitProbe {
    pub(super) location: Location,
    pub(super) provider: ProviderId,
    pub(super) account: Option<String>,
    pub(super) last_started: Option<Instant>,
    pub(super) result: Option<mpsc::Receiver<LimitResult>>,
    pub(super) failed_at: Option<Instant>,
    pub(super) turn_pending: bool,
}

impl LimitProbe {
    pub(super) fn new(location: Location, provider: ProviderId, account: Option<String>) -> Self {
        Self { location, provider, account, last_started: None, result: None, failed_at: None, turn_pending: false }
    }

    pub(super) fn matches(&self, location: &Location, provider: &ProviderId, account: Option<&str>) -> bool {
        self.account.as_deref() == account && self.provider == *provider && same_limit_location(&self.location, location)
    }

    pub(super) fn start(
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
    pub(super) fn finish(&mut self, now: Instant) -> Option<Option<UsageState>> {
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

    pub(super) fn failed(&self, now: Instant) -> bool {
        self.failed_at.is_some_and(|at| now - at < LIMIT_ERROR_DURATION)
    }
}

impl UsagePage {
    pub(in crate::root) fn thread_limit<'a>(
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
        let latest = latest.filter(|state| provider != "codex"
            || !cached.is_some_and(|saved| state.older_codex_week_than(saved)));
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

    pub(super) fn merge_history_limits(&mut self, sources: &[Source]) {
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

impl RootView {
    pub(super) fn render_limits(&self, theme: Theme, now: Instant) -> impl IntoElement {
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

pub(super) fn remote_limit_probes(live: &LivePanel) -> Vec<LocatedLimit> {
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
pub(super) fn sync_limit_probes(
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
pub(super) fn drop_removed_account_limits(limits: &mut LimitCache, accounts: &[(Location, ProviderId, AccountNames)]) -> bool {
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

pub(super) fn same_limit_location(left: &Location, right: &Location) -> bool {
    match (left, right) {
        (Location::Wsl { distro: left }, Location::Wsl { distro: right }) => left.eq_ignore_ascii_case(right),
        (left, right) => left == right,
    }
}

pub(crate) struct ThreadLimit<'a> {
    pub snapshot: &'a RateLimitSnapshot,
    pub(super) at_ms: u64,
    pub(super) fetching: bool,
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

    pub(in crate::root) fn render(&self, now_ms: u64, theme: Theme) -> Div {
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
            let step = now_ms / super::super::REFRESH_TICK_MS % 6;
            let angle = gpui::radians(step as f32 * std::f32::consts::TAU / 6.);
            header.child(div().id("limit-spinner").debug_selector(|| "limit-spinner".into())
                .child(crate::ui::icon(crate::ui::Icon::LoaderCircle, px(12.), theme.fg[1])
                    .with_transformation(gpui::Transformation::rotate(angle))))
        })
}

pub(super) fn limit_reset_passed(state: Option<&UsageState>, now_ms: u64) -> bool {
    matches!(state, Some(UsageState::Known { snapshot, at_ms }) if snapshot.windows.iter().any(|window|
        window.resets_at_ms.is_some_and(|at| at > *at_ms && at <= now_ms)))
}

pub(super) fn limit_refresh_due(state: Option<&UsageState>, now_ms: u64, interval: Duration) -> bool {
    match state {
        Some(UsageState::Known { at_ms, .. }) => now_ms.saturating_sub(*at_ms) >= interval.as_millis() as u64
            || limit_reset_passed(state, now_ms),
        Some(UsageState::Unknown) | None => true,
    }
}

pub(super) fn start_stale_limit_probes<'a>(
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
