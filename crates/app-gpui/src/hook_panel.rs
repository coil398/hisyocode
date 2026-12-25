use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    path::Path,
};

use gpui::{
    div, list, prelude::*, px, rgb, AnyElement, ClickEvent, Context, Div, FontWeight, SharedString,
    Stateful,
};
use hisyocode_core::{
    agent::{
        location::{unc_linux, Location},
        HookStatus,
    },
    session::{HookRun, TurnItem},
    session_hooks::{self, ConfiguredHook, Filesystem, Hook, Provider, Scope},
    sys::local_utc_offset,
};

use super::{expandable_panel_row, panel_row_text, prompt_heading, RootView};
use crate::root::{SelectableText, TextRegion};
use crate::{
    theme::{self, font_mono, single_line, tooltip, Theme, R_SM, TEXT_MICRO, TEXT_XS},
    ui::{self, ButtonVariant},
};

pub(super) struct HookRow {
    pub(super) hook: Hook,
    count: usize,
    source: String,
    command: CommandPreview,
    inline_json: Option<String>,
    description: Option<String>,
}

struct CommandPreview {
    before: String,
    path: Option<String>,
    after: String,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Disclosure {
    Provider(Provider),
    Event(Provider, String),
    Details(usize),
    Firings(usize),
}

pub(super) fn prepare_rows(
    hooks: Vec<Hook>,
    filesystem: &Filesystem,
    location: &Location,
    cwd: Option<&Path>,
) -> Vec<HookRow> {
    prepare_configured_rows(
        session_hooks::describe_hooks(hooks, filesystem, location, cwd),
        filesystem.home(),
    )
}

pub(super) fn prepare_configured_rows(hooks: Vec<ConfiguredHook>, home: &Path) -> Vec<HookRow> {
    merge_entries(hooks)
        .into_iter()
        .map(|(ConfiguredHook { hook, description }, count)| {
            let source = path_label(&hook.source, home);
            let inline_json = hook.inline_json();
            let command = if let Some((range, path)) = hook.script_word() {
                let label = path
                    .strip_prefix("$HOME/")
                    .or_else(|| path.strip_prefix("${HOME}/"))
                    .map_or_else(
                        || path_label(Path::new(&path), home),
                        |suffix| format!("~/{suffix}"),
                    );
                let label = if path == label {
                    hook.action[range.clone()].to_owned()
                } else {
                    label
                };
                CommandPreview {
                    before: hook.action[..range.start].to_owned(),
                    path: Some(label),
                    after: hook.action[range.end..]
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                }
            } else {
                let before = if let Some(json) = inline_json.as_ref() {
                    echo_preview(&hook.action, json)
                } else {
                    hook.action.lines().next().unwrap_or_default().to_owned()
                };
                CommandPreview {
                    before,
                    path: None,
                    after: String::new(),
                }
            };
            let inline_json = inline_json.and_then(|json| serde_json::to_string_pretty(&json).ok());
            HookRow {
                hook,
                count,
                source,
                command,
                inline_json,
                description,
            }
        })
        .collect()
}

fn merge_entries(hooks: Vec<ConfiguredHook>) -> Vec<(ConfiguredHook, usize)> {
    let mut counts = HashMap::new();
    for (index, ConfiguredHook { hook, description }) in hooks.into_iter().enumerate() {
        counts
            .entry(hook)
            .and_modify(|(_, count, _)| *count += 1)
            .or_insert((index, 1, description));
    }
    let mut entries: Vec<_> = counts
        .into_iter()
        .map(|(hook, (index, count, description))| (index, ConfiguredHook { hook, description }, count))
        .collect();
    entries.sort_unstable_by_key(|(index, _, _)| *index);
    entries
        .into_iter()
        .map(|(_, hook, count)| (hook, count))
        .collect()
}

fn normalized_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    unc_linux(&raw).map_or_else(
        || {
            if cfg!(windows) || session_hooks::is_windows_path(&raw) {
                raw.replace('\\', "/")
            } else {
                raw.into_owned()
            }
        },
        |(_, linux)| linux,
    )
}

fn path_label(path: &Path, home: &Path) -> String {
    let path = normalized_path(path);
    let home = normalized_path(home);
    if !home.is_empty() {
        if path == home {
            return "~".into();
        }
        if let Some(suffix) = path
            .strip_prefix(home.trim_end_matches('/'))
            .filter(|s| s.starts_with('/'))
        {
            return format!("~{suffix}");
        }
    }
    path
}

fn echo_preview(command: &str, json: &serde_json::Value) -> String {
    let output = json.get("hookSpecificOutput").unwrap_or(json);
    let decision = output.get("decision").or_else(|| json.get("decision"));
    let behavior =
        decision.and_then(|decision| decision.as_str().or(decision["behavior"].as_str()));
    let message = output["additionalContext"]
        .as_str()
        .or_else(|| decision.and_then(|decision| decision["message"].as_str()))
        .or_else(|| output["reason"].as_str())
        .or_else(|| output["systemMessage"].as_str());
    if let Some(message) = message {
        let message = message
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default();
        return behavior.map_or_else(
            || format!("echo · {message}"),
            |behavior| format!("echo · {behavior} · {message}"),
        );
    }
    if let Some(behavior) = behavior {
        return format!("echo · {behavior}");
    }
    command.lines().next().unwrap_or_default().to_owned()
}

fn event_id(event: &str) -> String {
    event.to_ascii_lowercase().replace('_', "")
}

fn event_key(event: &str) -> (u8, &str) {
    match event_id(event).as_str() {
        "workspaceopen" => (0, "WorkspaceOpen"),
        "sessionstart" => (1, "SessionStart"),
        "userpromptsubmit" | "beforesubmitprompt" | "beforeagent" => (2, "UserPromptSubmit"),
        "preinvocation" | "beforemodel" => (3, "PreInvocation"),
        "subagentstart" => (4, "SubagentStart"),
        "pretooluse"
        | "beforetool"
        | "beforeshellexecution"
        | "beforemcpexecution"
        | "beforereadfile" => (5, "PreToolUse"),
        "permissionrequest" => (6, "PermissionRequest"),
        "posttooluse"
        | "aftertool"
        | "aftershellexecution"
        | "aftermcpexecution"
        | "afterfileedit" => (7, "PostToolUse"),
        "posttoolusefailure" => (8, "PostToolUseFailure"),
        "afteragentthought" => (9, "AfterAgentThought"),
        "postinvocation" | "aftermodel" => (10, "PostInvocation"),
        "afteragentresponse" => (11, "AfterAgentResponse"),
        "stop" | "afteragent" => (12, "Stop"),
        "stopfailure" => (13, "StopFailure"),
        "subagentstop" => (14, "SubagentStop"),
        "notify" | "notification" => (15, "Notification"),
        "precompact" => (16, "PreCompact"),
        "postcompact" => (17, "PostCompact"),
        "sessionend" => (18, "SessionEnd"),
        _ => (u8::MAX, event),
    }
}

type EventGroups<'a> = BTreeMap<(u8, &'a str), Vec<(usize, &'a HookRow)>>;

fn groups(rows: &[HookRow]) -> BTreeMap<Provider, EventGroups<'_>> {
    let mut groups = BTreeMap::<Provider, EventGroups>::new();
    for (index, row) in rows.iter().enumerate() {
        groups
            .entry(row.hook.provider)
            .or_default()
            .entry(event_key(&row.hook.event))
            .or_default()
            .push((index, row));
    }
    groups
}

fn matcher_chips(matcher: &str) -> Vec<&str> {
    let chips: Vec<_> = matcher.split('|').map(str::trim).collect();
    if chips.iter().all(|chip| {
        !chip.is_empty()
            && chip
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ':'))
    }) {
        chips
    } else {
        vec![matcher]
    }
}

#[derive(Clone, Copy)]
struct Firing<'a> {
    turn: u32,
    index: usize,
    run: &'a HookRun,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HookListItem {
    Configured,
    History,
    Turn(u32),
    Run { turn: u32, index: usize },
}

#[derive(Default)]
struct HookStats<'a> {
    firings: Vec<Firing<'a>>,
    ambiguous: bool,
}

impl HookStats<'_> {
    fn last(&self) -> Option<&HookRun> {
        self.firings.first().map(|firing| firing.run)
    }

    fn count(&self) -> Option<usize> {
        (!self.ambiguous || !self.firings.is_empty()).then_some(self.firings.len())
    }
}

fn attribute_firings<'a>(
    rows: &[HookRow],
    provider: Option<Provider>,
    firings: impl IntoIterator<Item = Firing<'a>>,
) -> (Vec<HookStats<'a>>, Vec<Firing<'a>>) {
    let mut stats: Vec<_> = rows.iter().map(|_| HookStats::default()).collect();
    let mut unmatched = Vec::new();
    let mut matches = HashMap::new();
    for firing in firings {
        let run = firing.run;
        let candidates = matches
            .entry((
                run.event.as_str(),
                run.label.as_str(),
                run.source.as_deref(),
            ))
            .or_insert_with(|| matching_rows(rows, provider, run));
        if let [index] = candidates.as_slice() {
            stats[*index].firings.push(firing);
        } else {
            for &index in candidates.iter() {
                stats[index].ambiguous = true;
            }
            unmatched.push(firing);
        }
    }
    for stat in &mut stats {
        if stat.firings.iter().all(|firing| firing.run.at.is_some()) {
            stat.firings
                .sort_by_key(|firing| Reverse((firing.run.at, firing.turn, firing.index)));
        } else {
            stat.firings
                .sort_by_key(|firing| Reverse((firing.turn, firing.index)));
        }
    }
    (stats, unmatched)
}

fn matching_rows(rows: &[HookRow], provider: Option<Provider>, run: &HookRun) -> Vec<usize> {
    let event = event_id(&run.event);
    let source = run
        .source
        .as_deref()
        .or_else(|| {
            let path = Path::new(&run.label);
            (provider == Some(Provider::Codex)
                && (path.is_absolute()
                    || run.label.starts_with('/')
                    || unc_linux(&run.label).is_some()))
            .then_some(path)
        })
        .map(normalized_path);
    let detail = run
        .label
        .split_once(':')
        .filter(|(prefix, _)| event_id(prefix) == event)
        .map(|(_, detail)| detail.trim())
        .filter(|detail| !detail.is_empty());
    let candidates: Vec<_> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            let hook = &row.hook;
            Some(hook.provider) == provider
                && event_id(&hook.event) == event
                && source
                    .as_ref()
                    .is_none_or(|source| normalized_path(&hook.source) == *source)
        })
        .collect();
    let action_matches =
        |hook: &Hook| run.label == hook.action || detail == Some(hook.action.as_str());
    let exact_action = candidates.iter().any(|(_, row)| action_matches(&row.hook));
    candidates
        .into_iter()
        .filter_map(|(index, row)| {
            let matches = if exact_action {
                action_matches(&row.hook)
            } else {
                detail.is_none_or(|detail| row.hook.matches_tool(detail))
            };
            matches.then_some(index)
        })
        .collect()
}

impl RootView {
    pub(super) fn render_hooks_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let panel = &self.right_panel.hooks;
        let (_, unmatched) = self.hook_data();
        let thread = self.displayed_key();
        let mut items = vec![HookListItem::Configured];
        if thread.is_some() && !unmatched.is_empty() {
            items.push(HookListItem::History);
            let mut previous_turn = None;
            for firing in &unmatched {
                if previous_turn != Some(firing.turn) {
                    items.push(HookListItem::Turn(firing.turn));
                    previous_turn = Some(firing.turn);
                }
                items.push(HookListItem::Run { turn: firing.turn, index: firing.index });
            }
        }
        panel.sync_list(items, thread);
        let items = list(panel.list.clone(), cx.processor(move |root, index, _, cx| {
            let panel = &root.right_panel.hooks;
            let Some(item) = panel.list_items.borrow().get(index).cloned() else {
                return div().into_any_element();
            };
            let content = match item {
                HookListItem::Configured => {
                    let (stats, _) = root.hook_data();
                    root.render_configured_hooks(&stats, theme, cx).into_any_element()
                }
                HookListItem::History => ui::section_heading("実行履歴", theme).into_any_element(),
                HookListItem::Turn(turn) => prompt_heading(
                    "hook-turn",
                    format!("ターン {}", turn + 1),
                    theme,
                ).into_any_element(),
                HookListItem::Run { turn, index } => {
                    let firing = root.panel_turns().find_map(|(candidate, items)| {
                        if candidate.index != turn {
                            return None;
                        }
                        items.iter().filter_map(|item| match item {
                            TurnItem::Hook(run) => Some(run),
                            _ => None,
                        }).nth(index).map(|run| Firing { turn, index, run })
                    });
                    firing.and_then(|firing| root.displayed_key().map(|thread| {
                        run_row(firing, &thread, true, root, theme, cx).into_any_element()
                    })).unwrap_or_else(|| div().into_any_element())
                }
            };
            div()
                .when(index > 0, |item| item.pt(theme::SP_2))
                .child(content)
                .into_any_element()
        })).flex_1().min_h_0();
        div()
            .id("session-hooks")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .pt_2()
            .px(theme::SP_3)
            .pb(theme::SP_2)
            .child(items)
            .into_any_element()
    }

    fn hook_data(&self) -> (Vec<HookStats<'_>>, Vec<Firing<'_>>) {
        let provider = self
            .panel_session()
            .and_then(|session| Provider::for_agent(&session.agent));
        let firings = self.panel_turns().rev().flat_map(|(turn, items)| {
            let mut firings: Vec<_> = items
                .iter()
                .filter_map(|item| match item {
                    TurnItem::Hook(run) => Some(run),
                    _ => None,
                })
                .enumerate()
                .map(|(index, run)| Firing {
                    turn: turn.index,
                    index,
                    run,
                })
                .collect();
            firings.sort_by_key(|firing| Reverse((firing.run.at, firing.index)));
            firings
        });
        attribute_firings(&self.right_panel.hooks.rows, provider, firings)
    }

    fn render_configured_hooks(
        &self,
        stats: &[HookStats<'_>],
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let panel = &self.right_panel.hooks;
        let rows = &panel.rows;
        let lang = self.fill.prefs.language;
        let mut configured = div().flex().flex_col().gap_2();
        let mut actions = div().flex().flex_wrap().gap_1().child(
            ui::button_shell("hook-open-bundles", ui::ButtonVariant::Ghost, false, true, theme)
                .child(hisyocode_core::i18n::ui_label(lang, "スキルとフックをまとめて入れる"))
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.activate_from_button(crate::bundle_settings::COMMAND, window, cx);
                })),
        );
        if self.provider_config_query().is_some() {
            if self.provider_config_hook_provider().is_some_and(|provider| provider != Provider::Antigravity) {
                actions = actions.child(crate::root::command_button(cx, "hooks.edit", self.label("フックを編集"), theme));
                configured = configured.child(actions);
            } else {
                configured = configured.child(actions).child(super::panel_message(self.label("この AI のフックは画面から編集できません"), theme));
            }
        } else {
            configured = configured.child(actions);
        }
        if panel.error {
            configured = configured.child(super::panel_message("フックを読めません", theme));
        } else if self.history_hooks_loading() {
            configured = configured.child(super::panel_message(self.label("読み込み中"), theme));
        }
        let provider_groups = groups(rows);
        let multiple_providers = provider_groups.len() > 1;
        for (provider, events) in provider_groups {
            let (logo, name) = match provider {
                Provider::Claude => ("claude", "Claude"),
                Provider::Codex => ("codex", "Codex"),
                Provider::Cursor => ("cursor", "Cursor"),
                Provider::Antigravity => ("antigravity", "Antigravity"),
            };
            let key = Disclosure::Provider(provider);
            let open = !panel.toggled.contains(&key);
            let count: usize = events.values().flatten().map(|(_, row)| row.count).sum();
            let mut group = div()
                .id(("hook-provider", provider as usize))
                .debug_selector(|| "hook-provider".into())
                .flex()
                .flex_col()
                .flex_shrink_0()
                .min_w_0()
                .when(multiple_providers, |group| {
                    group
                        .rounded(R_SM)
                        .border_1()
                        .border_color(rgb(theme.line))
                        .bg(rgb(theme.card))
                        .child(
                            disclosure("hook-provider-toggle", key, open, theme, cx)
                                .children(ui::provider_logo(logo, px(14.)))
                                .child(single_line(name).flex_1().text_color(rgb(theme.fg[0])))
                                .child(ui::kbd_badge(count.to_string(), theme)),
                        )
                });
            if open || !multiple_providers {
                for ((_, event), event_rows) in events {
                    let key = Disclosure::Event(provider, event.to_owned());
                    let open = !panel.toggled.contains(&key);
                    let count: usize = event_rows.iter().map(|(_, row)| row.count).sum();
                    let section = div()
                        .id(SharedString::from(event.to_owned()))
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .mx_2()
                        .mb_1()
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .child(
                            disclosure("hook-event-toggle", key, open, theme, cx)
                                .child(
                                    single_line(event.to_owned())
                                        .flex_1()
                                        .font_family(font_mono()),
                                )
                                .child(ui::kbd_badge(count.to_string(), theme)),
                        )
                        .when(open, |section| {
                            section.children(event_rows.into_iter().map(|(index, row)| {
                                self.render_hook_row(
                                    index,
                                    row,
                                    &stats[index],
                                    theme,
                                    cx,
                                )
                            }))
                        });
                    group = group.child(section);
                }
            }
            configured = configured.child(group);
        }
        configured
    }

    fn render_hook_row(
        &self,
        index: usize,
        row: &HookRow,
        stats: &HookStats,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let hook = &row.hook;
        let (scope, plugin_id) = match &hook.scope {
            Scope::User => (None, None),
            Scope::Project => (Some("フォルダの設定"), None),
            Scope::Plugin(name) => {
                let display = name.split_once('@').map_or(name.as_str(), |(name, _)| name);
                (Some(display), Some(name.clone()))
            }
            Scope::Managed => (Some("管理"), None),
        };
        let key = Disclosure::Details(index);
        let open = self.right_panel.hooks.toggled.contains(&key);
        let mut badges = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap_1()
            .min_w_0()
            .children(
                hook.matcher
                    .as_deref()
                    .into_iter()
                    .flat_map(matcher_chips)
                    .map(|matcher| ui::kbd_badge(matcher.to_owned(), theme)),
            )
            .when_some(scope, |badges, scope| badges.child(
                ui::kbd_badge(scope.to_owned(), theme)
                    .id("hook-scope")
                    .when_some(plugin_id, |badge, id| badge.tooltip(tooltip(id))),
            ))
            .when(row.count > 1, |badges| {
                badges.child(ui::kbd_badge(format!("×{}", row.count), theme))
            });
        if let Some(timeout) = &hook.timeout {
            badges = badges.child(ui::kbd_badge(format!("上限 {timeout}秒"), theme));
        }
        let source = div()
            .id("hook-source")
            .min_w_0()
            .text_size(TEXT_MICRO)
            .font_family(font_mono())
            .text_color(rgb(theme.fg[1]))
            .child(single_line(row.source.clone()))
            .tooltip(tooltip(hook.source.to_string_lossy().into_owned()));
        let action = command_preview(&row.command, theme);
        let header = disclosure("hook-detail-toggle", key, open, theme, cx)
            .items_start()
            .py_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .min_w_0()
                    .flex_1()
                    .child(action)
                    .when(hook.matcher.as_deref().is_some_and(|matcher| !matcher.trim().is_empty())
                        || scope.is_some() || row.count > 1 || hook.timeout.is_some(),
                        |header| header.child(badges)),
            );
        let mut element = div()
            .id(("hook-row", index))
            .debug_selector(move || format!("session-hook-{index}"))
            .min_w_0()
            .flex()
            .flex_col()
            .ml_2()
            .mb_1()
            .child(header);
        if open {
            element = element.child(ui::surface_motion(
                "hook-details-motion", panel_row_text("hook-detail", theme)
                    .ml(theme::SP_4).child(source)
                    .when(!hook.event.eq_ignore_ascii_case(event_key(&hook.event).1), |details| {
                        details.child(ui::kbd_badge(hook.event.clone(), theme))
                    })
                    .when(hook.kind != "command", |details| {
                        details.child(ui::kbd_badge(hook.kind.clone(), theme))
                    })
                    .child(code_block(
                        "hook-full-command",
                        format!("hook:{index}:command"),
                        &hook.action,
                        theme,
                        cx,
                    ))
                    .when_some(row.inline_json.as_ref(), |details, json| {
                        details.child(code_block(
                            "hook-json",
                            format!("hook:{index}:json"),
                            json,
                            theme,
                            cx,
                        ))
                    })
                    .when_some(row.description.as_ref(), |details, description| {
                        details.child(
                            selectable_text(format!("hook:{index}:description"), description, false, cx)
                                .text_size(TEXT_XS)
                                .text_color(rgb(theme.fg[1])),
                        )
                    }),
                theme::MOTION_BASE, px(0.),
            ));
        }
        if let Some(count) = stats.count().filter(|count| *count > 0) {
            let count = format!("実行 {count} 回");
            if let Some(last) = stats.last() {
                let key = Disclosure::Firings(index);
                let open = self.right_panel.hooks.toggled.contains(&key);
                element = element.child(
                    disclosure("hook-firings-toggle", key, open, theme, cx)
                        .ml_3()
                        .mb_1()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_x_2()
                                .min_w_0()
                                .child(count)
                                .children(run_summary(last, theme)),
                        ),
                );
                if let Some(thread) = self.displayed_key().filter(|_| open) {
                    element = element.child(
                        div().ml_5().mb_1().min_w_0().children(
                            stats
                                .firings
                                .iter()
                                .map(|firing| run_row(*firing, &thread, false, self, theme, cx)),
                        ),
                    );
                }
            } else {
                element = element.child(
                    div()
                        .ml_7()
                        .mb_1()
                        .text_size(TEXT_MICRO)
                        .text_color(rgb(theme.fg[1]))
                        .child(count),
                );
            }
        }
        element
    }
}

fn disclosure(
    id: &'static str,
    key: Disclosure,
    open: bool,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    ui::button_shell(id, ButtonVariant::Ghost, false, true, theme)
        .debug_selector(move || id.into())
        .h_auto()
        .min_w_0()
        .px_1()
        .py_0p5()
        .text_size(TEXT_XS)
        .justify_start()
        .gap_1p5()
        .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            let toggled = &mut root.right_panel.hooks.toggled;
            if !toggled.remove(&key) {
                toggled.insert(key.clone());
            }
            cx.notify();
        }))
}

fn command_preview(command: &CommandPreview, theme: Theme) -> Div {
    let mut line = div()
        .flex()
        .items_center()
        .min_w_0()
        .overflow_hidden()
        .font_family(font_mono())
        .font_weight(FontWeight::NORMAL)
        .text_size(TEXT_XS);
    if let Some(path) = &command.path {
        line = line
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(rgb(theme.fg[1]))
                    .child(command.before.clone()),
            )
            .child(
                single_line(path.clone())
                    .text_color(rgb(theme.fg[0]))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(single_line(command.after.clone()).text_color(rgb(theme.fg[1])));
    } else {
        line = line.child(single_line(command.before.clone()).text_color(rgb(theme.fg[0])));
    }
    line
}

/// ドラッグで選んでコピーできる文。行ごとに並べ、`mono` なら折り返さない。
fn selectable_text(region: String, content: &str, mono: bool, cx: &mut Context<RootView>) -> Div {
    let selection = SelectableText::new(TextRegion::Panel(region.into()), content.into(), None, cx);
    let mut column = div().flex().flex_col().min_w_0();
    let mut start = 0;
    for line in content.split('\n') {
        let span = selection.span(start..start + line.len());
        start += line.len() + 1;
        column = column.child(if mono {
            span.file_line(line, line.replace('\t', "    "), Vec::new())
        } else {
            div().min_w_0().child(crate::prose::Prose::new(line, Vec::new()).selectable(span))
        });
    }
    selection.with_context_menu(selection.wrap(column, cx), None)
}

fn code_block(
    id: &'static str,
    region: String,
    content: &str,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Div {
    div()
        .debug_selector(move || id.into())
        .min_w_0()
        .w_full()
        .rounded(R_SM)
        .bg(rgb(theme.log))
        .font_family(font_mono())
        .text_size(TEXT_XS)
        .whitespace_nowrap()
        .child(ui::HorizontalScroll::new(id, theme)
            .content(div().p_2().child(selectable_text(region, content, true, cx))))
}

fn local_clock(at: u64) -> Option<String> {
    let local_seconds =
        (i64::try_from(at / 1000).ok()? + i64::from(local_utc_offset(at)?)).rem_euclid(86400);
    let (hour, minute, second) = (
        local_seconds / 3600,
        local_seconds / 60 % 60,
        local_seconds % 60,
    );
    Some(format!("{hour:02}:{minute:02}:{second:02}"))
}

fn run_summary(run: &HookRun, theme: Theme) -> Vec<Div> {
    let status = match run.status {
        HookStatus::Running => Some(("実行中", theme.info)),
        HookStatus::Succeeded => Some(("成功", theme.success)),
        HookStatus::Blocked => Some(("ブロック", theme.danger)),
        HookStatus::Failed => Some(("失敗", theme.danger)),
        HookStatus::Stopped => Some(("中断", theme.fg[1])),
        HookStatus::Unknown => None,
    };
    let result = match (status, run.exit_code) {
        (Some((label, color)), Some(code)) => Some((format!("{label}（{code}）"), color)),
        (Some((label, color)), None) => Some((label.into(), color)),
        (None, Some(code)) => Some((format!("終了コード {code}"), theme.fg[1])),
        (None, None) => None,
    };
    let mut fields = Vec::new();
    if let Some((label, color)) = result {
        fields.push(div().text_color(rgb(color)).child(label));
    }
    if let Some(ms) = run.duration_ms {
        fields.push(div().text_color(rgb(theme.fg[1])).child(format!("{ms} ms")));
    }
    if let Some(time) = run.at.and_then(local_clock) {
        fields.push(div().text_color(rgb(theme.fg[1])).child(time));
    }
    fields
}

fn run_row(
    firing: Firing,
    thread: &hisyocode_core::threads::ThreadKey,
    show_event: bool,
    root: &RootView,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Div {
    #[cfg(test)]
    RUN_ROW_COUNT.with(|count| count.set(count.get() + 1));
    let run = firing.run;
    let key = (
        thread.clone(),
        format!("hook-run:{}:{}", firing.turn, firing.index),
    );
    let open = root.right_panel.expanded.contains(&key);
    let label_is_path = run.label.starts_with('/')
        || Path::new(&run.label).is_absolute()
        || unc_linux(&run.label).is_some();
    let heading = if show_event {
        Some(if label_is_path {
            run.event.clone()
        } else {
            run.heading()
        })
    } else if !label_is_path && !run.label.is_empty() && run.label != run.event {
        let label = run
            .label
            .strip_prefix(&run.event)
            .and_then(|detail| detail.strip_prefix(':'))
            .unwrap_or(&run.label);
        Some(label.to_owned())
    } else {
        None
    };
    let detail = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x_2()
        .min_w_0()
        .text_size(TEXT_XS)
        .when_some(heading, |row, heading| {
            row.child(single_line(heading).text_color(rgb(theme.fg[0])))
        })
        .children(run_summary(run, theme));
    let row = div()
        .debug_selector(move || {
            if show_event {
                "hook-run"
            } else {
                "hook-attributed-run"
            }
            .into()
        })
        .flex()
        .flex_col()
        .flex_shrink_0()
        .min_w_0();
    if run.output.is_empty() {
        return row.child(div().px_2().py_1().child(detail));
    }
    let button = ui::button_shell(
        SharedString::from(key.1.clone()),
        ButtonVariant::Ghost,
        false,
        true,
        theme,
    )
    .debug_selector(|| "hook-run-toggle".into())
    .w_full()
    .h_auto()
    .min_w_0()
    .justify_start()
    .gap_1()
    .px_1()
    .py_1()
    .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
    .child(detail);
    let output_region = format!("{}:output", key.1);
    row.child(expandable_panel_row(button, key, cx))
        .when(open, |row| {
            row.child(
                panel_row_text("hook-run-output", theme).child(selectable_text(
                    output_region,
                    &run.output,
                    false,
                    cx,
                )),
            )
        })
}

#[cfg(test)]
thread_local! {
    static RUN_ROW_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::{right_panel::PanelTab, tests::session};
    use std::cell::Cell;
    use hisyocode_core::{
        session::{AgentKind, TurnStatus},
        session_hooks::Filesystems,
    };

    fn hook(provider: Provider, event: &str, action: &str) -> Hook {
        Hook {
            provider,
            scope: Scope::User,
            event: event.into(),
            matcher: None,
            action: action.into(),
            source: "/home/me/.claude/settings.json".into(),
            kind: "command".into(),
            timeout: None,
        }
    }

    #[test]
    fn groups_providers_and_maps_events_in_lifecycle_order() {
        use Provider::{Antigravity, Claude, Codex, Cursor};
        let filesystem = Filesystems::default()
            .resolve("/home/me".into(), &Location::Native)
            .unwrap();
        let rows = prepare_rows(
            [
                (Cursor, "sessionEnd"),
                (Claude, "Stop"),
                (Codex, "SessionStart"),
                (Cursor, "beforeShellExecution"),
                (Claude, "PermissionRequest"),
                (Claude, "UserPromptSubmit"),
                (Claude, "PreCompact"),
                (Claude, "PreToolUse"),
                (Claude, "PostToolUse"),
                (Cursor, "preToolUse"),
                (Cursor, "beforesubmitprompt"),
                (Antigravity, "PostInvocation"),
                (Antigravity, "PreInvocation"),
                (Claude, "SubagentStop"),
                (Claude, "SessionStart"),
            ]
            .into_iter()
            .map(|(provider, event)| hook(provider, event, "run"))
            .collect(),
            &filesystem,
            &Location::Native,
            None,
        );
        let grouped = groups(&rows);
        assert_eq!(
            grouped.keys().copied().collect::<Vec<_>>(),
            [Claude, Codex, Cursor, Antigravity]
        );
        let names = |provider| {
            grouped[&provider]
                .keys()
                .map(|(_, name)| *name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(Claude),
            [
                "SessionStart",
                "UserPromptSubmit",
                "PreToolUse",
                "PermissionRequest",
                "PostToolUse",
                "Stop",
                "SubagentStop",
                "PreCompact"
            ]
        );
        assert_eq!(
            names(Cursor),
            ["UserPromptSubmit", "PreToolUse", "SessionEnd"]
        );
        assert_eq!(grouped[&Cursor][&event_key("PreToolUse")].len(), 2);
        assert_eq!(names(Antigravity), ["PreInvocation", "PostInvocation"]);
    }

    #[test]
    fn merges_identical_entries_and_preserves_distinct_settings() {
        let mut original = hook(Provider::Claude, "PreToolUse", "bash ./guard.sh");
        original.matcher = Some("Edit|Write|MultiEdit".into());
        let mut other_command = original.clone();
        other_command.action.push_str(" --strict");
        let mut other_source = original.clone();
        other_source.source = "/repo/.claude/settings.json".into();
        let mut other_timeout = original.clone();
        other_timeout.timeout = Some(3.into());
        let mut other_matcher = original.clone();
        other_matcher.matcher = Some("Write".into());
        assert_eq!(
            merge_entries([
                original.clone(),
                other_command.clone(),
                original.clone(),
                other_source.clone(),
                original.clone(),
                other_timeout.clone(),
                other_matcher.clone()
            ].into_iter().map(|hook| ConfiguredHook { hook, description: None }).collect())
                .into_iter().map(|(entry, count)| (entry.hook, count)).collect::<Vec<_>>(),
            [
                (original, 3),
                (other_command, 1),
                (other_source, 1),
                (other_timeout, 1),
                (other_matcher, 1)
            ],
        );
        assert_eq!(
            matcher_chips("Edit | Write | MultiEdit"),
            ["Edit", "Write", "MultiEdit"]
        );
        assert_eq!(matcher_chips("Bash(git|npm)"), ["Bash(git|npm)"]);
    }

    #[test]
    fn decodes_inline_echo_json_without_running_it() {
        let mut entry = hook(
            Provider::Claude,
            "PermissionRequest",
            r#"echo '{"hookSpecificOutput":{"decision":{"behavior":"deny","message":"差し戻し\n確認してください"}}}'"#,
        );
        let json = entry.inline_json().unwrap();
        assert_eq!(
            json["hookSpecificOutput"]["decision"]["message"],
            "差し戻し\n確認してください"
        );
        assert_eq!(echo_preview(&entry.action, &json), "echo · deny · 差し戻し");
        entry.action =
            r#"echo -n "{\"hookSpecificOutput\":{\"additionalContext\":\"日本語で答える\"}}""#
                .into();
        let json = entry.inline_json().unwrap();
        assert_eq!(echo_preview(&entry.action, &json), "echo · 日本語で答える");
        entry.action.push_str(" && ./script.sh");
        assert!(entry.inline_json().is_none());
    }

    #[test]
    fn source_paths_use_linux_separators_and_the_selected_home() {
        let home = Path::new(r"\\wsl.localhost\Ubuntu\home\me");
        assert_eq!(
            path_label(
                Path::new(r"\\wsl$\Ubuntu\home\me\.claude\settings.json"),
                home
            ),
            "~/.claude/settings.json"
        );
        assert_eq!(
            path_label(
                Path::new(r"\\wsl.localhost\Ubuntu\home\me-other\project\.claude\settings.json"),
                home
            ),
            "/home/me-other/project/.claude/settings.json"
        );
        assert_eq!(
            path_label(
                Path::new(r"\\wsl.localhost\Ubuntu\etc\claude-code\managed-settings.json"),
                home
            ),
            "/etc/claude-code/managed-settings.json"
        );
        assert_eq!(
            path_label(Path::new("/home/me/guard.sh"), home),
            "~/guard.sh"
        );
    }

    #[test]
    fn reads_only_a_bounded_leading_description_from_a_wsl_script() {
        let root = tempfile::tempdir().unwrap();
        let filesystem =
            Filesystems::default().remember_wsl("Ubuntu", root.path().into(), "/home/me");
        let location = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let script = filesystem.home().join("folder/guard script.sh");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(
            &script,
            format!(
                "#!/bin/bash\n# ガードを実行\n# 保存先を確認\n# {}\n# large payload\nexit 0\n",
                "x".repeat(5000)
            ),
        )
        .unwrap();
        let entry = hook(
            Provider::Claude,
            "PreToolUse",
            r#"bash "${HOME}/folder/guard script.sh" --check"#,
        );
        let rows = prepare_rows(vec![entry], &filesystem, &location, None);
        assert_eq!(
            rows[0].command.path.as_deref(),
            Some("~/folder/guard script.sh")
        );
        assert_eq!(rows[0].command.after, " --check");
        assert_eq!(
            rows[0].description.as_deref(),
            Some("ガードを実行\n保存先を確認")
        );
    }

    fn recorded_hook(
        label: &str,
        status: HookStatus,
        exit_code: Option<i32>,
        at: Option<u64>,
        duration_ms: Option<u64>,
    ) -> HookRun {
        HookRun {
            event: "PreToolUse".into(),
            label: label.into(),
            status,
            exit_code,
            at,
            duration_ms,
            source: None,
            output: "fixture output".into(),
        }
    }

    #[test]
    fn attributes_only_unique_firings_and_uses_last_recorded_result() {
        let mut bash = hook(Provider::Claude, "PreToolUse", "bash ./guard.sh");
        bash.matcher = Some("Bash".into());
        let mut edits = hook(Provider::Claude, "PreToolUse", "python3 ./check.py");
        edits.matcher = Some("Edit|Write".into());
        let codex = hook(Provider::Codex, "PreToolUse", "bash ./guard.sh");
        let filesystem = Filesystems::default()
            .resolve("/home/me".into(), &Location::Native)
            .unwrap();
        let rows = prepare_rows(
            vec![bash.clone(), edits, bash, codex],
            &filesystem,
            &Location::Native,
            None,
        );
        let runs = [
            recorded_hook(
                "PreToolUse:Bash",
                HookStatus::Succeeded,
                Some(0),
                Some(1000),
                Some(75),
            ),
            recorded_hook(
                "PreToolUse:Bash",
                HookStatus::Failed,
                Some(1),
                Some(3000),
                Some(250),
            ),
            recorded_hook("PreToolUse", HookStatus::Unknown, None, None, None),
        ];
        let (stats, unmatched) = attribute_firings(
            &rows,
            Some(Provider::Claude),
            runs.iter().enumerate().map(|(index, run)| Firing {
                turn: 1,
                index,
                run,
            }),
        );
        assert_eq!(stats[0].count(), Some(2));
        let last = stats[0].last().unwrap();
        assert_eq!(
            (last.status, last.exit_code, last.at, last.duration_ms),
            (HookStatus::Failed, Some(1), Some(3000), Some(250))
        );
        assert_eq!(stats[1].count(), None);
        assert_eq!(stats[2].count(), Some(0));
        assert_eq!(unmatched[0].run, &runs[2]);
    }

    #[gpui::test]
    fn hook_details_and_firings_expand_independently(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude/settings.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let command = r#"echo '{"hookSpecificOutput":{"additionalContext":"日本語で答える"}}'"#;
        std::fs::write(
            &config,
            serde_json::json!({"hooks":{"PreToolUse":[{
                "matcher":"Bash", "hooks":[{"type":"command", "command":command, "timeout":15}]
            }]}})
            .to_string(),
        )
        .unwrap();

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut thread = session("hook-stats", "フック", TurnStatus::Completed);
            thread.agent = AgentKind::Claude;
            thread.turns[0].items.push(TurnItem::Hook(recorded_hook(
                "PreToolUse:Bash",
                HookStatus::Succeeded,
                Some(0),
                Some(1000),
                Some(30),
            )));
            let mut root = RootView::with_sessions(vec![thread]);
            root.term_base = Some(home.path().into());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Hooks);
            root
        });
        let draw =
            |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            let rows = &root.right_panel.hooks.rows;
            assert_eq!(rows.len(), 1);
            let (turn, items) = root.panel_turns().next().unwrap();
            let run = items
                .iter()
                .find_map(|item| match item {
                    TurnItem::Hook(run) => Some(run),
                    _ => None,
                })
                .unwrap();
            assert_eq!(turn.index, 0);
            assert_eq!(matching_rows(rows, Some(Provider::Claude), run), [0]);
            let row = &rows[0];
            assert_eq!(row.hook.timeout, Some(15.into()));
            assert_eq!(row.command.before, "echo · 日本語で答える");
        });
        assert!(cx.debug_bounds("hook-json").is_none());
        assert!(cx.debug_bounds("hook-attributed-run").is_none());
        let details = cx.debug_bounds("hook-detail-toggle").unwrap().center();
        cx.simulate_click(details, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("hook-json").is_some());
        assert!(cx.debug_bounds("hook-attributed-run").is_none());
        let block = cx.debug_bounds("hook-full-command").unwrap();
        let start = block.origin + gpui::point(px(9.), px(9.));
        let end = block.bottom_right() - gpui::point(px(2.), px(2.));
        cx.simulate_mouse_move(start, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_move(end, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert_eq!(root.selected_readonly_text().as_deref(), Some(command));
        });
        draw(cx);
        let stats = cx.debug_bounds("hook-firings-toggle").unwrap().center();
        cx.simulate_click(stats, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("hook-json").is_some());
        assert!(cx.debug_bounds("hook-run-toggle").is_some());
        let run = cx.debug_bounds("hook-run-toggle").unwrap().center();
        cx.simulate_click(run, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("hook-run-output").is_some());
        let event = cx.debug_bounds("hook-event-toggle").unwrap().center();
        cx.simulate_click(event, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("hook-provider-toggle").is_none());
    }

    #[gpui::test]
    fn long_hook_command_scrolls_sideways(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude/settings.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, serde_json::json!({"hooks":{"PreToolUse":[{
            "matcher":"Bash", "hooks":[{"type":"command", "command":format!("echo {}", "long-argument ".repeat(40))}]
        }]}}).to_string()).unwrap();
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut thread = session("wide-hook", "フック", TurnStatus::Completed);
            thread.agent = AgentKind::Claude;
            let mut root = RootView::with_sessions(vec![thread]);
            root.term_base = Some(home.path().into());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Hooks);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        crate::ui::scroll_tests::draw(cx);
        cx.run_until_parked();
        crate::ui::scroll_tests::draw(cx);
        let details = cx.debug_bounds("hook-detail-toggle").unwrap().center();
        cx.simulate_click(details, gpui::Modifiers::default());
        crate::ui::scroll_tests::assert_scrolls_sideways(cx, "hook-full-command", 0);
    }

    #[gpui::test]
    fn hook_history_2000_runs_is_virtualized(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join(".claude/settings.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            serde_json::json!({"hooks":{"PreToolUse":[
                {"matcher":"Bash", "hooks":[{"type":"command", "command":"echo bash"}]},
                {"hooks":[{"type":"command", "command":"echo all"}]}
            ]}})
            .to_string(),
        )
        .unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut thread = session("hook-history-2000", "履歴", TurnStatus::Completed);
            thread.agent = AgentKind::Claude;
            for index in 0..2000 {
                let mut run = recorded_hook(
                    "PreToolUse:Bash",
                    HookStatus::Succeeded,
                    Some(0),
                    Some(index as u64),
                    Some(1),
                );
                run.output = if index == 1999 { "newest output".into() } else { String::new() };
                thread.turns[0].items.push(TurnItem::Hook(run));
            }
            let mut root = RootView::with_sessions(vec![thread]);
            root.term_base = Some(home.path().into());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Hooks);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        draw(cx);
        cx.run_until_parked();
        draw(cx);

        RUN_ROW_COUNT.with(|count| count.set(0));
        draw(cx);
        let rows = RUN_ROW_COUNT.with(Cell::get);
        assert!(cx.debug_bounds("hook-run-toggle").is_some(), "最新の実行行が描画されていません");
        assert!(rows <= 30, "1フレームの run_row 描画数が多すぎます: {rows}");
        view.read_with(cx, |root, _| assert_eq!(root.right_panel.hooks.rows.len(), 2));
    }
}
