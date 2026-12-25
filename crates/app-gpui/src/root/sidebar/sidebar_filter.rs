//! サイドバーの絞り込み・並び順・行の名前変更。

use std::collections::{BTreeMap, BTreeSet};

use gpui::{div, prelude::*, ClickEvent, Context, Corner, SharedString, Window};
use hisyocode_core::session::Session;
use hisyocode_core::settings::sidebar_layout::ThreadSort;
use hisyocode_core::threads::{ThreadKey, ThreadMeta};

use super::{input_field, Focus, InputField, RootView};
use crate::session_list::{self, RowStatus};
use crate::theme::{self, Theme};
use crate::ui::{self, ButtonVariant, Icon};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterStatus {
    Running,
    Attention,
    Idle,
}

impl FilterStatus {
    const ALL: [Self; 3] = [Self::Running, Self::Attention, Self::Idle];

    fn label(self, lang: hisyocode_core::ui_prefs::UiLanguage) -> &'static str {
        let ja = match self {
            Self::Running => RowStatus::Running.label(),
            Self::Attention => RowStatus::Attention(session_list::AttentionReason::Failure).label(),
            Self::Idle => RowStatus::Completed.label(),
        };
        hisyocode_core::i18n::ui_label(lang, ja)
    }

    fn matches(self, status: RowStatus) -> bool {
        matches!(
            (self, status),
            (Self::Running, RowStatus::Running)
                | (Self::Attention, RowStatus::Attention(_))
                | (Self::Idle, RowStatus::Completed)
        )
    }
}

/// 一覧を絞る条件。空なら全部出す。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SidebarFilter {
    pub text: String,
    pub project: Option<String>,
    pub agent: Option<String>,
    pub host: Option<String>,
    pub status: Option<FilterStatus>,
    pub label: Option<String>,
    pub unread_only: bool,
    pub(in crate::root) switch_hidden: BTreeSet<ThreadKey>,
    pub(in crate::root) switch_rows: BTreeMap<ThreadKey, (String, RowStatus)>,
}

/// スレッドのキーから、所属する PC を返す。ローカルは `local`。
pub(crate) fn host_of(key: &ThreadKey) -> &str {
    let Some(remote) = key.0.strip_prefix('@') else { return "local"; };
    if let Some(ssh) = remote.strip_prefix("ssh:") {
        if let Some((alias, port_and_thread)) = ssh.split_once(':') {
            if let Some((port, _)) = port_and_thread.split_once(':') {
                if hisyocode_core::remote::ssh_config::valid_alias(alias) && port.parse::<u16>().is_ok() {
                    return &remote[..4 + alias.len() + 1 + port.len()];
                }
            }
        }
    }
    if let Some((scheme, authority_and_thread)) = remote.split_once("://") {
        if matches!(scheme, "http" | "https") {
            let authority_start = scheme.len() + 3;
            let bracket_end = authority_and_thread.strip_prefix('[')
                .and_then(|ipv6| ipv6.find(']').map(|end| end + 2)).unwrap_or(0);
            let authority = &authority_and_thread[bracket_end..];
            if let Some((host, port_or_thread)) = authority.split_once(':') {
                let host_end = authority_start + bracket_end + host.len();
                if let Some((port, _)) = port_or_thread.split_once(':') {
                    if port.parse::<u16>().is_ok() {
                        return &remote[..host_end + 1 + port.len()];
                    }
                }
                return &remote[..host_end];
            }
        }
    }
    remote.split_once(':').map_or("local", |(host, _)| host)
}

impl SidebarFilter {
    pub fn is_active(&self) -> bool {
        !self.switch_hidden.is_empty() || self.has_filters()
    }

    fn has_filters(&self) -> bool {
        !self.text.trim().is_empty()
            || self.project.is_some()
            || self.agent.is_some()
            || self.host.is_some()
            || self.status.is_some()
            || self.label.is_some()
            || self.unread_only
    }

    pub(in crate::root) fn hide_provider_segments(&self, layout: &mut super::SidebarLayout) {
        crate::sidebar::hide_provider_segments(&self.switch_hidden, &mut layout.0, &mut layout.1, &mut layout.2);
    }

    pub(in crate::root) fn switch_status(&self, key: &ThreadKey) -> Option<RowStatus> {
        self.switch_rows.get(key).map(|(_, status)| *status)
    }

    pub(in crate::root) fn switch_provider(&self, key: &ThreadKey) -> Option<&str> {
        self.switch_rows.get(key).map(|(provider, _)| provider.as_str())
    }

    pub fn matches(&self, key: &ThreadKey, session: Option<&Session>, meta: Option<&ThreadMeta>, status: RowStatus) -> bool {
        if self.switch_hidden.contains(key) {
            return false;
        }
        let status = self.switch_status(key).unwrap_or(status);
        if self.host.as_deref().is_some_and(|host| host != host_of(key)) {
            return false;
        }
        if self.status.is_some_and(|wanted| !wanted.matches(status)) {
            return false;
        }
        if self.label.as_deref().is_some_and(|label| !meta.is_some_and(|meta| meta.labels.iter().any(|item| item == label))) {
            return false;
        }
        let project = session.map(hisyocode_core::threads::project_label);
        if self.project.as_deref().is_some_and(|wanted| project.as_deref() != Some(wanted)) {
            return false;
        }
        let agent = self.switch_provider(key).or_else(|| session.map(|session| session.agent.runtime_name()));
        if self.agent.as_deref().is_some_and(|wanted| agent != Some(wanted)) {
            return false;
        }
        let text = self.text.trim().to_lowercase();
        if text.is_empty() {
            return true;
        }
        let title = meta.and_then(|meta| meta.title.as_deref()).or_else(|| session.and_then(|session| session.title.as_deref()));
        title.into_iter().map(str::to_owned)
            .chain(meta.into_iter().flat_map(|meta| meta.labels.iter().cloned()))
            .chain(project)
            .chain(agent.map(|agent| crate::live::provider_label(agent).to_owned()))
            .any(|field| field.to_lowercase().contains(&text))
    }
}

/// 行の名前をその場で書き換えている状態。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadRename {
    pub key: ThreadKey,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidebarMenu {
    Filter,
    Sort,
}

impl RootView {
    pub(crate) fn set_sidebar_filter_text(&mut self, text: String) {
        self.sidebar_filter.text = text;
    }

    pub(crate) fn clear_sidebar_filter(&mut self) {
        self.sidebar_filter = SidebarFilter {
            switch_hidden: std::mem::take(&mut self.sidebar_filter.switch_hidden),
            switch_rows: std::mem::take(&mut self.sidebar_filter.switch_rows),
            ..SidebarFilter::default()
        };
        self.sidebar_menu = None;
    }

    pub(crate) fn set_thread_sort(&mut self, sort: ThreadSort) -> Result<(), String> {
        self.fill.sidebar.sort = sort;
        self.sidebar.sort = sort;
        self.sidebar_menu = None;
        let base = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        hisyocode_core::settings::sidebar_layout::save_sort(&base, sort)
    }

    /// 絞り込みの選択肢。いまのスレッドから集める。
    fn sidebar_filter_choices(&self) -> FilterChoices {
        let mut choices = FilterChoices::default();
        let mut hosts = BTreeSet::new();
        let mut note = |key: &ThreadKey, session: Option<&Session>| {
            hosts.insert(host_of(key).to_owned());
            if let Some(session) = session {
                choices.projects.insert(hisyocode_core::threads::project_label(session));
                choices.agents.insert(self.sidebar_filter.switch_provider(key).unwrap_or_else(|| session.agent.runtime_name()).to_owned());
            }
        };
        for session in &self.list.sessions {
            let key = ThreadKey::of(session);
            if !self.sidebar_filter.switch_hidden.contains(&key)
                && !hisyocode_core::threads::is_deleted(self.sidebar.store.threads.get(&key)) {
                note(&key, Some(session));
            }
        }
        for remote in &self.remotes {
            for thread in &remote.panel.threads {
                let key = remote.key(&thread.thread_id);
                note(&key, remote.session_ref(&thread.thread_id).as_deref());
            }
        }
        for meta in self.sidebar.store.threads.values() {
            choices.labels.extend(meta.labels.iter().cloned());
        }
        choices.hosts = hosts.into_iter().map(|id| {
            let name = if id == "local" {
                "この PC".to_owned()
            } else {
                self.remotes.iter().find(|remote| remote.remote.id == id)
                    .map_or_else(|| id.clone(), |remote| remote.remote.name.clone())
            };
            (id, name)
        }).collect();
        choices
    }

    /// 行のクリック。Ctrl/Cmd で飛び飛びに、Shift で範囲に選び、ダブルクリックで名前を書き換える。
    pub(crate) fn click_thread_row(&mut self, key: &ThreadKey, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.modifiers();
        if modifiers.secondary() {
            if self.marked.is_empty() {
                self.marked.extend(self.selected_key());
            }
            if let Some(index) = self.marked.iter().position(|marked| marked == key) {
                self.marked.remove(index);
            } else {
                self.marked.push(key.clone());
            }
            self.focus = Focus::List;
            return;
        }
        if modifiers.shift {
            let keys = self.visible_sidebar_keys();
            let anchor = self.selected_key().and_then(|selected| keys.iter().position(|row| row == &selected));
            let target = keys.iter().position(|row| row == key);
            if let (Some(anchor), Some(target)) = (anchor, target) {
                self.marked = keys[anchor.min(target)..=anchor.max(target)].to_vec();
                self.select_key(key);
                self.focus = Focus::List;
                return;
            }
        }
        self.marked.clear();
        if self.thread_rename.as_ref().is_some_and(|rename| &rename.key == key) {
            return;
        }
        if event.click_count() == 1 {
            self.select_sidebar_conversation(key);
            return;
        }
        self.select_key(key);
        self.focus = Focus::List;
        if event.click_count() == 2 {
            self.last_error = self.begin_thread_rename().err();
            self.ensure_focus(cx).focus(window);
        }
    }

    pub(crate) fn begin_thread_rename(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or("未選択")?;
        let session = self.sidebar_session(&key).ok_or("スレッドが見つかりません")?;
        let text = self.presented_title(session).to_owned();
        self.thread_rename = Some(ThreadRename { key, text });
        self.focus = Focus::ThreadRename;
        Ok(())
    }

    pub(crate) fn commit_thread_rename(&mut self) -> Result<(), String> {
        let Some(rename) = self.thread_rename.take() else { return Ok(()) };
        self.focus = Focus::List;
        if self.selected_key().as_ref() != Some(&rename.key) {
            return Ok(());
        }
        self.rename_selected(rename.text)
    }

    pub(crate) fn cancel_thread_rename(&mut self) {
        if self.thread_rename.take().is_some() {
            self.focus = Focus::List;
        }
    }

    pub(crate) fn sidebar_rename_row(&self, key: &ThreadKey, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let rename = self.thread_rename.as_ref().filter(|rename| &rename.key == key && self.focus == Focus::ThreadRename)?;
        let theme = Theme::current();
        Some(ui::input_shell("thread-rename", true, true, theme)
            .flex_1().min_w_0().px(theme::SP_1_5)
            .text_size(theme::TEXT_SM)
            .debug_selector(|| "thread-rename".into())
            .child(input_field(&self.text_input, InputField::ThreadRename, &rename.text, "タイトル", cx))
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.stop_propagation()))
            .into_any_element())
    }

    pub(crate) fn render_sidebar_toolbar(&self, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let filter = &self.sidebar_filter;
        let active = filter.has_filters();
        let menu = self.sidebar_menu;
        let focused = self.focus == Focus::SidebarFilter;
        let choices = (menu == Some(SidebarMenu::Filter)).then(|| self.sidebar_filter_choices());
        let chips = self.sidebar_filter_chips();
        let on_filter = cx.listener(|root, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            root.sidebar_menu = (root.sidebar_menu != Some(SidebarMenu::Filter)).then_some(SidebarMenu::Filter);
            cx.notify();
        });
        let on_sort = cx.listener(|root, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            root.sidebar_menu = (root.sidebar_menu != Some(SidebarMenu::Sort)).then_some(SidebarMenu::Sort);
            cx.notify();
        });
        let filter_button = ui::trigger_icon_button(
            "sidebar-filter-menu", Icon::ListFilter, self.label("絞り込み"),
            menu == Some(SidebarMenu::Filter) || filter.project.is_some() || filter.agent.is_some()
                || filter.host.is_some() || filter.status.is_some() || filter.label.is_some() || filter.unread_only,
            theme,
        )
            .debug_selector(|| "sidebar-filter-menu".into())
            .relative()
            .on_click(on_filter)
            .when_some(choices, |button, choices| button.child(ui::trigger_popover(
                Corner::TopLeft,
                self.sidebar_filter_menu(choices, theme, cx),
                None,
            )));
        let sort_button = ui::trigger_icon_button(
            "sidebar-sort-menu", Icon::ArrowUpDown, hisyocode_core::i18n::ui_label(self.fill.prefs.language, self.fill.sidebar.sort.label()),
            menu == Some(SidebarMenu::Sort), theme,
        )
            .debug_selector(|| "sidebar-sort-menu".into())
            .relative()
            .on_click(on_sort)
            .when(menu == Some(SidebarMenu::Sort), |button| button.child(ui::trigger_popover(
                Corner::TopRight,
                ui::popover_surface(theme).id("sidebar-sort-popover")
                    .w(theme::MENU_W_MIN).p(theme::SP_1).flex().flex_col()
                    .children(ThreadSort::ALL.into_iter().map(|sort| {
                        ui::menu_row(
                            SharedString::from(format!("sidebar-sort-{sort:?}")), None, hisyocode_core::i18n::ui_label(self.fill.prefs.language, sort.label()),
                            self.fill.sidebar.sort == sort, true, theme,
                        )
                            .debug_selector(move || format!("sidebar-sort-{sort:?}"))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                root.last_error = root.set_thread_sort(sort).err();
                                cx.notify();
                            }))
                    })),
                None,
            )));
        div().flex().flex_col().flex_shrink_0().gap(theme::SP_1).px(theme::SP_2).pt(theme::SP_2)
            .child(div().flex().items_center().gap(theme::SP_1)
                .child(filter_button)
                .child(
                    ui::input_shell("sidebar-filter-field", focused, true, theme)
                        .flex_1().min_w_0().h(theme::CONTROL_SM_H).flex().items_center()
                        .px(theme::SP_1_5).text_size(theme::TEXT_XS)
                        .debug_selector(|| "sidebar-filter-field".into())
                        .child(input_field(&self.text_input, InputField::SidebarFilter, &filter.text, self.label("絞り込み"), cx))
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.focus = Focus::SidebarFilter;
                            root.sidebar_menu = None;
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })),
                )
                .when(active, |row| row.child(
                    ui::icon_close_button("sidebar-filter-clear", self.label("絞り込みを解除"), theme)
                        .debug_selector(|| "sidebar-filter-clear".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.clear_sidebar_filter();
                            if root.focus == Focus::SidebarFilter {
                                root.ensure_focus(cx).focus(window);
                            }
                            cx.notify();
                        })),
                ))
                .child(sort_button))
            .when(!chips.is_empty(), |column| column.child(
                div().flex().flex_wrap().gap(theme::SP_1).children(chips.into_iter().enumerate().map(|(index, (label, clear))| {
                    ui::compact_button(("sidebar-filter-chip", index), label, ButtonVariant::Secondary, false, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            clear(&mut root.sidebar_filter);
                            cx.notify();
                        }))
                })),
            ))
    }

    /// 条件ごとの札。押すとその条件だけ外れる。
    fn sidebar_filter_chips(&self) -> Vec<(String, fn(&mut SidebarFilter))> {
        let filter = &self.sidebar_filter;
        let mut chips: Vec<(String, fn(&mut SidebarFilter))> = Vec::new();
        if let Some(project) = &filter.project {
            chips.push((project.clone(), |filter| filter.project = None));
        }
        if let Some(agent) = &filter.agent {
            chips.push((crate::live::provider_label(agent).to_owned(), |filter| filter.agent = None));
        }
        if let Some(host) = &filter.host {
            let name = if host == "local" {
                "この PC".to_owned()
            } else {
                self.remotes.iter().find(|remote| &remote.remote.id == host)
                    .map_or_else(|| host.clone(), |remote| remote.remote.name.clone())
            };
            chips.push((name, |filter| filter.host = None));
        }
        if let Some(status) = filter.status {
            chips.push((status.label(self.fill.prefs.language).to_owned(), |filter| filter.status = None));
        }
        if let Some(label) = &filter.label {
            chips.push((label.clone(), |filter| filter.label = None));
        }
        if filter.unread_only {
            chips.push(("未読".into(), |filter| filter.unread_only = false));
        }
        chips
    }

    fn sidebar_filter_menu(&self, choices: FilterChoices, theme: Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let filter = &self.sidebar_filter;
        let group = |title: &'static str| ui::section_heading(self.label(title), theme).px(theme::SP_2).pt(theme::SP_2);
        let row = |id: String, label: String, selected: bool, apply: Box<dyn Fn(&mut SidebarFilter) + 'static>| {
            ui::menu_row(SharedString::from(id.clone()), None, label, selected, true, theme)
                .debug_selector(move || id.clone())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    apply(&mut root.sidebar_filter);
                    root.sidebar_menu = None;
                    cx.notify();
                }))
        };
        let mut surface = ui::popover_surface(theme).id("sidebar-filter-popover")
            .w(theme::MENU_W_MIN).p(theme::SP_1).flex().flex_col().overflow_y_scroll();
        if !choices.projects.is_empty() {
            surface = surface.child(group("フォルダ")).children(choices.projects.into_iter().map(|name| {
                let selected = filter.project.as_deref() == Some(name.as_str());
                let value = name.clone();
                row(format!("filter-project-{name}"), name, selected,
                    Box::new(move |filter| filter.project = (filter.project.as_deref() != Some(value.as_str())).then(|| value.clone())))
            }));
        }
        if !choices.agents.is_empty() {
            surface = surface.child(group("AI")).children(choices.agents.into_iter().map(|id| {
                let selected = filter.agent.as_deref() == Some(id.as_str());
                let value = id.clone();
                row(format!("filter-agent-{id}"), crate::live::provider_label(&id).to_owned(), selected,
                    Box::new(move |filter| filter.agent = (filter.agent.as_deref() != Some(value.as_str())).then(|| value.clone())))
            }));
        }
        if choices.hosts.len() > 1 {
            surface = surface.child(group(self.label("PC"))).children(choices.hosts.into_iter().map(|(id, name)| {
                let selected = filter.host.as_deref() == Some(id.as_str());
                let value = id.clone();
                row(format!("filter-host-{id}"), name, selected,
                    Box::new(move |filter| filter.host = (filter.host.as_deref() != Some(value.as_str())).then(|| value.clone())))
            }));
        }
        surface = surface.child(group(self.label("状態"))).child(row("filter-unread".into(), self.label("未読のみ").to_owned(), filter.unread_only, Box::new(|filter| filter.unread_only = !filter.unread_only))).children(FilterStatus::ALL.into_iter().map(|status| {
            row(format!("filter-status-{status:?}"), status.label(self.fill.prefs.language).to_owned(), filter.status == Some(status),
                Box::new(move |filter| filter.status = (filter.status != Some(status)).then_some(status)))
        }));
        if !choices.labels.is_empty() {
            surface = surface.child(group(self.label("ラベル"))).children(choices.labels.into_iter().map(|name| {
                let selected = filter.label.as_deref() == Some(name.as_str());
                let value = name.clone();
                row(format!("filter-label-{name}"), name, selected,
                    Box::new(move |filter| filter.label = (filter.label.as_deref() != Some(value.as_str())).then(|| value.clone())))
            }));
        }
        surface
    }
}

#[derive(Default)]
struct FilterChoices {
    projects: BTreeSet<String>,
    agents: BTreeSet<String>,
    hosts: Vec<(String, String)>,
    labels: BTreeSet<String>,
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_filter_distinguishes_ssh_pcs_and_preserves_legacy_ids() {
        for (first, second) in [
            ("ssh-lab-17475", "ssh-desk-17475"),
            ("ssh:lab:17475", "ssh:desk:17475"),
            ("ssh:lab:17475", "ssh:lab:17476"),
            ("http://[::1]:17475", "https://lan.example:17475"),
        ] {
            let key = |host| ThreadKey(format!("@{host}:provider:thread"));
            let filter = SidebarFilter { host: Some(first.into()), ..SidebarFilter::default() };
            assert_eq!(host_of(&key(first)), first);
            assert_eq!(host_of(&key(second)), second);
            assert!(filter.matches(&key(first), None, None, RowStatus::Completed));
            assert!(!filter.matches(&key(second), None, None, RowStatus::Completed));
        }
    }
}
