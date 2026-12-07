//! macOS のメニューバーにアプリのメニューを置く。終了・隠す・設定をここから選べる。
use gpui::{actions, App, KeyBinding, Menu, MenuItem, SystemMenuType};

use hisyocode_core::{i18n::ui_label, ui_prefs::UiLanguage};

use crate::root::RootView;

actions!(hisyocode, [Quit, Hide, HideOthers, ShowAll, OpenSettings]);

pub fn install(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &OpenSettings, cx| open_settings(cx));
    // ⌘, はアプリのキー設定で開閉する。ここで束ねると先に奪ってしまうので束ねない。
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
    ]);
    apply_language(UiLanguage::Ja, cx);
    // 窓は 1 枚だけ。閉じたあとに見えないプロセスを残さない。
    cx.on_window_closed(|cx| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
}

struct MenuLanguage(UiLanguage);

impl gpui::Global for MenuLanguage {}

pub fn apply_language(lang: UiLanguage, cx: &mut App) {
    if cx.try_global::<MenuLanguage>().is_some_and(|current| current.0 == lang) {
        return;
    }
    cx.set_menus(menus_for(lang));
    cx.set_global(MenuLanguage(lang));
}

#[cfg(test)]
pub(crate) fn applied_language(cx: &App) -> UiLanguage {
    cx.global::<MenuLanguage>().0
}

#[cfg(test)]
fn menus() -> Vec<Menu> {
    menus_for(UiLanguage::Ja)
}

pub fn menus_for(lang: UiLanguage) -> Vec<Menu> {
    let name = hisyocode_core::app_name();
    let (hide, quit) = match lang {
        UiLanguage::Ja => (format!("{name} を隠す"), format!("{name} を終了")),
        UiLanguage::En => (format!("Hide {name}"), format!("Quit {name}")),
    };
    vec![Menu {
        name: name.into(),
        items: vec![
            MenuItem::action(ui_label(lang, "設定…"), OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu(ui_label(lang, "サービス"), SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(hide, Hide),
            MenuItem::action(ui_label(lang, "ほかを隠す"), HideOthers),
            MenuItem::action(ui_label(lang, "すべてを表示"), ShowAll),
            MenuItem::separator(),
            MenuItem::action(quit, Quit),
        ],
    }]
}

fn open_settings(cx: &mut App) {
    for window in cx.windows() {
        let Some(window) = window.downcast::<RootView>() else { continue };
        let _ = window.update(cx, |root, window, cx| {
            window.activate_window();
            if !root.settings.open {
                root.last_error = root.dispatch("settings.open").err();
            }
            cx.notify();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn menu_lists_quit_hide_and_settings_with_their_shortcuts(cx: &mut gpui::TestAppContext) {
        cx.update(install);
        let names: Vec<String> = menus()[0].items.iter().filter_map(|item| match item {
            MenuItem::Action { name, .. } => Some(name.to_string()),
            _ => None,
        }).collect();
        let app = hisyocode_core::app_name();
        assert_eq!(names, ["設定…".to_owned(), format!("{app} を隠す"), "ほかを隠す".into(), "すべてを表示".into(), format!("{app} を終了")]);
        cx.update(|cx| {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            let keys = |action: &dyn gpui::Action| keymap.bindings_for_action(action)
                .map(|binding| binding.keystrokes()[0].inner().clone()).collect::<Vec<_>>();
            assert_eq!(keys(&Quit), [gpui::Keystroke::parse("cmd-q").unwrap()]);
            assert_eq!(keys(&Hide), [gpui::Keystroke::parse("cmd-h").unwrap()]);
            assert_eq!(keys(&HideOthers), [gpui::Keystroke::parse("alt-cmd-h").unwrap()]);
            assert!(keys(&OpenSettings).is_empty());
        });
    }

    #[test]
    fn app_menu_language_translates_actions_and_services() {
        let menu = menus_for(UiLanguage::En).pop().unwrap();
        let names: Vec<_> = menu.items.into_iter().filter_map(|item| match item {
            MenuItem::Action { name, .. } => Some(name.to_string()),
            MenuItem::SystemMenu(menu) => Some(menu.name.to_string()),
            _ => None,
        }).collect();
        let app = hisyocode_core::app_name();
        assert_eq!(names, ["Settings…".to_owned(), "Services".into(), format!("Hide {app}"),
            "Hide Others".into(), "Show All".into(), format!("Quit {app}")]);
    }

    #[gpui::test]
    fn settings_menu_opens_settings_in_the_window(cx: &mut gpui::TestAppContext) {
        cx.update(install);
        let (view, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        assert!(!view.read_with(cx, |root, _| root.settings.open));
        // メニューの操作はウィンドウの外（アプリ）から届く。
        cx.cx.update(open_settings);
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |root, _| root.last_error.clone()), None);
        assert!(view.read_with(cx, |root, _| root.settings.open));
        // 開いているときに選んでも閉じない。
        cx.cx.update(open_settings);
        assert!(view.read_with(cx, |root, _| root.settings.open));
    }
}
