use std::fs;

use super::*;
use crate::root::{PanelTab, ThreadKey, tests::session};
use hisyocode_core::{
    i18n::ui_label,
    session::{AgentKind, TurnStatus},
    ui_prefs::UiLanguage,
};

fn root(home: &Path, project: &Path) -> RootView {
    let mut thread = session("provider-config", "Config", TurnStatus::Completed);
    thread.agent = AgentKind::Claude;
    thread.cwd = Some(project.to_path_buf());
    let mut root = RootView::with_sessions(vec![thread]);
    root.term_base = Some(home.to_path_buf());
    root.list.select(0);
    root.fill.prefs.language = UiLanguage::En;
    root
}

fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    cx.run_until_parked();
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.run_until_parked();
}

#[gpui::test]
fn instruction_files_save_with_keyboard_and_keep_separate_undo(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("repo");
    fs::create_dir_all(project.join(".claude")).unwrap();
    fs::create_dir(project.join(".git")).unwrap();
    fs::write(project.join("CLAUDE.md"), "first\nsecond").unwrap();
    fs::write(project.join(".claude/CLAUDE.md"), "first\nsecond").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = root(home.path(), &project);
        root.show_panel_tab(PanelTab::Prompts);
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
    click(cx, "instructions.edit");
    assert!(cx.debug_bounds("provider-config-dialog").is_some());
    view.update(cx, |root, cx| {
        let dialog = root.provider_config.as_ref().unwrap();
        let index = dialog
            .instructions()
            .unwrap()
            .iter()
            .position(|f| f.source.folder == project)
            .unwrap();
        root.provider_config_action(Action::Instruction(index, 0), cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-a a enter b up down");
    view.read_with(cx, |root, _| {
        assert_eq!(root.panel_tab(), Some(PanelTab::Prompts));
        assert_eq!(root.provider_config_text(Field::Text), "a\nb");
    });
    cx.simulate_keystrokes("ctrl-z ctrl-shift-z tab");
    view.read_with(cx, |root, _| assert_eq!(root.provider_config_field(), None));
    cx.simulate_keystrokes("shift-tab");
    view.read_with(cx, |root, _| {
        assert_eq!(root.provider_config_field(), Some(Field::Text))
    });
    cx.simulate_keystrokes("tab enter");
    assert_eq!(
        fs::read_to_string(project.join(".claude/CLAUDE.md")).unwrap(),
        "a\nb"
    );
    view.update(cx, |root, cx| {
        let dialog = root.provider_config.as_ref().unwrap();
        let index = dialog
            .instructions()
            .unwrap()
            .iter()
            .position(|f| f.source.folder == project)
            .unwrap();
        root.provider_config_action(Action::Instruction(index, 1), cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-z ctrl-shift-z up down");
    view.read_with(cx, |root, _| {
        assert_eq!(root.provider_config_text(Field::Text), "first\nsecond")
    });
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |root, _| assert!(root.provider_config.is_none()));
}

#[gpui::test]
fn instruction_editor_owns_keys_until_it_returns_focus_to_the_split_conversation(
    cx: &mut gpui::TestAppContext,
) {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("repo");
    fs::create_dir_all(project.join(".git")).unwrap();
    fs::write(project.join("CLAUDE.md"), "seed").unwrap();
    let mut companion = session("companion", "Companion", TurnStatus::Completed);
    companion.agent = AgentKind::Claude;
    companion.cwd = Some(project.clone());
    let key = ThreadKey::of(&companion);
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = root(home.path(), &project);
        root.list.sessions.push(companion);
        root.request_conversation("conversation.split", Some(key.clone())).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(900.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("conversation-companion").is_some());
    view.read_with(cx, |root, _| assert!(root.companion_owns_focus()));
    cx.simulate_input("companion draft");
    view.update(cx, |root, cx| {
        assert_eq!(root.conversation_draft(&key).draft, "companion draft");
        root.show_panel_tab(PanelTab::Prompts);
        cx.notify();
    });
    click(cx, "instructions.edit");
    view.update(cx, |root, cx| {
        assert_eq!(root.focus, Focus::Settings);
        assert!(!root.companion_owns_focus());
        let index = root.provider_config.as_ref().unwrap().instructions().unwrap()
            .iter().position(|folder| folder.source.folder == project).unwrap();
        root.provider_config_action(Action::Instruction(index, 0), cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-a a enter b tab");
    view.read_with(cx, |root, _| {
        assert_eq!(root.provider_config_text(Field::Text), "a\nb");
        assert_eq!(root.provider_config_field(), None);
        assert_eq!(root.conversation_draft(&key).draft, "companion draft");
        assert!(root.composer.draft.is_empty());
    });
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |root, _| {
        assert!(root.provider_config.is_none());
        assert!(root.companion_owns_focus());
    });
    cx.simulate_input(" restored");
    view.read_with(cx, |root, _| {
        assert_eq!(root.conversation_draft(&key).draft, "companion draft restored");
    });
    assert_eq!(fs::read_to_string(project.join("CLAUDE.md")).unwrap(), "seed");
}

#[gpui::test]
fn hook_form_adds_prompt_edits_the_same_record_and_deletes(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("repo");
    fs::create_dir(&project).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = root(home.path(), &project);
        root.show_panel_tab(PanelTab::Hooks);
        root
    });
    cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
    click(cx, "hooks.edit");
    view.update(cx, |root, cx| {
        root.provider_config_action(Action::HookSource(2), cx);
        root.provider_config_action(Action::Hook(None), cx);
        root.provider_config_action(Action::HookKind(Kind::Prompt), cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-s");
    view.read_with(cx, |root, _| {
        let error = root.provider_config.as_ref().unwrap().error.unwrap();
        assert_eq!(
            root.label(error),
            "Enter an event supported by this hook type"
        );
    });
    cx.simulate_input("Stop");
    cx.simulate_keystrokes("tab tab");
    cx.simulate_input("Review");
    cx.simulate_keystrokes("enter j up down ctrl-z ctrl-shift-z tab");
    view.read_with(cx, |root, _| {
        assert_eq!(root.provider_config_text(Field::Action), "Review\nj");
        assert_eq!(root.provider_config_field(), Some(Field::Timeout));
        assert_eq!(root.panel_tab(), Some(PanelTab::Hooks));
    });
    cx.simulate_input("20");
    cx.simulate_keystrokes("ctrl-s");
    let path = project.join(".claude/settings.local.json");
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["hooks"]["Stop"][0]["hooks"][0]["prompt"], "Review\nj");
    assert_eq!(saved["hooks"]["Stop"][0]["hooks"][0]["timeout"], 20);
    view.update(cx, |root, cx| {
        root.provider_config_action(Action::Hook(Some(0)), cx)
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-z tab tab ctrl-z ctrl-shift-z");
    view.read_with(cx, |root, _| {
        assert_eq!(root.provider_config_text(Field::Action), "Review\nj")
    });
    cx.simulate_keystrokes("ctrl-a k ctrl-s");
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["hooks"]["Stop"][0]["hooks"][0]["prompt"], "k");
    view.update(cx, |root, cx| {
        root.provider_config_action(Action::Hook(Some(0)), cx);
        root.provider_config_action(Action::Delete, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("tab enter");
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["hooks"]["Stop"].as_array().unwrap().len(), 0);
}

#[test]
fn provider_editor_labels_and_errors_have_english_translations() {
    let labels = [
        "指示とフック",
        "指示ファイルを編集",
        "フックを編集",
        "フックを追加",
        "常に適用",
        "手動で適用",
        "パスで適用",
        "説明で適用",
        "適用条件を確認できません",
        "ルール名",
        "指示文",
        "このフックを削除しますか？",
        "コマンド型",
        "プロンプト型",
        "フックのイベント",
        "マッチャー",
        "実行するコマンド",
        "タイムアウト（秒）",
        "ユーザーの設定",
        "対象フォルダ",
        "コマンド型・プロンプト型",
        "コマンド型のみ",
        "フォルダの設定",
        "この PC のフォルダ設定",
        "設定を保存しました",
        "フックを削除しました",
        "この AI の設定は編集できません",
        "この AI のフックは画面から編集できません",
    ];
    for label in labels.into_iter().chain(
        [
            Error::Boundary,
            Error::Changed,
            Error::Busy,
            Error::Read,
            Error::Write,
            Error::Format,
            Error::Event,
            Error::Action,
            Error::Timeout,
        ]
        .into_iter()
        .map(error_label),
    ) {
        assert_ne!(ui_label(UiLanguage::En, label), label);
    }
}
