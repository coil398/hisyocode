use super::*;

pub(super) fn render_row(root: &RootView, row: Row, theme: Theme, cx: &mut Context<RootView>) -> gpui::AnyElement {
    use hisyocode_core::settings_catalog;
    let lang = root.fill.prefs.language;
    let localize = |ja| ui_label(lang, ja);
    let Row(id, label, description) = Row(row.0, row.label(lang), row.description(lang));
    let row = Row(id, label, description);
    if id == "resources" { return root.resource_page(theme, cx).into_any_element(); }
    if id == crate::settings::bundle_settings::ROW { return crate::settings::bundle_settings::element(root, theme, cx).into_any_element(); }
    if id == "agent-mcp" { return crate::settings::agent_mcp_settings::element(root, theme, cx).into_any_element(); }
    if id == "lsp" { return crate::settings::lsp_settings::element(root, theme, cx).into_any_element(); }
    if id == "mcp" { return crate::settings::mcp_settings::element(root, theme, cx).into_any_element(); }
    if id == "plugins-visibility" { return root.render_plugins_visibility_settings(row, theme, cx); }
    if id == "plugins-position" { return root.render_plugins_position_settings(row, theme, cx); }
    if id == "plugins-custom" { return root.render_custom_plugins_settings(theme, cx); }
    if id == "worktree-cleanup" { return worktree_cleanup_row(root, row, theme, cx); }
    if id == "storage.organize" { return storage_row(root, row, theme, cx); }
    if id == "phone-pair" { return phone_pairing_row(root, row, theme, cx).into_any_element(); }
    if id == "phone-devices" { return phone_device_rows(root, theme, cx).into_any_element(); }
    if id == "connection-details" {
        let expanded = root.settings.connection_details;
        return div().id(id).debug_selector(|| "settings-row-connection-details".into())
            .flex().py_1()
            .child(crate::ui::button_shell("settings-connection-details", crate::ui::ButtonVariant::Ghost, false, true, theme)
                .h(crate::theme::CONTROL_SM_H)
                .child(crate::ui::animated_disclosure_icon(expanded, px(14.), theme.fg[1]))
                .child(label)
                .debug_selector(|| "settings-connection-details".into())
                .tab_index(1)
                .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                    root.settings.connection_details = !root.settings.connection_details;
                    cx.notify();
                })))
            .into_any_element();
    }
    let settings = &root.settings;
    let frame = root.frame_data();
    let features = &frame.features;
    let data = &frame.settings;
    let mut details = div().flex().flex_col().min_w_0();
    let mut subtitle = description.to_owned();
    let control = match id {
        "os-notify" => {
            let value = if features.notify {
                hisyocode_core::desktop::notify::os_problem().unwrap_or_else(|| localize("オン").into())
            } else {
                localize("オフ").into()
            };
            setting_value(value, theme).into_any_element()
        }
        "language" => {
            let choices = ui::segment_control("settings-language", theme);
            choices.row(UiLanguage::ALL.map(|choice| {
                choices.item(choice.code(), choice.native_label(), choice == lang, true)
                    .debug_selector(move || format!("settings-language-{}", choice.code()))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.set_language(choice, cx);
                    }))
            })).into_any_element()
        }
        "theme" => {
            let choices = ui::segment_control("settings-theme", theme);
            choices
                .row(
                    [
                        (ThemeMode::Light, "ライト"),
                        (ThemeMode::Dark, "ダーク"),
                        (ThemeMode::System, "OS に合わせる"),
                    ]
                    .map(|(mode, label)| {
                        choices
                            .item(mode.id(), localize(label), settings.theme_mode == mode, true)
                            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                                root.settings.set_theme_mode(mode);
                                root.settings.apply_system_theme(window, cx);
                                root.last_error = root
                                    .save_state_file(
                                        "preferences.theme.save",
                                        root.settings.theme_save(),
                                    )
                                    .err();
                                cx.set_global(Theme::current());
                                cx.notify();
                            }))
                    }),
                )
                .into_any_element()
        }
        "color-theme" => {
            let choices = ui::segment_control("settings-color-theme", theme);
            choices
                .row(ThemePreset::ALL.into_iter().chain(crate::custom_theme::all()).map(|preset| {
                    choices
                        .item(
                            preset.id(),
                            ui_label(lang, preset.label()),
                            settings.theme_preset == preset,
                            true,
                        )
                        .debug_selector(move || format!("settings-color-theme-{}", preset.id()))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.settings.set_theme_preset(preset);
                            root.last_error = root
                                .save_state_file(
                                    "preferences.theme.save",
                                    root.settings.theme_save(),
                                )
                                .err();
                            cx.set_global(Theme::current());
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "custom-theme" => {
            let swatches = crate::theme::ACCENTS.map(|(label, accent)| {
                ui::compact_button(
                    SharedString::from(format!("settings-custom-theme-{label}")),
                    ui_label(lang, label),
                    ButtonVariant::Secondary,
                    false,
                    true,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                    let result = crate::custom_theme::create_accent(root.settings.theme_preset, label, accent);
                    root.last_error = result.and_then(|preset| root.apply_color_theme(preset)).err();
                    cx.set_global(Theme::current());
                    cx.notify();
                }))
            });
            div().flex().flex_wrap().items_center().justify_end().gap_1()
                .children(swatches)
                .child(control_button("settings-custom-theme-import", ui_label(lang, "取り込む"), false, theme)
                    .on_click(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true, directories: false, multiple: false, prompt: Some("テーマ".into()),
                        });
                        cx.spawn(async move |this, cx| {
                            let result = match paths.await {
                                Ok(Ok(Some(paths))) => match paths.into_iter().next() {
                                    Some(path) => cx.background_executor()
                                        .spawn(async move { crate::custom_theme::import(&path) }).await,
                                    None => return,
                                },
                                Ok(Err(_)) => Err("テーマのファイルを開けませんでした".to_owned()),
                                _ => return,
                            };
                            let _ = this.update(cx, |root, cx| {
                                root.last_error = result.and_then(|preset| root.apply_color_theme(preset)).err();
                                cx.set_global(Theme::current());
                                cx.notify();
                            });
                        }).detach();
                    })))
                .into_any_element()
        }
        "text-size" => {
            let choices = ui::segment_control("settings-text-size", theme);
            choices
                .row(
                    hisyocode_core::ui_prefs::TextSize::ALL
                        .into_iter()
                        .zip([
                            "settings-text-size-small",
                            "settings-text-size-standard",
                            "settings-text-size-large",
                        ])
                        .map(|(size, id)| {
                            choices
                                .item(id, localize(size.label()), root.fill.prefs.text_size == size, true)
                                .debug_selector(move || id.into())
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.last_error = root.set_text_size(size).err();
                                    cx.notify();
                                }))
                        }),
                )
                .into_any_element()
        }
        "transcript-detail" => {
            use hisyocode_core::ui_prefs::TranscriptDetail;
            let choices = ui::segment_control("settings-transcript-detail", theme);
            choices.row(TranscriptDetail::ALL.map(|mode| {
                let id = ("settings-transcript-detail", mode as u32);
                choices.item(id, localize(mode.label()), root.fill.prefs.transcript_detail == mode, true)
                    .debug_selector(move || format!("settings-transcript-detail-{mode:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_transcript_detail(mode).err();
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "chat-width" => {
            use hisyocode_core::ui_prefs::ChatWidth;
            let choices = ui::segment_control("settings-chat-width", theme);
            choices.row(ChatWidth::ALL.map(|width| {
                choices.item(("chat-width", width as u32), localize(width.label()), root.fill.prefs.chat_width == width, true)
                    .debug_selector(move || format!("chat-width-{width:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_chat_width(width, cx)))
            })).into_any_element()
        }
        "body-font" | "code-font" => {
            let code = id == "code-font";
            let current = if code { &root.fill.prefs.code_font } else { &root.fill.prefs.body_font };
            let choices = ui::segment_control(if code { "settings-code-font" } else { "settings-body-font" }, theme);
            let mut items = vec![String::new()];
            items.extend(crate::theme::font_choices(cx, code).iter().cloned());
            choices.row(items.into_iter().enumerate().map(|(index, family)| {
                let label = if family.is_empty() { localize("標準").to_owned() } else { family.clone() };
                choices.item((if code { "code-font" } else { "body-font" }, index), label, *current == family, true)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_conversation_font(code, &family, cx)))
            })).into_any_element()
        }
        "closed-pr-action" => {
            use hisyocode_core::ui_prefs::ClosedPrAction;
            let choices = ui::segment_control("settings-closed-pr-action", theme);
            choices.row(ClosedPrAction::ALL.map(|value| {
                choices.item(("closed-pr-action", value as u32), localize(value.label()), root.fill.prefs.closed_pr_action == value, true)
                    .debug_selector(move || format!("closed-pr-action-{value:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_closed_pr_action(value).err();
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "reduced-motion" => {
            use hisyocode_core::ui_prefs::ReducedMotion;
            let choices = crate::ui::segment_control("settings-reduced-motion", theme);
            choices.row([
                (ReducedMotion::System, "OS に合わせる"),
                (ReducedMotion::On, "オン"),
                (ReducedMotion::Off, "オフ"),
            ].map(|(setting, label)| {
                choices.item(("reduced-motion", setting as u32), localize(label), root.fill.prefs.reduced_motion == setting, true)
                    .debug_selector(move || format!("reduced-motion-{setting:?}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_reduced_motion(setting, cx)))
            })).into_any_element()
        }
        "notify-completed" => {
            use hisyocode_core::ui_prefs::CompletedNotify;
            let choices = crate::ui::segment_control("settings-notify-completed", theme);
            choices.row([
                (CompletedNotify::OtherThread, "別の会話のとき", "notify.completed.otherThread"),
                (CompletedNotify::Always, "いつも", "notify.completed.always"),
                (CompletedNotify::Off, "オフ", "notify.completed.off"),
            ].map(|(value, label, command)| choices.item(command, localize(label), root.fill.prefs.notify.completed == value, true)
                .debug_selector(move || command.into())
                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| { let _ = root.dispatch(command); cx.notify(); }))))
                .into_any_element()
        }
        "notify.toggleScreenReader" => toggle(cx, id, label, root.fill.prefs.screen_reader_announce, theme, id).into_any_element(),
        "notify.toggleApproval" => toggle(cx, id, label, root.fill.prefs.notify.approval, theme, id).into_any_element(),
        "notify.toggleQuestion" => toggle(cx, id, label, root.fill.prefs.notify.question, theme, id).into_any_element(),
        "notify.toggleFailed" => toggle(cx, id, label, root.fill.prefs.notify.failed, theme, id).into_any_element(),
        "notify-sound" => {
            let choices = crate::ui::segment_control("settings-notify-sound", theme);
            choices.row(hisyocode_core::desktop::notify::sound_choices().iter().map(|&(value, label)| {
                choices.item(SharedString::from(format!("notify-sound-{value}")), localize(label), root.fill.prefs.notify_sound == value, true)
                    .debug_selector(move || format!("notify-sound-{value}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| root.set_notify_sound(value, cx)))
            })).into_any_element()
        }
        "editor" => {
            let current = root.fill.prefs.editor.clone();
            let choices = ui::segment_control("settings-editor", theme);
            let installed = [("code", "VS Code"), ("cursor", "Cursor"), ("zed", "Zed")]
                .into_iter().filter(|(bin, _)| *bin == current || editor_installed(bin));
            choices.row(std::iter::once(("", "既定")).chain(installed).map(|(bin, label)| {
                choices.item(SharedString::from(format!("editor-{bin}")), localize(label), current == bin, true)
                    .debug_selector(move || format!("settings-editor-{bin}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.set_editor(bin);
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "settings.toggleResources" => toggle(cx, id, label, root.fill.prefs.show_resources, theme, id).into_any_element(),
        "settings.toggleKeepAwake" => toggle(cx, id, label, root.fill.prefs.keep_awake, theme, id).into_any_element(),
        "settings.toggleKeepRunning" => toggle(cx, id, label, root.fill.prefs.keep_running, theme, id).into_any_element(),
        "settings.toggleResumeWork" => toggle(cx, id, label, root.fill.prefs.resume_work, theme, id).into_any_element(),
        "settings.toggleHibernate" => toggle(cx, id, label, root.fill.prefs.hibernate, theme, id).into_any_element(),
        "hibernate-after" => div().id("settings-hibernate-after").flex().items_center().gap_2()
            .child(chip(lang, cx, "hibernate-decrease", "−", theme, "settings.decreaseHibernate"))
            .child(div().min_w(px(72.)).text_center().child(localize_duration(hisyocode_core::ui_prefs::hibernate_label(root.fill.prefs.hibernate_minutes), lang)))
            .child(chip(lang, cx, "hibernate-increase", "＋", theme, "settings.increaseHibernate"))
            .into_any_element(),
        "workspace.toggleGrouping" => toggle(cx, id, label, root.workspace_grouped(), theme, id).into_any_element(),
        "titles.setInstructions" => commands(lang, cx, &[("titles.setInstructions", "編集")], theme).into_any_element(),
        "git.toggleKeepDefaultFresh" => toggle(cx, id, label, root.fill.prefs.keep_default_fresh, theme, id).into_any_element(),
        "git.toggleStripAiCoauthor" => toggle(cx, id, label, root.fill.prefs.strip_ai_coauthors, theme, id).into_any_element(),
        "git.setBranchPrefix" => commands(lang, cx, &[("git.setBranchPrefix", "編集")], theme).into_any_element(),
        "git.setBranchInstructions" => commands(lang, cx, &[("git.setBranchInstructions", "編集")], theme).into_any_element(),
        "features.toggleWorking" => toggle(cx, id, label, root.fill.prefs.show_working, theme, id).into_any_element(),
        "features.toggleSendKey" => toggle(cx, id, label, root.fill.prefs.shift_enter_sends, theme, id).into_any_element(),
        "side.toggleCarryOver" => toggle(cx, id, label, root.fill.prefs.side.carry_over, theme, id).into_any_element(),
        "composer.toggleAutoCompact" => toggle(cx, id, label, root.fill.prefs.claude_auto_compact, theme, id).into_any_element(),
        "features.toggleFinishArchive" => toggle(cx, id, label, root.fill.prefs.finish_archive.enabled, theme, id).into_any_element(),
        "finish-archive-judge" => {
            use hisyocode_core::automation::finish_judge::Provider;
            let selected = root.fill.prefs.finish_archive.judge;
            if selected == Provider::Google {
                subtitle = localize("無料枠では送った内容が Google の製品改善に使われます").to_owned();
            }
            let choices = ui::segment_control("settings-finish-archive-judge", theme);
            choices.row(Provider::ALL.map(|provider| {
                choices.item(("finish-archive-judge", provider as u32), provider.label(), selected == provider, true)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        if provider != root.fill.prefs.finish_archive.judge {
                            root.fill.prefs.finish_archive.judge = provider;
                            root.settings.finish_archive_key.clear();
                            root.finish_archive.clear();
                            root.last_error = root.save_ui_preferences().err();
                        }
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "finish-archive-key" => {
            let field = InputField::FinishArchiveKey;
            let provider = root.fill.prefs.finish_archive.judge;
            let home = root.refresh_home();
            subtitle = if provider.has_env_key() {
                localize("環境変数 {name} を使用中").replace("{name}", provider.env_name())
            } else if provider.has_saved_key(&home) {
                localize("保存したキーを使用中").to_owned()
            } else {
                localize("キーがないため判定しません").to_owned()
            };
            div().flex().items_center().gap(SP_2)
                .child(ui::input_shell("finish-archive-key-input", root.input_target() == Some(field), true, theme)
                    .flex().items_center().w(px(128.)).h(CONTROL_H).px(SP_2)
                    .child(div().flex_1().min_w_0().child(input_field(
                        &root.text_input, field, &root.settings.finish_archive_key, localize("API キー"), cx,
                    )))
                    .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |root, _, window, cx| {
                        root.focus_plugin_settings_input(field, None);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                .child(ui::compact_button("finish-archive-key-save", localize("保存"), ui::ButtonVariant::Secondary, false, true, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        let result = provider.save_key(&home, &root.settings.finish_archive_key);
                        if result.is_ok() {
                            root.settings.finish_archive_key.clear();
                        }
                        root.last_error = result.err().map(|error| ui_label(lang, error).to_owned());
                        cx.notify();
                    })))
                .into_any_element()
        }
        "features.toggleCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.enabled, theme, id).into_any_element(),
        "features.toggleCodexCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.codex_enabled, theme, id).into_any_element(),
        "features.toggleOpenCodeCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.opencode_enabled, theme, id).into_any_element(),
        "features.toggleAntigravityCacheCompact" => toggle(cx, id, label, root.fill.prefs.cache_compact.antigravity_enabled, theme, id).into_any_element(),
        "cache-compact-claude-ttl" => {
            let selected = root.fill.prefs.cache_compact.claude_minutes;
            let choices = ui::segment_control("settings-cache-compact-claude-ttl", theme);
            choices.row([(5, "5 分"), (60, "60 分")].map(|(minutes, label)| {
                choices
                    .item(SharedString::from(format!("cache-compact-claude-{minutes}")), localize(label), selected == minutes, true)
                    .debug_selector(move || format!("settings-cache-compact-claude-ttl-{minutes}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.fill.prefs.cache_compact.claude_minutes = minutes;
                        if let Err(error) = root.save_ui_preferences() {
                            root.last_error = Some(error);
                        }
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "cache-compact-tokens" => {
            const PRESETS: [(u64, &str, &str); 3] = [
                (100_000, "短め", "100k トークン超"),
                (200_000, "標準", "200k トークン超（推奨）"),
                (400_000, "長め", "400k トークン超"),
            ];
            let selected = root.fill.prefs.cache_compact.min_tokens;
            if !PRESETS.iter().any(|(tokens, ..)| *tokens == selected) {
                subtitle = format!("現在 {} トークン · {subtitle}", hisyocode_core::usage::format_tokens(selected));
            }
            let choices = ui::segment_control("settings-cache-compact-tokens", theme);
            choices.row(PRESETS.map(|(tokens, label, tooltip)| {
                choices
                    .item(SharedString::from(format!("cache-compact-tokens-{tokens}")), localize(label), selected == tokens, true)
                    .debug_selector(move || format!("settings-cache-compact-tokens-{tokens}"))
                    .tooltip(theme::tooltip(localize(tooltip)))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.fill.prefs.cache_compact.min_tokens = tokens;
                        if let Err(error) = root.save_ui_preferences() {
                            root.last_error = Some(error);
                        }
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "cache-compact-codex-ttl" | "cache-compact-opencode-ttl" | "cache-compact-antigravity-ttl" =>
            cache_compact_stepper(id, root.fill.prefs.cache_compact, lang, theme, cx).into_any_element(),
        "compact-threshold" => div().id("settings-compact-threshold").flex().items_center().gap_2()
            .child(chip(lang, cx, "compact-decrease", "−", theme, "features.decreaseCompactThreshold"))
            .child(div().min_w(px(36.)).text_center().child(format!("{}%", features.auto_compact_threshold)))
            .child(chip(lang, cx, "compact-increase", "＋", theme, "features.increaseCompactThreshold"))
            .into_any_element(),
        "auto-archive-after" => div().id("settings-auto-archive-after").flex().items_center().gap_2()
            .child(chip(lang, cx, "archive-after-decrease", "−", theme, "features.decreaseArchiveAfter"))
            .child(div().min_w(px(72.)).text_center().child(localize_duration(hisyocode_core::secretary::extra::archive_after_label(features.auto_archive_hours), lang)))
            .child(chip(lang, cx, "archive-after-increase", "＋", theme, "features.increaseArchiveAfter"))
            .into_any_element(),
        "provider-status" => {
            use crate::root::provider_updates::{terminal_key, UpdateProgress, UpdateRow};
            use hisyocode_core::providers::provider_update::is_newer;
            let mut any_outdated = false;
            let updating = settings.provider_updates.values().any(UpdateRow::pending);
            let checking = settings.provider_status_loading > 0;
            let locations = settings.provider_status.iter().fold(
                Vec::new(),
                |mut locations, (_, location, _)| {
                    if !locations.contains(&location) {
                        locations.push(location);
                    }
                    locations
                },
            );
            details = details.children(locations.iter().map(|location| {
                div().flex().flex_col()
                    .when(locations.len() > 1, |group| group.child(section_label(crate::live::location_label(location), theme)))
                    .children(settings.provider_status.iter().filter(|(_, place, _)| place == *location)
                    .map(|(name, location, status)| {
                let not_installed = status.as_ref().is_some_and(|status| status.installed == Some(false));
                let accounts = status.as_ref().filter(|status| status.installed == Some(true))
                    .and_then(|_| root.render_provider_accounts(name, location, theme, cx));
                let location = location.clone();
                let location_text = crate::live::location_label(&location);
                let provider = name.to_ascii_lowercase();
                let login_provider = provider.clone();
                let login_location = location.clone();
                let logout_provider = provider.clone();
                let logout_location = location.clone();
                let key = terminal_key(name, &location);
                let logout_error_key = key.clone();
                let update = settings.provider_updates.get(&key);
                let (status_text, show_login, show_logout) = status.as_ref().map_or_else(
                    || (String::new(), false, false), provider_status_view,
                );
                let checking_row = status.is_none() || settings.provider_checking.contains(&key);
                let logging_out = settings.provider_logging_out.get(&key).copied().unwrap_or(0) > 0;
                let version = status.as_ref().and_then(|status| status.version.as_deref());
                let latest = update.and_then(|row| row.latest.as_deref())
                    .filter(|latest| version.is_some_and(|installed| is_newer(latest, installed)));
                any_outdated |= latest.is_some();
                let verb = match update.map(|row| row.progress) {
                    Some(UpdateProgress::Queued) => "待機中",
                    Some(UpdateProgress::Running) => "更新中…",
                    _ => "更新",
                };
                let update_key = key.clone();
                let terminal_id = key.clone();
                let install_url = match provider.as_str() {
                    "antigravity" => "https://antigravity.google/docs/getting-started?tab=cli",
                    "claude" => "https://code.claude.com/docs/en/setup",
                    "codex" => "https://developers.openai.com/codex/cli/",
                    "cursor" => "https://cursor.com/docs/cli/installation",
                    "devin" => "https://devin.ai/cli",
                    "grok" => "https://docs.x.ai/build/cli/getting-started",
                    "sakana" | "sakana code" => "https://github.com/SakanaAI/SakanaCode#install",
                    "opencode" => "https://opencode.ai/docs/",
                    _ => "",
                };
                let can_install = hisyocode_core::providers::provider_login::from_name(&provider)
                    .is_some_and(|kind| hisyocode_core::providers::provider_install::installable(kind, &location));
                let (install_location, install_provider) = (location.clone(), provider.clone());
                let version = version.map(str::to_owned);
                div().flex().flex_col().flex_shrink_0()
                    .child(setting_row(
                        div().flex().items_center().gap_1().min_w_0()
                            .children(crate::ui::provider_logo(&provider, px(14.)))
                            .child(*name),
                        "",
                        div().flex().flex_wrap().justify_end().items_center().gap_2()
                            .when(checking_row, |row| row.child(setting_value("確認中…", theme)))
                            .when(!status_text.is_empty(), |row| row.child(
                                setting_value(status_text, theme).id(SharedString::from(format!("provider-status-{key}")))
                                    .when_some(version, |status, version| status.tooltip(theme::tooltip(version)))
                            ))
                            .when(not_installed && (can_install || !install_url.is_empty()), |row| row.child({
                                let (location, provider) = (install_location, install_provider);
                                ui::compact_button(SharedString::from(format!("provider-install-{key}")), ui_label(lang, "インストール"),
                                    ButtonVariant::Secondary, false, true, theme)
                                    .when(!can_install, |button| button.tooltip(theme::tooltip("公式のインストール手順を開く")))
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        if can_install {
                                            root.last_error = root.install_provider_at(&provider, location.clone(), cx).err();
                                            cx.notify();
                                        } else {
                                            cx.open_url(install_url);
                                        }
                                    }))
                            }))
                            .when_some(latest, |row, latest| row.child(
                                div().id(SharedString::from(format!("provider-latest-{key}"))).text_color(rgb(theme.warn))
                                    .tooltip(theme::tooltip(latest.to_owned())).child(ui_label(lang, "更新あり")),
                            ))
                            .when(latest.is_some() || update.is_some_and(UpdateRow::pending), |row| row.child(
                                control_button(update_key.clone(), ui_label(lang, verb), false, theme)
                                    .when(!updating && !checking, |button| button.on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.update_providers(Some(&update_key), cx);
                                    }))),
                            ))
                            .when(update.is_some_and(|row| row.has_terminal), |row| row.child(
                                control_button(format!("{terminal_id}-output"), ui_label(lang, "出力を見る"), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.show_update_terminal(&terminal_id);
                                        cx.notify();
                                    })),
                            ))
                            .when(show_login, |row| row.child(
                                control_button(format!("provider-login-{provider}-{location_text}"), ui_label(lang, "ログイン"), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.last_error = root.login_provider_at(&login_provider, login_location.clone(), cx).err();
                                        cx.notify();
                                    })),
                            ))
                            .when(show_logout, |row| row.child(
                                control_button(format!("provider-logout-{provider}-{location_text}"), ui_label(lang, if logging_out { "ログアウト中…" } else { "ログアウト" }), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    if let Err(error) = root.logout_provider_at(&logout_provider, logout_location.clone(), cx) {
                                        root.settings.provider_logout_errors.insert(logout_error_key.clone(), error);
                                    }
                                        cx.notify();
                                    })),
                            )),
                        theme,
                    ))
                    .children(accounts)
                    .when_some(update.and_then(|row| row.error.as_deref()), |row, error| {
                        row.child(div().pb_2().text_color(rgb(theme.danger)).child(error.to_owned()))
                    })
                    .when_some(settings.provider_logout_errors.get(&key), |row, error| {
                        row.child(div().pb_2().text_color(rgb(theme.danger)).child(format_error(lang, error)))
                    })
            }))}));
            div()
                .flex()
                .gap_2()
                .when(any_outdated || updating, |row| {
                    row.child(
                        control_button(
                            "provider-update-all",
                            ui_label(lang, "まとめて更新"),
                            any_outdated && !updating && !checking,
                            theme,
                        )
                        .when(
                            any_outdated && !updating && !checking,
                            |button| {
                                button.on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                    root.update_providers(None, cx);
                                }))
                            },
                        ),
                    )
                })
                .child(
                    control_button(
                        "provider-status-refresh",
                        ui_label(lang, if checking { "確認中…" } else { "再確認" }),
                        false,
                        theme,
                    )
                    .when(!updating, |button| {
                        button.on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                            root.refresh_provider_status(cx)
                        }))
                    }),
                )
                .when_some(settings.provider_update_batch.as_ref(), |row, batch| {
                    row.child(
                        div()
                            .id("provider-update-summary")
                            .text_color(rgb(theme.fg[1]))
                            .child(batch.label()),
                    )
                })
                .into_any_element()
        }
        "provider-versions" => div()
            .id("provider-versions-detail")
            .tooltip(theme::tooltip(root.last_probes.clone().unwrap_or_default()))
            .child(ui::icon(Icon::Info, SP_4, theme.fg[1]))
            .into_any_element(),
        "project-providers" => {
            let project = root.current_project();
            details = details.children(divided_rows(
                root.provider_ids().into_iter().map(|id| {
                    let on = root.providers.is_enabled(&project, &id);
                    let label = crate::live::provider_label(&id).to_owned();
                    let count = root
                        .list
                        .sessions
                        .iter()
                        .filter(|session| {
                            session.agent.runtime_name() == id
                                && session.cwd.as_deref() == root.settings_cwd()
                        })
                        .count();
                    setting_row(
                        div()
                            .flex()
                            .items_center()
                            .gap(SP_1)
                            .children(ui::provider_logo(&id, SP_3 + SP_HALF))
                            .child(label.clone()),
                        "",
                        div()
                            .flex()
                            .items_center()
                            .gap(SP_2)
                            .when(count > 0, |row| {
                                row.child(hint(format!("{count} 件"), theme))
                            })
                            .child(
                                toggle_switch(format!("provider-toggle-{id}"), &label, on, theme)
                                    .on_click(cx.listener(
                                        move |root, _: &gpui::ClickEvent, _, cx| {
                                            root.toggle_provider(&id);
                                            cx.notify();
                                        },
                                    )),
                            ),
                        theme,
                    )
                }),
                theme,
            ));
            div().into_any_element()
        }
        "provider-defaults" => {
            details = details.children(settings_catalog::PROVIDERS.into_iter().map(|provider| {
                let group_id = format!("defaults-{provider}");
                let group = collapsible_group(&group_id, settings_catalog::provider_label(provider).to_owned(), settings, theme, cx);
                group.when(settings.expanded_groups.contains(&group_id), |group| {
                    group.children(settings_catalog::provider_fields(row, provider, &frame.defaults, &root.models,
                        frame.accounts.get(provider).map(Vec::as_slice).unwrap_or_default()).into_iter().map(|field| {
                        let controls = div().flex().flex_wrap().justify_end().gap_1().children(field.choices.into_iter().map(|choice| {
                            let id = field.id.trim_start_matches("provider-defaults.").to_owned();
                            let selected = field.value.as_str() == Some(&choice.value);
                            control_button(format!("{}-{}", field.id, choice.value), ui_label_str(lang, &choice.label).into_owned(), selected, theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    let home = hisyocode_core::sys::home_dir();
                                    let models = root.models.clone();
                                    let id = id.clone();
                                    let value = choice.value.clone();
                                    root.last_error = root.save_state_file("preferences.provider-default.save", move || {
                                        settings_catalog::update(|| settings_catalog::set_provider_default(&home, &models, &id, &value))
                                    }).err();
                                    root.refresh_frame(cx);
                                    cx.notify();
                                }))
                        }));
                        setting_row(div().child(ui_label_str(lang, &field.name).into_owned()), &field.description, controls, theme)
                    }))
                })
            }));
            div().into_any_element()
        }
        "model-visibility" => {
            details = details.children(model_visibility_groups(root, &data.preferences, theme, cx));
            div().into_any_element()
        }
        "model-prices" => {
            details = details.children(data.preferences.prices.iter().map(|(id, price)| {
                let id = id.clone();
                let label = root.models.display_name_for_id(&id).to_owned();
                let price = format!("入力 {} / 出力 {}", price.input, price.output);
                setting_row(label, &price, value_button(lang, cx, "models.clearPrice", "独自価格を削除", id, theme), theme)
            }));
            commands(lang, cx, &[("models.setPrice", "価格を編集")], theme).into_any_element()
        }
        "voice-input" => {
            let size = root.voice_size();
            let installed = root.voice_model_installed(size);
            let sizes = ui::segment_control("settings-voice-model", theme);
            let languages = ui::segment_control("settings-voice-language", theme);
            let language = root.fill.prefs.voice.language.clone();
            let download_label = match root.voice_downloading() {
                Some((_, percent)) if lang == UiLanguage::En => format!("Downloading {percent}%"),
                Some((_, percent)) => format!("取得中 {percent}%"),
                None => ui_label(lang, "モデルを取得").to_owned(),
            };
            div().flex().flex_wrap().justify_end().items_center().gap_2()
                .child(sizes.row(hisyocode_voice::Size::ALL.map(|option| {
                    sizes.item(option.id(), option.id(), option == size, true)
                        .debug_selector(move || format!("settings-voice-model-{}", option.id()))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_voice_model(option).err();
                            cx.notify();
                        }))
                })))
                .child(languages.row([("ja", "日本語"), ("en", "English"), ("", "自動")].map(|(code, label)| {
                    languages.item(SharedString::from(format!("voice-language-{code}")), if code.is_empty() { ui_label(lang, "自動") } else { label }, language == code, true)
                        .debug_selector(move || format!("settings-voice-language-{code}"))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_voice_language(code).err();
                            cx.notify();
                        }))
                })))
                .when(!installed, |row| row.child(crate::root::command_button(cx, "voice.download", &download_label, theme)))
                .child(crate::root::command_button(cx, "voice.vocabulary", ui_label(lang, "語彙を編集"), theme))
                .child(div().flex().items_center().gap(SP_2)
                    .child(div().id("voice-auto-send-label").child(ui_label(lang, "音声会話で自動送信"))
                        .tooltip(crate::theme::tooltip(ui_label(lang, "一部の進捗確認だけを自動で送る"))))
                    .child(toggle(cx, "voice-conversation-auto-send", ui_label(lang, "音声会話で自動送信"),
                        root.fill.prefs.voice.conversation_auto_send, theme, "voice.conversationAutoSend")))
                .into_any_element()
        }
        "project-default-permission" => {
            let selected = root.settings_project_path().as_deref()
                .and_then(|cwd| hisyocode_core::project::project_meta::get(&frame.projects, cwd))
                .and_then(|meta| meta.default_permission.as_ref());
            let choices = ui::segment_control("settings-project-permission", theme);
            choices.row(std::iter::once(None).chain(
                hisyocode_core::providers::mode_filter::declared_for("codex").unwrap_or_default().into_iter().map(Some),
            ).map(|mode| {
                let label = mode.as_ref().map_or("全体の既定", |mode| crate::composer::permission_label(None, mode));
                choices.item(label, ui_label(lang, label), selected == mode.as_ref(), true)
                    .debug_selector(move || format!("settings-project-permission-{label}"))
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.set_project_default_permission(mode.clone()).err();
                        cx.notify();
                    }))
            })).into_any_element()
        }
        "default-permission" => {
            let selected = frame.default_permission.as_ref().unwrap_or(&PermissionMode::Supervised);
            let choices = ui::segment_control("settings-permission", theme);
            choices
                .row(hisyocode_core::providers::mode_filter::ALL.into_iter().map(|mode| {
                    let label = crate::composer::permission_label(None, &mode);
                    choices
                        .item(label, ui_label(lang, label), *selected == mode, true)
                        .debug_selector(move || format!("settings-permission-{label}"))
                        .tooltip(theme::tooltip(ui_label(lang, crate::composer::permission_description(None, &mode))))
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_default_permission(mode.clone()).err();
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "keys.list" => {
            return div()
                .id(id)
                .debug_selector(|| "settings-row-keys.list".into())
                .flex()
                .flex_col()
                .children({
                    let mut groups: Vec<_> = data.key_groups.iter().collect();
                    groups.sort_by_key(|(category, _)| **category == "その他");
                    groups
                }.into_iter().map(|(category, bindings)| {
                    div()
                        .flex()
                        .flex_col()
                        .child(section_label(*category, theme))
                        .children(bindings.iter().enumerate().map(|(index, binding)| {
                            let id = format!("settings-key-{category}-{index}");
                            let keys = binding.keys.clone();
                            let command = binding.command.clone();
                            let when = binding.when.clone();
                            let can_unassign = command.is_some() && !keys.is_empty();
                            let actions =
                                [("keys.bind", "変更"), ("keys.unassign", "割り当てを外す")]
                                    .into_iter()
                                    .filter(move |(action, _)| {
                                        *action == "keys.bind" || can_unassign
                                    })
                                    .map(|(action, label)| {
                                        let keys = keys.clone();
                                        let command = command.clone();
                                        ui::menu_row(action, None, label, false, true, theme)
                                            .debug_selector(move || action.into())
                                            .on_click(cx.listener(
                                                move |root, _: &gpui::ClickEvent, _, cx| {
                                                    root.settings.menu = None;
                                                    if action == "keys.unassign" {
                                                        root.last_error = root
                                                            .command_with_value(action, &keys)
                                                            .err();
                                                        root.refresh_frame(cx);
                                                    } else {
                                                        root.edit_settings_key(action);
                                                        if let Some(command) = &command {
                                                            root.settings.key_edit = Some((
                                                                keys.clone(),
                                                                command.clone(),
                                                            ));
                                                            root.palette.argument = Some((
                                                                "keys.replace",
                                                                "新しいキーを入力",
                                                            ));
                                                        } else {
                                                            root.palette
                                                                .edit_query(format!("{keys} "));
                                                        }
                                                    }
                                                    cx.notify();
                                                },
                                            ))
                                            .into_any_element()
                                    })
                                    .collect();
                            setting_row(
                                binding.label.clone(),
                                "",
                                div().flex().items_center().gap_1()
                                    .when(command.is_some() && !keys.is_empty(), |controls| {
                                        let command = command.clone().unwrap_or_default();
                                        let keys = keys.clone();
                                        let selected_when = when.clone();
                                        let choices = [
                                            (None, "いつでも"), (Some("list"), "一覧"),
                                            (Some("composer"), "入力欄"), (Some("palette"), "パレット"),
                                            (Some("settings"), "設定"), (Some("find"), "検索"),
                                            (Some("terminal"), "端末"),
                                        ];
                                        let rows = choices.into_iter().enumerate().map(|(index, (value, label))| {
                                            let selected = value.map(str::to_owned) == selected_when;
                                            let keys = keys.clone();
                                            let command = command.clone();
                                            let value = value.map(str::to_owned);
                                            ui::menu_row(("binding-when", index), None, label, selected, true, theme)
                                                .debug_selector(move || format!("binding-when-{label}"))
                                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                                    root.last_error = crate::keys::set_binding_when(&hisyocode_core::sys::home_dir(), &keys, &command, value.clone()).err();
                                                    root.settings.menu = None;
                                                    root.settings.data_generation += 1;
                                                    root.refresh_frame(cx);
                                                    cx.notify();
                                                })).into_any_element()
                                        }).collect();
                                        controls.child(settings_menu(
                                            &format!("{id}-when"), "適用条件",
                                            div().flex().items_center().gap_1()
                                                .text_size(theme::TEXT_SM)
                                                .text_color(rgb(theme.fg[1]))
                                                .child(when.as_deref().map(crate::keys::when_label).unwrap_or("いつでも"))
                                                .child(ui::icon(ui::Icon::ChevronDown, px(12.), theme.fg[1])),
                                            rows, settings, theme, cx,
                                        ))
                                    })
                                    .child(settings_menu(
                                        &id, &binding.shortcut,
                                        ui::kbd_badge(binding.shortcut.clone(), theme),
                                        actions, settings, theme, cx,
                                    )),
                                theme,
                            )
                            .when(index + 1 < bindings.len(), |row| {
                                row.border_b_1().border_color(rgb(theme.line))
                            })
                        }))
                }))
                .into_any_element()
        }
        "keys.reset" => {
            return div()
                .id(id)
                .mt(SP_8)
                .flex()
                .justify_end()
                .child(chip(
                    lang,
                    cx,
                    "settings-key-reset",
                    "すべて初期値に戻す",
                    theme,
                    "keys.reset",
                ))
                .into_any_element()
        }
        "connection-autostart" => toggle(
            cx,
            "settings-connection-autostart",
            label,
            settings.connection_enabled(),
            theme,
            "settings.toggleAutostart",
        )
        .into_any_element(),
        "server" => div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                setting_value(
                    if settings.switching() {
                        ui_label(lang, "切り替え中")
                    } else if settings.is_running() {
                        ui_label(lang, "待ち受け中")
                    } else {
                        ui_label(lang, "停止中")
                    },
                    theme,
                )
                .id("settings-server-status")
                .when_some(settings.addr.clone(), |status, addr| {
                    status.tooltip(theme::tooltip(addr))
                }),
            )
            .child(toggle(
                cx,
                "settings-server-toggle",
                label,
                settings.server_toggle_on(),
                theme,
                if settings.server_toggle_on() {
                    "settings.stop"
                } else {
                    "settings.start"
                },
            ))
            .into_any_element(),
        "listen-scope" => div().flex().items_center().gap_2()
            .child(toggle(cx, "settings-lan", label, settings.lan, theme, "settings.toggleLan"))
            .into_any_element(),
        "listen-address" => div().flex().flex_col().items_end().gap_1()
            .child(lan_ip_row(settings, theme, cx))
            .into_any_element(),
        "phone-apns" => {
            let configured = hisyocode_server::phone::phone_push::configured(&hisyocode_core::sys::home_dir());
            div().flex().gap_1()
                .child(control_button("phone-apns-import", ui_label(lang, "APNs 設定を開く"), false, theme)
                    .on_click(cx.listener(|_, _: &gpui::ClickEvent, _, cx| {
                        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true, directories: false, multiple: false, prompt: Some("APNs 設定".into()),
                        });
                        cx.spawn(async move |this, cx| {
                            let result = match paths.await {
                                Ok(Ok(Some(paths))) => cx.background_executor().spawn(async move {
                                    paths.first().and_then(|path| hisyocode_server::phone::phone_push::import(
                                        &hisyocode_core::sys::home_dir(), path).err())
                                }).await,
                                Ok(Err(_)) => Some("APNs 設定を開けません".into()),
                                _ => return,
                            };
                            let _ = this.update(cx, |root, cx| { root.last_error = result; cx.notify(); });
                        }).detach();
                    })))
                .when(configured, |row| row.child(control_button("phone-apns-disable", ui_label(lang, "解除"), false, theme)
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = hisyocode_server::phone::phone_push::disable(&hisyocode_core::sys::home_dir()).err();
                        cx.notify();
                    }))))
                .into_any_element()
        }
        "link-url" => {
            let can_issue = settings.is_running() && settings.lan;
            let url = settings.link_url.clone();
            let mut actions =
                vec![
                    ui::menu_row("remote.link", None, ui_label(lang, "URL を入力"), false, true, theme)
                        .debug_selector(|| "remote.link".into())
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, window, cx| {
                            root.settings.menu = None;
                            root.activate_from_button("remote.link", window, cx);
                        }))
                        .into_any_element(),
                ];
            actions.push(
                ui::menu_row("remote.sshCandidates", None, ui_label(lang, "SSH 設定から候補を見る"), false, true, theme)
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.settings.menu = None;
                        root.discover_ssh_hosts(None, cx);
                    }))
                    .into_any_element(),
            );
            if settings.is_running() {
                actions.push(
                    ui::menu_row("remote.sshLink", None, ui_label(lang, "SSH 用の接続 URL を出す"), false, true, theme)
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                            root.settings.menu = None;
                            root.settings.error = root.settings.issue_ssh_link_url().err();
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            if settings.lan {
                actions.push(
                    ui::menu_row(
                        "settings-link-url",
                        None,
                        if can_issue {
                            ui_label(lang, "接続用 URL を出す")
                        } else {
                            ui_label(lang, "接続サーバーを起動")
                        },
                        false,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.settings.menu = None;
                        let result = if can_issue {
                            root.dispatch("settings.link")
                        } else {
                            root.dispatch("settings.start")
                        };
                        root.settings.error = result.err();
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            } else {
                actions.push(
                    ui::menu_row(
                        "settings-lan-start",
                        None,
                        ui_label(lang, "ほかの端末からの接続を有効にして起動"),
                        false,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                        root.settings.menu = None;
                        let result = root
                            .dispatch("settings.toggleLan")
                            .and_then(|_| root.dispatch("settings.start"));
                        root.settings.error = result.err();
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            }
            let controls = div()
                .flex()
                .min_w_0()
                .items_center()
                .justify_end()
                .gap(SP_2)
                .when_some(url, |row, url| {
                    row.child(
                        control_button("settings-link-url-copy", ui_label(lang, "URL をコピー"), false, theme)
                            .tooltip(theme::tooltip(url.clone()))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                            }),
                    )
                })
                .child(settings_menu(
                    "settings-peer-menu",
                    ui_label(lang, "他の PC をつなぐ"),
                    div().child(ui_label(lang, "つなぐ")),
                    actions,
                    settings,
                    theme,
                    cx,
                ));
            div().flex().flex_col().min_w_0()
                .child(controls)
                .children(root.render_ssh_candidates(None, cx))
                .into_any_element()
        }
        "linked-pcs" => {
            return div()
                .id(id)
                .debug_selector(|| "settings-row-linked-pcs".into())
                .flex()
                .flex_col()
                .child(section_label(label, theme))
                .children(root.remotes.iter().map(|remote| {
                    let id = remote.remote.id.clone();
                    let connection = remote.connection_summary(lang);
                    let state = match (&remote.app_version, remote.is_updating()) {
                        (_, true) => format!("{connection} · {}", ui_label(lang, "更新中")),
                        (Some((version, _)), false) => format!("{connection} · {version}"),
                        (None, false) => connection,
                    };
                    let update = remote.outdated() && !remote.is_updating();
                    let update_id = id.clone();
                    let heading = setting_row(
                        remote.remote.name.clone(),
                        &state,
                        div().flex().items_center().gap(SP_2)
                            .when(update, |row| row.child(
                                control_button(format!("remote-update-{update_id}"), ui_label(lang, "更新"), false, theme)
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                        root.update_remote(update_id.clone(), cx);
                                    })),
                            ))
                            .child(control_button(format!("remote-unlink-{id}"), ui_label(lang, "外す"), false, theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.last_error = root.unlink_remote(id.clone()).err();
                                    cx.notify();
                                }))),
                        theme,
                    );
                    div().flex().flex_col().min_w_0()
                        .child(heading)
                        .child(root.render_remote_route_settings(remote, cx))
                        .children(root.render_ssh_candidates(Some(&remote.remote.id), cx))
                }))
                .children(data.links.iter().map(|link| {
                    let id = link.id.clone();
                    setting_row(
                        link.name.clone(),
                        "この PC への接続",
                        control_button(format!("linked-pc-revoke-{id}"), ui_label(lang, "外す"), false, theme)
                            .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                root.last_error = root.settings.revoke_link(&id).err();
                                root.refresh_frame(cx);
                                cx.notify();
                            })),
                        theme,
                    )
                }))
                .into_any_element()
        }
        "login-startup" => {
            let service = root.last_service.as_ref().unwrap_or(&data.service);
            div().flex().items_center().gap_2()
                .child(setting_value(service.label().trim_start_matches("常駐: ").to_owned(), theme))
                .child(toggle(cx, "settings-login-startup", label, service.registered, theme,
                    if service.registered { "service.remove" } else { "service.install" }))
                .into_any_element()
        }
        "history" => {
            if let Some(dropped) = root.last_prune {
                details = details.child(hint(format!("{dropped} 件の古い記録を削除しました"), theme));
            }
            div().flex().items_center().gap_2()
                .children(data.measured.as_ref().map(|data| setting_value(format!("{} 件", data.history_files), theme)))
                .child(chip(lang, cx, "storage-prune", "古い記録を消す", theme, "storage.prune"))
                .into_any_element()
        }
        "thread.export" => {
            if let Some(path) = &root.last_thread_export {
                let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                details = details.child(
                    crate::theme::single_line(name.into_owned())
                        .id("settings-thread-export-location").text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .tooltip(crate::theme::tooltip(path.display().to_string())),
                );
            }
            let enabled = root.can_export_thread();
            div().flex().gap(SP_2).children([
                ("settings-export-thread", ui_label(lang, "書き出す"), "thread.export"),
                ("settings-export-messages", ui_label(lang, "発言だけ"), "thread.exportMessages"),
            ].map(|(id, label, command)| {
                ui::compact_button(id, label, ButtonVariant::Secondary, false, enabled, theme)
                    .debug_selector(move || id.into())
                    .when(enabled, |button| button.on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                        root.last_error = root.dispatch(command).err();
                        cx.notify();
                    })))
            })).into_any_element()
        }
        "usage" => div()
            .flex()
            .items_center()
            .gap(SP_2)
            .when(!data.usage_summary.is_empty(), |row| {
                row.child(
                    setting_value(data.usage_summary.clone(), theme)
                        .debug_selector(|| "settings-usage-summary".into()),
                )
            })
            .child(chip(lang, cx, "usage.open", "開く", theme, "usage.open"))
            .into_any_element(),
        "version" => div()
            .flex()
            .items_center()
            .gap(SP_2)
            .child(setting_value(env!("CARGO_PKG_VERSION"), theme))
            .child(root.app_update_buttons(theme, cx))
            .into_any_element(),
        "update-channel" => {
            use hisyocode_core::update::release_update::{Channel, Prefs};
            let current = root.app_update_prefs();
            let choices = ui::segment_control("settings-update-channel", theme);
            choices
                .row([(Channel::Stable, "安定版"), (Channel::Beta, "先行版")].map(|(channel, label)| {
                    choices
                        .item(label, ui_label(lang, label), current.channel == channel, true)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_app_update_prefs(Prefs { channel, ..current }).err();
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "update-apply" => {
            use hisyocode_core::update::release_update::{Apply, Prefs};
            let current = root.app_update_prefs();
            let choices = ui::segment_control("settings-update-apply", theme);
            choices
                .row([(Apply::Notify, "確認して入れる"), (Apply::Auto, "自動で入れる")].map(|(apply, label)| {
                    choices
                        .item(label, ui_label(lang, label), current.apply == apply, true)
                        .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.last_error = root.set_app_update_prefs(Prefs { apply, ..current }).err();
                            cx.notify();
                        }))
                }))
                .into_any_element()
        }
        "log-path" => {
            let path = hisyocode_core::dlog::dir();
            let name = path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned();
            div()
                .flex()
                .items_center()
                .gap(SP_2)
                .child(
                    setting_value(name, theme)
                        .id("settings-log-path-tooltip")
                        .tooltip(theme::tooltip(path.display().to_string())),
                )
                .child(
                    control_button("settings-open-logs", ui_label(lang, "開く"), false, theme).on_click(
                        cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                            root.open_external_path(path.clone());
                            cx.notify();
                        }),
                    ),
                )
                .into_any_element()
        }
        "diagnostics.export" => {
            if let Some(path) = &root.last_export {
                details = details.child(hint(
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    theme,
                ));
            }
            chip(lang, cx, "settings-export", ui_label(lang, "書き出す"), theme, "diagnostics.export").into_any_element()
        }
        "project.identity" => {
            let meta = root.settings_cwd().and_then(|cwd| hisyocode_core::project::project_meta::get(&frame.projects, cwd));
            let pin = if meta.is_some_and(|meta| meta.pin) { ("project.unpin", settings_catalog::project_pin(true)) } else { ("project.pin", settings_catalog::project_pin(false)) };
            let archive = if meta.is_some_and(|meta| meta.archived) { ("project.unarchive", settings_catalog::project_archive(true)) } else { ("project.archive", settings_catalog::project_archive(false)) };
            commands(lang, cx, &[("project.setName", settings_catalog::PROJECT_NAME), ("project.setIcon", settings_catalog::PROJECT_ICON), pin, archive], theme).into_any_element()
        }
        "repository" => {
            if root.settings_project_path() == data.project_cwd {
                details = details.children(data.repositories.iter().enumerate().map(
                    |(index, repository)| {
                        let path = repository.path.display().to_string();
                        let name = repository
                            .path
                            .file_name()
                            .unwrap_or(repository.path.as_os_str())
                            .to_string_lossy()
                            .into_owned();
                        let actions = [
                            ("project.removeRepo", "外す"),
                            ("project.addExclude", ui_label(lang, "除外")),
                        ]
                        .map(|(command, label)| {
                            let path = path.clone();
                            ui::menu_row(command, None, ui_label(lang, label), false, true, theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.settings.menu = None;
                                    root.last_error = root.command_with_value(command, &path).err();
                                    root.refresh_frame(cx);
                                    cx.notify();
                                }))
                                .into_any_element()
                        })
                        .into_iter()
                        .collect();
                        setting_row(
                            div()
                                .id(SharedString::from(format!("repository-{index}")))
                                .tooltip(theme::tooltip(path))
                                .child(name),
                            if repository.excluded { ui_label(lang, "除外") } else { "" },
                            settings_menu(
                                &format!("repository-menu-{index}"),
                                "リポジトリの操作",
                                ui::icon(Icon::Ellipsis, SP_4, theme.fg[1]),
                                actions,
                                settings,
                                theme,
                                cx,
                            ),
                            theme,
                        )
                    },
                ));
            }
            let actions = [
                ("repo.clone", "リポジトリを複製"),
                ("repo.init", "リポジトリを新規作成"),
                ("repo.publish", ui_label(lang, "リモートへ公開")),
                ("git.login", "Git ホストへログイン"),
            ]
            .map(|(command, label)| {
                ui::menu_row(command, None, ui_label(lang, label), false, true, theme)
                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                        root.settings.menu = None;
                        root.activate_from_button(command, window, cx);
                    }))
                    .into_any_element()
            })
            .into_iter()
            .collect();
            div()
                .flex()
                .items_center()
                .gap(SP_2)
                .child(crate::root::command_button(
                    cx,
                    "project.addRepo",
                    ui_label(lang, "追加"),
                    theme,
                ))
                .child(settings_menu(
                    "repository-menu",
                    "リポジトリのその他の操作",
                    ui::icon(Icon::Ellipsis, SP_4, theme.fg[1]),
                    actions,
                    settings,
                    theme,
                    cx,
                ))
                .into_any_element()
        }
        "diff-comments" => {
            details = details.children(frame.comments.iter().map(|comment| {
                setting_row(format!("{}:{}", comment.file, comment.line), &comment.body,
                    value_button(lang, cx, "diff.deleteComment", "消す", comment.id.clone(), theme), theme)
            }));
            div().into_any_element()
        }
        "project-actions" => {
            if data.project_cwd.is_some() && root.settings_project_path() == data.project_cwd {
                details =
                    details
                        .child(setting_row(
                            ui_label(lang, "このフォルダで定期実行とイベントからの自動実行を許可"),
                            "",
                            toggle_switch(
                                "settings-action-permission",
                                ui_label(lang, "このフォルダで定期実行とイベントからの自動実行を許可"),
                                data.actions_allowed,
                                theme,
                            )
                            .on_click(cx.listener(
                                |root, _: &gpui::ClickEvent, _, cx| {
                                    root.last_error = if root.frame_data().settings.actions_allowed
                                    {
                                        root.revoke_project_actions()
                                    } else {
                                        root.allow_project_actions()
                                    }
                                    .err();
                                    cx.notify();
                                },
                            )),
                            theme,
                        ))
                        .children(data.project_actions.iter().enumerate().map(
                            |(index, action)| {
                                let actions = [
                                    ("action.run", ui_label(lang, "実行")),
                                    ("action.start", ui_label(lang, "起動")),
                                    ("action.setWhen", ui_label(lang, "実行タイミングを変更")),
                                    ("action.remove", "削除"),
                                ]
                                .map(|(command, label)| {
                                    let id = action.id.clone();
                                    ui::menu_row(command, None, ui_label(lang, label), false, true, theme)
                                        .on_click(cx.listener(
                                            move |root, _: &gpui::ClickEvent, window, cx| {
                                                root.settings.menu = None;
                                                root.activate_from_button(command, window, cx);
                                                root.palette.edit_query(id.clone());
                                            },
                                        ))
                                        .into_any_element()
                                })
                                .into_iter()
                                .collect();
                                setting_row(
                                    action.label.clone(),
                                    match action.when.as_deref() { Some("settle") => "完了時に実行", Some("terminal") => "端末を開いたときに実行", Some("worktree") => "worktree 作成時に実行", _ => "" },
                                    settings_menu(
                                        &format!("project-action-{index}"),
                                        "アクションの操作",
                                        ui::icon(Icon::Ellipsis, SP_4, theme.fg[1]),
                                        actions,
                                        settings,
                                        theme,
                                        cx,
                                    ),
                                    theme,
                                )
                            },
                        ));
            }
            commands(lang, cx, &[("action.add", "追加")], theme).into_any_element()
        }
        "worktree-include" => {
            if data.project_cwd.is_some() {
                details = details.children(data.worktree_includes.iter().cloned().map(|pattern| {
                    setting_row(pattern.clone(), "", value_button(lang, cx, "worktree.removeInclude", "削除", pattern, theme), theme)
                }));
                if data.worktree_include_exists {
                    commands(lang, cx, &[("worktree.addInclude", "追加"), ("worktree.openInclude", "ファイルを開く")], theme).into_any_element()
                } else {
                    commands(lang, cx, &[("worktree.addInclude", "追加")], theme).into_any_element()
                }
            } else { div().into_any_element() }
        }
        "running-servers" => {
            details = details.children(root.running_server_ids().into_iter().map(|id| {
                setting_row(id.clone(), "", value_button(lang, cx, "action.stop", "停止", id, theme), theme)
            }));
            div().into_any_element()
        }
        "provider-config" => commands(lang, cx, &[
            ("instructions.edit", "指示ファイルを編集"), ("hooks.edit", "フックを編集"),
        ], theme).into_any_element(),
        "deepseek-harness" => {
            details = details.child(deepseek_settings(root, cx, theme));
            div().into_any_element()
        }
        "automation" => commands(lang, cx, &[("automation.open", "自動化を管理")], theme).into_any_element(),
        "schedule" => commands(lang, cx, &[("schedule.open", "定期実行を管理")], theme).into_any_element(),
        "issues" => {
            if let Some(issues) = root.project_issues() {
                details = details.child(hint(issues.to_owned(), theme));
            }
            commands(lang, cx, &[("issue.list", "一覧を取得"), ("issue.create", "作成")], theme).into_any_element()
        }
        "settings.resetProject" => commands(lang, cx, &[("settings.resetProject", "全体設定に戻す")], theme).into_any_element(),
        command => {
            let key = row.layered().unwrap_or_else(|| unreachable!("unknown setting {command}"));
            let on = if let Some(flag) = frame.resolved.as_ref().and_then(|resolved| resolved.get(key)) {
                subtitle = settings_catalog::layer_description(description, flag);
                if lang == UiLanguage::En {
                    subtitle = subtitle.replace(settings_catalog::PROJECT_ONLY, ui_label(lang, settings_catalog::PROJECT_ONLY));
                }
                flag.value
            } else {
                hisyocode_core::settings::settings_layers::LayerPatch::from(features).get(key).unwrap()
            };
            toggle(cx, command, label, on, theme, command).into_any_element()
        }
    };
    let caption = div().when(id != "provider-status", |title| title.child(label));
    #[cfg(test)]
    let caption = crate::theme::hover_test::measure_label(caption, label.into());
    let label = caption.when_some(
        (id == "listen-scope")
            .then(|| connection_error(settings, id))
            .flatten(),
        |label, error| {
            label.child(ui::surface_motion(
                "connection-error",
                hint(format_error(lang, &error), theme).text_color(rgb(theme.danger)),
                theme::MOTION_FAST,
                Pixels::ZERO,
            ))
        },
    );
    let row = setting_row(label, &subtitle, control, theme);
    div()
        .id(id)
        .debug_selector(move || format!("settings-row-{id}"))
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .child(row)
        .child(details)
        .into_any_element()
}
