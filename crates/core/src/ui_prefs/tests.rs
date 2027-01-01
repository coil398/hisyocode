#[test]
fn language_round_trips_and_defaults_for_existing_preferences() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(load(home.path()).language, UiLanguage::Ja);
    for lang in UiLanguage::ALL {
        let prefs = UiPrefs { language: lang, ..Default::default() };
        assert_eq!(UiLanguage::from_code(lang.code()), Some(lang));
        save(home.path(), &prefs).unwrap();
        assert_eq!(load(home.path()), prefs);
    }
    assert_eq!(UiLanguage::from_code("fr"), None);

    let mut old = serde_json::to_value(UiPrefs::default()).unwrap();
    let object = old.as_object_mut().unwrap();
    object.remove("language");
    object.insert("keep_awake".into(), serde_json::json!(false));
    std::fs::write(path(home.path()), old.to_string()).unwrap();
    let prefs = load(home.path());
    assert_eq!(prefs.language, UiLanguage::Ja);
    assert!(!prefs.keep_awake);
}

use super::*;

#[test]
fn notification_preferences_default_round_trip_and_allow_by_kind() {
    use crate::desktop::notify::Kind;
    let mut prefs = NotifyPrefs::default();
    assert_eq!(prefs.completed, CompletedNotify::OtherThread);
    assert!(prefs.approval && prefs.question && prefs.failed);
    assert!(prefs.allows(Kind::Completed, false));
    assert!(!prefs.allows(Kind::Completed, true));
    assert!(prefs.allows(Kind::Approval, false));
    assert!(!prefs.allows(Kind::Approval, true));
    assert!(prefs.allows(Kind::Question, false));
    assert!(!prefs.allows(Kind::Question, true));
    assert!(prefs.allows(Kind::Failed, false));
    assert!(!prefs.allows(Kind::Failed, true));
    assert!(prefs.allows(Kind::Other, false));
    assert!(!prefs.allows(Kind::Other, true));
    prefs.completed = CompletedNotify::Always;
    assert!(prefs.allows(Kind::Completed, true));
    prefs.completed = CompletedNotify::Off;
    assert!(!prefs.allows(Kind::Completed, false));
    prefs.completed = CompletedNotify::OtherThread;
    prefs.approval = false;
    prefs.question = false;
    prefs.failed = false;
    assert!(!prefs.allows(Kind::Approval, false));
    assert!(!prefs.allows(Kind::Question, false));
    assert!(!prefs.allows(Kind::Failed, false));
    let encoded = serde_json::to_vec(&prefs).unwrap();
    assert_eq!(serde_json::from_slice::<NotifyPrefs>(&encoded).unwrap(), prefs);
    let mut ui = UiPrefs::default();
    ui.notify = prefs;
    assert_eq!(serde_json::from_str::<UiPrefs>(&serde_json::to_string(&ui).unwrap()).unwrap(), ui);
}

fn tmp() -> PathBuf {
    tempfile::Builder::new()
        .prefix("hisyocode-uiprefs-")
        .tempdir()
        .unwrap()
        .keep()
}

#[test]
fn screen_reader_announce_defaults_off_and_round_trips() {
    let home = tmp();
    let mut prefs: UiPrefs = serde_json::from_str("{}").unwrap();
    assert!(!prefs.screen_reader_announce);
    for enabled in [true, false] {
        prefs.screen_reader_announce = enabled;
        save(&home, &prefs).unwrap();
        assert_eq!(load(&home).screen_reader_announce, enabled);
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn popout_and_lsp_prefs_default_clamp_and_round_trip() {
    let mut prefs: UiPrefs = serde_json::from_str(r#"{"right_panel":{"tab":"lsp"},"popout":{"split_ratio":0.95}}"#).unwrap();
    assert_eq!(prefs.right_panel.tab, PanelTab::Lsp);
    assert_eq!(prefs.popout.sidebar_width, 300);
    assert!(!prefs.popout.split_open);
    assert_eq!(prefs.popout.split_axis, SplitAxisPref::Horizontal);
    assert_eq!(prefs.popout.split_ratio, 0.8);
    assert_eq!(clamp_split_ratio(0.05), 0.2);
    assert_eq!(clamp_split_ratio(f32::NAN), 0.5);

    assert_eq!(prefs.lsp.start_mode, LspStartMode::OnDemand);
    assert_eq!(prefs.lsp.idle_timeout_minutes, 10);
    assert_eq!(prefs.lsp.max_running, 3);
    assert!(prefs.lsp.disabled_servers.is_empty());
    assert!(prefs.lsp.auto_install);
    assert!(!prefs.lsp.prefer_managed);
    assert!(prefs.lsp.disabled_project_servers.is_empty());
    assert!(prefs.lsp.approved_project_commands.is_empty());

    prefs.popout.bounds = Some(WindowBoundsPref {
        x: 10.0,
        y: 20.0,
        width: 1000.0,
        height: 700.0,
        display_id: Some(2),
    });
    prefs.popout.split_open = true;
    prefs.popout.split_axis = SplitAxisPref::Vertical;
    prefs.popout.split_ratio = 0.4;
    prefs.lsp.start_mode = LspStartMode::OnOpen;
    prefs.lsp.idle_timeout_minutes = 0;
    prefs.lsp.max_running = 5;
    prefs.lsp.disabled_servers = vec!["pyright".into()];
    prefs.lsp.auto_install = false;
    prefs.lsp.prefer_managed = true;
    prefs
        .lsp
        .disabled_project_servers
        .insert("/repo/a".into(), vec!["zls".into()]);
    prefs
        .lsp
        .approved_project_commands
        .insert("/repo/a".into(), vec!["custom-ls:./scripts/ls".into()]);

    let raw = serde_json::to_string(&prefs).unwrap();
    assert_eq!(serde_json::from_str::<UiPrefs>(&raw).unwrap(), prefs);

    // Existing saved JSON without the new LSP fields uses defaults.
    let legacy: UiPrefs = serde_json::from_str(
        r#"{"lsp":{"start_mode":"manual","idle_timeout_minutes":5,"max_running":2,"disabled_servers":["gopls"]}}"#,
    )
    .unwrap();
    assert_eq!(legacy.lsp.start_mode, LspStartMode::Manual);
    assert!(legacy.lsp.auto_install);
    assert!(!legacy.lsp.prefer_managed);
    assert!(legacy.lsp.disabled_project_servers.is_empty());
    assert!(legacy.lsp.approved_project_commands.is_empty());
}

#[test]
fn text_size_defaults_to_standard_and_round_trips() {
    let home = tmp();
    save(&home, &UiPrefs::default()).unwrap();
    fs::write(path(&home), r#"{"show_working":false}"#).unwrap();
    let mut prefs = load(&home);
    assert_eq!(prefs.text_size, TextSize::Standard);
    assert!(!prefs.show_working);
    for text_size in TextSize::ALL {
        prefs.text_size = text_size;
        save(&home, &prefs).unwrap();
        assert_eq!(load(&home), prefs);
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn transcript_detail_defaults_and_round_trips() {
    let home = tmp();
    fs::create_dir_all(path(&home).parent().unwrap()).unwrap();
    fs::write(path(&home), "{}").unwrap();
    let mut prefs = load(&home);
    assert_eq!(prefs.transcript_detail, TranscriptDetail::Replies);
    for (mode, value) in TranscriptDetail::ALL.into_iter().zip(["replies", "thinking", "tools"]) {
        prefs.transcript_detail = mode;
        save(&home, &prefs).unwrap();
        assert_eq!(load(&home), prefs);
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(path(&home)).unwrap()).unwrap();
        assert_eq!(saved["transcript_detail"], value);
    }
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn resources_defaults_on_and_round_trips() {
    let home = tmp();
    fs::create_dir_all(path(&home).parent().unwrap()).unwrap();
    fs::write(path(&home), "{}").unwrap();
    let mut prefs = load(&home);
    assert!(prefs.show_resources);
    prefs.show_resources = false;
    save(&home, &prefs).unwrap();
    assert!(!load(&home).show_resources);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn composer_wysiwyg_defaults_on_and_round_trips() {
    let home = tmp();
    assert!(load(&home).composer_wysiwyg);
    fs::create_dir_all(path(&home).parent().unwrap()).unwrap();
    fs::write(path(&home), "{}").unwrap();
    let mut prefs = load(&home);
    assert!(prefs.composer_wysiwyg);
    prefs.composer_wysiwyg = false;
    save(&home, &prefs).unwrap();
    assert!(!load(&home).composer_wysiwyg);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn running_heading_defaults_on_and_round_trips() {
    let home = tmp();
    assert!(load(&home).show_working);
    let mut prefs = UiPrefs::default();
    prefs.show_working = false;
    save(&home, &prefs).unwrap();
    assert!(!load(&home).show_working);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn usage_tab_and_storage_cleanup_preferences_round_trip() {
    let home = tmp();
    let mut prefs = load(&home);
    assert_eq!(prefs.usage_tab, UsageTab::Trend);
    assert!(prefs.storage_auto_cleanup);
    prefs.usage_tab = UsageTab::Limits;
    prefs.storage_auto_cleanup = false;
    prefs.storage_cleanup_at = Some(1234);
    save(&home, &prefs).unwrap();
    let loaded = load(&home);
    assert_eq!(loaded.usage_tab, UsageTab::Limits);
    assert!(!loaded.storage_auto_cleanup);
    assert_eq!(loaded.storage_cleanup_at, Some(1234));
    let _ = fs::remove_dir_all(home);
}

#[test]
fn worktree_cleanup_defaults_and_round_trips() {
    let home = tmp();
    let defaults = WorktreeCleanupPrefs { archive_on_thread_archive: true, max_kept: 10, max_age_days: 7 };
    assert_eq!(load(&home).worktree_cleanup, defaults);
    let old: UiPrefs = serde_json::from_str("{}").unwrap();
    assert_eq!(old.worktree_cleanup, defaults);
    let updated = WorktreeCleanupPrefs { archive_on_thread_archive: false, max_kept: 0, max_age_days: 30 };
    set_worktree_cleanup(&home, updated).unwrap();
    assert_eq!(load(&home).worktree_cleanup, updated);
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn cache_expiry_requires_an_enabled_provider_elapsed_ttl_and_large_context() {
    let mut prefs = CacheCompactPrefs::default();
    let last = 10_000;
    let ttl = u64::from(prefs.claude_minutes) * 60_000;
    let limit = prefs.min_tokens;
    assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last + ttl), None);
    assert_eq!(prefs.expired_cache_cutoff("claude", limit, last, last + ttl + 1), None);
    assert_eq!(prefs.expired_cache_cutoff("claude", limit - 1, last, last + ttl + 1), None);
    assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last + ttl + 1), Some(last + 1));
    assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last - 1), None);
    for provider in ["codex", "opencode", "agy", "cursor"] {
        assert_eq!(prefs.expired_cache_cutoff(provider, limit + 1, last, last + ttl + 1), None);
    }
    prefs.codex_enabled = true;
    prefs.opencode_enabled = true;
    prefs.antigravity_enabled = true;
    assert_eq!(prefs.expired_cache_cutoff("codex", limit + 1, last, last + 30 * 60_000 + 1), Some(last + 1));
    assert_eq!(prefs.expired_cache_cutoff("opencode", limit + 1, last, last + 5 * 60_000 + 1), Some(last + 1));
    assert_eq!(prefs.expired_cache_cutoff("agy", limit + 1, last, last + 60 * 60_000), None);
    assert_eq!(prefs.expired_cache_cutoff("agy", limit + 1, last, last + 60 * 60_000 + 1), Some(last + 1));
    prefs.antigravity_minutes = 45;
    assert_eq!(prefs.expired_cache_cutoff("agy", limit + 1, last, last + 45 * 60_000 + 1), Some(last + 1));
    assert_eq!(prefs.expired_cache_cutoff("grok", limit + 1, last, last + ttl + 1), None);
    prefs.enabled = false;
    assert_eq!(prefs.expired_cache_cutoff("claude", limit + 1, last, last + ttl + 1), None);
    assert_eq!(prefs.expired_cache_cutoff("codex", limit + 1, last, last + 30 * 60_000 + 1), Some(last + 1));
}

#[test]
fn cache_compact_defaults_for_existing_prefs_and_round_trips() {
    let home = tmp();
    let mut prefs: UiPrefs = serde_json::from_str(r#"{"shift_enter_sends":true}"#).unwrap();
    assert!(prefs.shift_enter_sends);
    assert_eq!(prefs.cache_compact, CacheCompactPrefs::default());

    let file = path(&home);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, r#"{
            "cache_compact": {
                "enabled": false, "min_tokens": 100000, "claude_minutes": 5,
                "codex_enabled": true, "codex_minutes": 35,
                "opencode_enabled": true, "opencode_minutes": 15
            }
        }"#).unwrap();
    prefs = load(&home);
    assert_eq!(prefs.cache_compact, CacheCompactPrefs {
        enabled: false,
        min_tokens: 100_000,
        claude_minutes: 5,
        codex_enabled: true,
        codex_minutes: 35,
        opencode_enabled: true,
        opencode_minutes: 15,
        antigravity_enabled: false,
        antigravity_minutes: 60,
    });
    prefs.cache_compact.antigravity_enabled = true;
    prefs.cache_compact.antigravity_minutes = 45;
    save(&home, &prefs).unwrap();
    assert_eq!(load(&home), prefs);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn last_permission_is_kept_per_provider_and_survives_reload() {
    use crate::session::PermissionMode;
    let home = tmp();
    let mut prefs = load(&home);
    assert_eq!(prefs.last_permission("claude"), None);
    assert!(prefs.remember_permission("claude", PermissionMode::Auto));
    assert!(!prefs.remember_permission("claude", PermissionMode::Auto));
    assert!(prefs.remember_permission("codex", PermissionMode::AutoReview));
    save(&home, &prefs).unwrap();
    let loaded = load(&home);
    assert_eq!(loaded.last_permission("claude"), Some(PermissionMode::Auto));
    assert_eq!(loaded.last_permission("codex"), Some(PermissionMode::AutoReview));
    // そのプロバイダーで選べないものは使わない。
    let mut prefs = loaded;
    prefs.remember_permission("opencode", PermissionMode::Auto);
    assert_eq!(prefs.last_permission("opencode"), None);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn side_choice_is_saved_and_loaded() {
    let home = tmp();
    let mut prefs = UiPrefs::default();
    prefs.side.width = Some(440);
    prefs.side.provider = Some(crate::agent::ProviderId("claude".into()));
    prefs.side.providers.insert("claude".into(), SideProviderChoice {
        model: Some("opus".into()),
        effort: Some("high".into()),
        permission: Some(crate::session::PermissionMode::Auto),
    });
    prefs.side.watch = true;
    prefs.side.carry_over = true;
    save(&home, &prefs).unwrap();
    assert_eq!(load(&home).side, prefs.side);
    let _ = fs::remove_dir_all(home);
}

#[test]
fn last_permission_falls_back_to_previous_new_thread_choice() {
    use crate::session::PermissionMode;
    let mut prefs = UiPrefs::default();
    prefs.new_thread = Some(NewThreadChoice {
        account_profile: None,
        location: crate::agent::location::Location::Native,
        remote: None,
        provider: Some(crate::agent::ProviderId("claude".into())),
        model: None,
        effort: None,
        permission: PermissionMode::Auto,
        service_tier: None,
        ultracode: Default::default(),
    });
    assert_eq!(prefs.last_permission("claude"), Some(PermissionMode::Auto));
    assert_eq!(prefs.last_permission("codex"), None);
    prefs.remember_permission("claude", PermissionMode::AutoEdits);
    assert_eq!(prefs.last_permission("claude"), Some(PermissionMode::AutoEdits));
}

#[test]
fn picked_permission_ignores_unselected_new_thread_default() {
    use crate::session::PermissionMode;
    let mut prefs = UiPrefs::default();
    prefs.new_thread = Some(NewThreadChoice {
        account_profile: None,
        location: crate::agent::location::Location::Native,
        remote: None,
        provider: Some(crate::agent::ProviderId("claude".into())),
        model: None,
        effort: None,
        permission: PermissionMode::Auto,
        service_tier: None,
        ultracode: Default::default(),
    });
    assert_eq!(prefs.picked_permission("claude"), None);
    prefs.remember_permission("claude", PermissionMode::AutoEdits);
    assert_eq!(prefs.picked_permission("claude"), Some(PermissionMode::AutoEdits));
}

#[test]
fn thread_info_collapse_defaults_open_and_persists() {
    let home = tmp();
    let mut prefs: UiPrefs = serde_json::from_str(r#"{"thread_info":{"visible":true}}"#).unwrap();
    assert!(!prefs.thread_info.collapsed);
    prefs.thread_info.collapsed = true;
    prefs.thread_info.expanded = false;
    save(&home, &prefs).unwrap();
    assert!(load(&home).thread_info.collapsed);
    assert!(!load(&home).thread_info.expanded);
    prefs.thread_info.collapsed = false;
    prefs.thread_info.expanded = true;
    save(&home, &prefs).unwrap();
    assert!(load(&home).thread_info.expanded);
    let _ = fs::remove_dir_all(&home);
}
