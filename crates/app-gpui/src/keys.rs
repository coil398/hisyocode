//! キーボード割当。コマンド ID と既定のキー。`~/.hisyocode/keybindings.json` で上書きできる。

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Binding {
    pub keys: &'static str,
    pub command: &'static str,
}

pub(crate) const FULLSCREEN_TERMINAL: &str = if cfg!(target_os = "macos") { "cmd-shift-t" } else { "ctrl-shift-t" };

/// 既定。macOS 用に cmd も同じコマンドへ載せる。
pub fn default_bindings() -> &'static [Binding] {
    &[
        Binding { keys: FULLSCREEN_TERMINAL, command: "terminal.fullscreen" },
        Binding { keys: "ctrl-`", command: "terminal.toggle" },
        Binding { keys: "cmd-`", command: "terminal.toggle" },
        Binding { keys: "ctrl-shift-d", command: "terminal.split" },
        Binding { keys: "cmd-d", command: "terminal.split" },
        Binding { keys: "ctrl-shift-o", command: "terminal.splitDown" },
        Binding { keys: "cmd-shift-d", command: "terminal.splitDown" },
        Binding { keys: "ctrl-shift-]", command: "terminal.focusNext" },
        Binding { keys: "cmd-shift-]", command: "terminal.focusNext" },
        Binding { keys: "ctrl-shift-f", command: "terminal.search" },
        Binding { keys: "f8", command: "voice.conversation" },
        Binding { keys: "f6", command: "conversation.focus" },
        Binding { keys: "ctrl-k", command: "palette.open" },
        Binding { keys: "cmd-k", command: "palette.open" },
        Binding { keys: "ctrl-alt-i", command: "composer.attachWindow" },
        Binding { keys: "cmd-alt-i", command: "composer.attachWindow" },
        Binding { keys: "ctrl-alt-shift-i", command: "appControl.takeOver" },
        Binding { keys: "cmd-alt-shift-i", command: "appControl.takeOver" },
        Binding { keys: "escape", command: "palette.close" },
        Binding { keys: "ctrl-enter", command: "composer.send" },
        Binding { keys: "cmd-enter", command: "composer.send" },
        Binding { keys: "alt-enter", command: "composer.interruptAndSend" },
        Binding { keys: "up", command: "cursor.up" },
        Binding { keys: "down", command: "cursor.down" },
        Binding { keys: "ctrl-p", command: "thread.pin" },
        Binding { keys: "cmd-p", command: "thread.pin" },
        Binding { keys: "ctrl-shift-s", command: "thread.settle" },
        Binding { keys: "cmd-shift-s", command: "thread.settle" },
        Binding { keys: "ctrl-alt-s", command: "thread.settleRange" },
        Binding { keys: "cmd-alt-s", command: "thread.settleRange" },
        Binding { keys: "shift-up", command: "cursor.extendUp" },
        Binding { keys: "shift-down", command: "cursor.extendDown" },
        Binding { keys: "ctrl-shift-z", command: "thread.snooze" },
        Binding { keys: "cmd-shift-z", command: "thread.snooze" },
        Binding { keys: "ctrl-shift-a", command: "thread.archive" },
        Binding { keys: "cmd-shift-a", command: "thread.archive" },
        Binding { keys: "ctrl-j", command: "side.toggle" },
        Binding { keys: "cmd-j", command: "side.toggle" },
        Binding { keys: "ctrl-f", command: "find.open" },
        Binding { keys: "cmd-f", command: "find.open" },
        Binding { keys: "ctrl-s", command: "composer.stash" },
        Binding { keys: "cmd-s", command: "composer.stash" },
        Binding { keys: "ctrl-shift-enter", command: "composer.sendAndNew" },
        Binding { keys: "cmd-shift-enter", command: "composer.sendAndNew" },
        Binding { keys: "ctrl-z", command: "thread.undo" },
        Binding { keys: "cmd-z", command: "thread.undo" },
        Binding { keys: "ctrl-y", command: "approval.allow" },
        Binding { keys: "cmd-y", command: "approval.allow" },
        Binding { keys: "ctrl-shift-y", command: "approval.always" },
        Binding { keys: "cmd-shift-y", command: "approval.always" },
        Binding { keys: "ctrl-shift-m", command: "composer.modelPicker" },
        Binding { keys: "cmd-shift-m", command: "composer.modelPicker" },
        Binding { keys: "ctrl-shift-d", command: "voice.toggle" },
        Binding { keys: "cmd-shift-d", command: "voice.toggle" },
        Binding { keys: "ctrl-shift-e", command: "files.toggle" },
        Binding { keys: "cmd-shift-e", command: "files.toggle" },
        Binding { keys: "f7", command: "diff.nextChange" },
        Binding { keys: "shift-f7", command: "diff.previousChange" },
        Binding { keys: "ctrl-w", command: "file.close" },
        Binding { keys: "cmd-w", command: "file.close" },
        Binding { keys: "ctrl-tab", command: "file.nextTab" },
        Binding { keys: "ctrl-shift-tab", command: "file.previousTab" },
        Binding { keys: "ctrl-n", command: "thread.new" },
        Binding { keys: "cmd-n", command: "thread.new" },
        Binding { keys: "ctrl-,", command: "settings.open" },
        Binding { keys: "cmd-,", command: "settings.open" },
        Binding { keys: "ctrl-comma", command: "settings.open" },
        Binding { keys: "cmd-comma", command: "settings.open" },
        Binding { keys: "ctrl-backspace", command: "approval.deny" },
        Binding { keys: "cmd-backspace", command: "approval.deny" },
        Binding { keys: "ctrl-up", command: "composer.recallPrevious" },
        Binding { keys: "ctrl-down", command: "composer.recallNext" },
        Binding { keys: "alt-up", command: "detail.prevMessage" },
        Binding { keys: "alt-down", command: "detail.nextMessage" },
        Binding { keys: "ctrl-1", command: "thread.goto1" },
        Binding { keys: "cmd-1", command: "thread.goto1" },
        Binding { keys: "ctrl-2", command: "thread.goto2" },
        Binding { keys: "cmd-2", command: "thread.goto2" },
        Binding { keys: "ctrl-3", command: "thread.goto3" },
        Binding { keys: "cmd-3", command: "thread.goto3" },
        Binding { keys: "ctrl-4", command: "thread.goto4" },
        Binding { keys: "cmd-4", command: "thread.goto4" },
        Binding { keys: "ctrl-5", command: "thread.goto5" },
        Binding { keys: "cmd-5", command: "thread.goto5" },
        Binding { keys: "ctrl-6", command: "thread.goto6" },
        Binding { keys: "cmd-6", command: "thread.goto6" },
        Binding { keys: "ctrl-7", command: "thread.goto7" },
        Binding { keys: "cmd-7", command: "thread.goto7" },
        Binding { keys: "ctrl-8", command: "thread.goto8" },
        Binding { keys: "cmd-8", command: "thread.goto8" },
        Binding { keys: "ctrl-9", command: "thread.goto9" },
        Binding { keys: "cmd-9", command: "thread.goto9" },
        Binding { keys: "ctrl-[", command: "thread.prev" },
        Binding { keys: "cmd-[", command: "thread.prev" },
        Binding { keys: "ctrl-]", command: "thread.next" },
        Binding { keys: "cmd-]", command: "thread.next" },
        Binding { keys: "ctrl-shift-n", command: "thread.nextAttention" },
        Binding { keys: "cmd-shift-n", command: "thread.nextAttention" },
        Binding { keys: "ctrl-alt-[", command: "thread.back" },
        Binding { keys: "cmd-alt-[", command: "thread.back" },
        Binding { keys: "ctrl-alt-]", command: "thread.forward" },
        Binding { keys: "cmd-alt-]", command: "thread.forward" },
        Binding { keys: "f2", command: "thread.renameInline" },
        Binding { keys: "alt-s", command: "panel.swarm" },
        Binding { keys: "ctrl-alt-p", command: "panel.popout" },
        Binding { keys: "cmd-alt-p", command: "panel.popout" },
        Binding { keys: "f12", command: "reader.gotoDefinition" },
        Binding { keys: "shift-f12", command: "reader.findReferences" },
        Binding { keys: "ctrl-shift-r", command: "reader.symbols" },
        Binding { keys: "cmd-shift-r", command: "reader.symbols" },
        Binding { keys: "tab", command: "focus.next" },
        Binding { keys: "shift-tab", command: "focus.prev" },
    ]
}

pub fn lookup_default(keys: &str) -> Option<&'static str> {
    let normalized = normalize(keys);
    default_bindings()
        .iter()
        .find(|binding| normalize(binding.keys) == normalized)
        .map(|binding| binding.command)
}

pub fn lookup_for(keys: &str, focus: &str) -> Option<String> {
    lookup_in_for(&hisyocode_core::sys::home_dir(), keys, focus)
}


fn split_normalized_parts(keys: &str) -> Vec<String> {
    let trimmed = keys.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed == "-" || trimmed == "+" {
        return vec![trimmed.to_string()];
    }
    let (prefix, trailing_key) = if trimmed.ends_with(['-', '+']) {
        let head = &trimmed[..trimmed.len() - 1];
        if head.ends_with(['+', '-', ' ']) {
            (head, Some(&trimmed[trimmed.len() - 1..]))
        } else {
            (trimmed, None)
        }
    } else {
        (trimmed, None)
    };
    let mut parts: Vec<String> = prefix
        .split(['+', '-', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| alias(&part.to_ascii_lowercase()))
        .collect();
    if let Some(key) = trailing_key {
        parts.push(key.to_string());
    }
    parts
}

pub fn normalize(keys: &str) -> String {
    let mut parts = split_normalized_parts(keys);
    if let Some(key) = (parts.len() > 1).then(|| parts.pop()).flatten() {
        parts.sort();
        parts.push(key);
    }
    parts.join("-")
}

fn alias(part: &str) -> String {
    match part {
        "control" | "ctl" => "ctrl",
        "command" | "super" | "meta" => "cmd",
        "opt" | "option" => "alt",
        "esc" => "escape",
        "grave" | "backtick" => "`",
        "return" => "enter",
        other => other,
    }
    .to_string()
}


/// 主修飾 + キー。例: macOS は `⌘Y`、ほかは `Ctrl+Y`。
pub fn plus(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{key}")
    } else {
        format!("Ctrl+{key}")
    }
}

/// 主修飾 + Shift + キー。例: macOS は `⇧⌘Y`、ほかは `Ctrl+Shift+Y`。
pub fn plus_shift(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⇧⌘{key}")
    } else {
        format!("Ctrl+Shift+{key}")
    }
}

/// 主修飾 + Backspace。macOS は `⌘⌫`、ほかは `Ctrl+Backspace`。
pub fn plus_backspace() -> String {
    if cfg!(target_os = "macos") {
        "⌘⌫".into()
    } else {
        "Ctrl+Backspace".into()
    }
}

pub fn approval_allow_label() -> String {
    format!("今回だけ許可  {}", plus("Y"))
}

pub fn approval_always_label() -> String {
    format!("このセッションで許可  {}", plus_shift("Y"))
}

pub fn approval_deny_label() -> String {
    format!("拒否  {}", plus_backspace())
}

pub use hisyocode_core::settings::keybindings::{UserBinding, UserKeys};

pub fn load(home: &Path) -> UserKeys {
    hisyocode_core::settings::keybindings::load(home)
}

pub fn save(home: &Path, keys: &UserKeys) -> Result<(), String> {
    hisyocode_core::settings::keybindings::save(home, keys)
}

pub fn lookup_in_for(home: &Path, keys: &str, focus: &str) -> Option<String> {
    assigned_command(&load(home), keys, focus).map(str::to_owned)
}

pub(crate) fn assigned_command<'a>(user: &'a UserKeys, keys: &str, focus: &str) -> Option<&'a str> {
    let normalized = normalize(keys);
    let has_user_binding = user.bindings.iter().any(|binding| normalize(&binding.keys) == normalized);
    if let Some(binding) = user.bindings.iter().find(|binding| {
        normalize(&binding.keys) == normalized
            && (focus.is_empty()
                || hisyocode_core::settings::keybindings::when_matches(binding.when.as_deref(), focus))
    }) {
        return (!binding.command.trim().is_empty()).then_some(binding.command.as_str());
    }
    if has_user_binding {
        return None;
    }
    if user.unassign.iter().any(|item| normalize(item) == normalized) {
        return None;
    }
    lookup_default(keys)
}

fn display_key(keys: &str) -> String {
    let normalized = normalize(keys);
    let parts: Vec<String> = split_normalized_parts(&normalized).into_iter().map(|part| {
        match part.as_str() {
            "cmd" => "⌘".into(),
            "ctrl" => "Ctrl".into(),
            "shift" if cfg!(target_os = "macos") => "⇧".into(),
            "shift" => "Shift".into(),
            "alt" if cfg!(target_os = "macos") => "⌥".into(),
            "alt" => "Alt".into(),
            "enter" => "Enter".into(),
            "backspace" => "Backspace".into(),
            "escape" => "Esc".into(),
            "comma" => ",".into(),
            "up" => "↑".into(),
            "down" => "↓".into(),
            "tab" => "Tab".into(),
            key => key.to_ascii_uppercase(),
        }
    }).collect();
    if cfg!(target_os = "macos") && parts.iter().any(|part| part == "⌘" || part == "⌥" || part == "⇧") {
        parts.join("")
    } else {
        parts.join("+")
    }
}

pub(crate) fn shortcut_labels(focus: &str) -> std::collections::BTreeMap<String, String> {
    let user = load(&hisyocode_core::sys::home_dir());
    let mut labels = std::collections::BTreeMap::new();
    for keys in user.bindings.iter().map(|binding| binding.keys.as_str())
        .chain(defaults_for_this_os().into_iter().map(|binding| binding.keys))
    {
        if let Some(command) = assigned_command(&user, keys, focus) {
            labels.entry(command.to_owned()).or_insert_with(|| display_key(keys));
        }
    }
    labels
}

/// ツールチップ用に、コマンドへ割り当てたキーの表示。
pub(crate) fn command_shortcut(command: &str) -> Option<String> {
    shortcut_labels("").remove(command)
}

pub fn unassign(home: &Path, keys: &str) -> Result<UserKeys, String> {
    let keys = normalize(keys);
    if keys.is_empty() {
        return Err("キーを入力してください".into());
    }
    let mut user = load(home);
    user.bindings.retain(|binding| normalize(&binding.keys) != keys);
    if !user.unassign.iter().any(|item| normalize(item) == keys) {
        user.unassign.push(keys);
    }
    save(home, &user)?;
    Ok(user)
}

pub fn bind(home: &Path, keys: &str, command: &str) -> Result<UserKeys, String> {
    bind_replacing(home, keys, command, None)
}

pub(crate) fn bind_replacing(
    home: &Path,
    keys: &str,
    command: &str,
    previous: Option<&str>,
) -> Result<UserKeys, String> {
    let keys = normalize(keys);
    let command = command.trim();
    if keys.is_empty() {
        return Err("キーを入力してください".into());
    }
    if command.is_empty() {
        return Err("コマンドを入力してください".into());
    }
    let mut user = load(home);
    let mut when = None;
    let previous = previous.map(normalize).filter(|previous| !previous.is_empty() && *previous != keys);
    if let Some(previous) = &previous {
        if let Some(index) = user
            .bindings
            .iter()
            .position(|binding| normalize(&binding.keys) == *previous && binding.command == command)
        {
            when = user.bindings.remove(index).when;
        }
        if !user.unassign.iter().any(|key| normalize(key) == *previous)
            && !user
                .bindings
                .iter()
                .any(|binding| normalize(&binding.keys) == *previous)
        {
            user.unassign.push(previous.clone());
        }
    }
    user.unassign.retain(|item| normalize(item) != keys);
    if let Some(binding) = user
        .bindings
        .iter_mut()
        .find(|binding| normalize(&binding.keys) == keys)
    {
        binding.command = command.to_string();
        binding.when = when;
    } else {
        user.bindings.push(UserBinding {
            keys,
            command: command.to_string(),
            when,
        });
    }
    save(home, &user)?;
    Ok(user)
}

/// この OS の主修飾に合う既定だけ（macOS は cmd、それ以外は ctrl。修飾なしは共通）。
fn defaults_for_this_os() -> Vec<&'static Binding> {
    let other = if cfg!(target_os = "macos") { "ctrl-" } else { "cmd-" };
    default_bindings()
        .iter()
        .filter(|binding| !binding.keys.starts_with(other)
            || matches!(binding.command, "file.nextTab" | "file.previousTab"))
        .collect()
}

/// 割り当ての一覧。変更（割り当て・外した）を先に、続けて既定を最大 `default_limit` 件。
/// 残りは「ほか N 件」。
pub(crate) fn display_lines(home: &Path, default_limit: usize) -> Vec<String> {
    describe_bindings(home, default_limit, true).into_iter().map(|(_, line)| line).collect()
}

#[derive(PartialEq)]
pub(crate) struct SettingsBinding {
    pub keys: String,
    pub shortcut: String,
    pub command: Option<String>,
    pub label: String,
    pub when: Option<String>,
}

pub(crate) fn when_label(when: &str) -> &'static str {
    match when { "list" => "一覧", "composer" => "入力欄", "palette" => "パレット", "settings" => "設定", "find" => "検索", "terminal" => "端末", _ => "いつでも" }
}

pub(crate) fn display_groups(
    home: &Path,
) -> std::collections::BTreeMap<&'static str, Vec<SettingsBinding>> {
    let user = load(home);
    let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
    let bindings = user
        .bindings
        .iter()
        .map(|binding| (binding.keys.as_str(), binding.command.as_str()))
        .chain(defaults_for_this_os().into_iter().filter_map(|binding| {
            let key = normalize(binding.keys);
            (!user
                .bindings
                .iter()
                .any(|entry| normalize(&entry.keys) == key)
                && !user.unassign.iter().any(|entry| normalize(entry) == key))
            .then_some((binding.keys, binding.command))
        }));
    for (keys, command) in bindings {
        groups
            .entry(binding_category(command))
            .or_default()
            .push(SettingsBinding {
                keys: keys.to_owned(),
                shortcut: display_key(keys),
                command: Some(command.to_owned()),
                label: command_label(command, true),
                when: user.bindings.iter().find(|b| normalize(&b.keys) == normalize(keys) && b.command == command).and_then(|b| b.when.clone()),
            });
    }
    for keys in user.unassign {
        groups
            .entry("割り当てを外したキー")
            .or_default()
            .push(SettingsBinding {
                shortcut: display_key(&keys),
                keys,
                command: None,
                label: String::new(),
                when: None,
            });
    }
    for (command, label) in [
        ("composer.locationPicker", "実行場所を選択"),
        ("composer.permissionPicker", "承認方法を選択"),
        ("git.branchPicker", "ブランチを選択"),
        ("composer.toggleFast", "速度を切り替え"),
    ] {
        if !user.bindings.iter().any(|binding| binding.command == command)
            && !defaults_for_this_os().iter().any(|binding| binding.command == command)
        {
            groups.entry(binding_category(command)).or_default().push(SettingsBinding {
                keys: String::new(), shortcut: "未設定".into(), command: Some(command.into()),
                label: label.into(), when: None,
            });
        }
    }
    groups
}

pub(crate) fn set_binding_when(home: &Path, keys: &str, command: &str, when: Option<String>) -> Result<UserKeys, String> {
    let mut user = load(home);
    let normalized = normalize(keys);
    let found = user.bindings.iter_mut().find(|b| normalize(&b.keys) == normalized && b.command == command);
    if let Some(binding) = found { binding.when = when; }
    else if !normalized.is_empty() { user.bindings.push(UserBinding { keys: normalized, command: command.to_owned(), when }); }
    save(home, &user)?;
    Ok(user)
}

fn binding_category(command: &str) -> &'static str {
    match command.split('.').next().unwrap_or_default() {
        "thread" => "スレッド",
        "composer" => "入力欄",
        "git" => "Git",
        "approval" => "承認",
        "terminal" => "端末",
        "file" | "files" => "ファイル",
        "reader" => "コードリーダー",
        "lsp" => "LSP",
        "panel" => "パネル",
        "palette" => "パレット",
        "cursor" | "focus" => "移動",
        "find" => "検索",
        "settings" => "設定",
        _ => "その他",
    }
}

fn command_label(id: &str, display: bool) -> String {
    if display {
        match id {
            "palette.open" => return "コマンドパレット".into(),
            "palette.close" => return "閉じる".into(),
            "cursor.up" => return "上のスレッドへ".into(),
            "cursor.down" => return "下のスレッドへ".into(),
            _ => {}
        }
        if let Some(n) = id.strip_prefix("thread.goto") {
            return format!("{n} 番目のスレッドへ");
        }
        if let Some((_, label)) = crate::palette::commands()
            .iter()
            .find(|(key, _)| key == &id)
        {
            return (*label).into();
        }
    }
    id.to_owned()
}

fn describe_bindings(home: &Path, default_limit: usize, display: bool) -> Vec<(&'static str, String)> {
    let key_label = |key: &str| if display { display_key(key) } else { key.to_owned() };
    let user = load(home);
    let mut lines = Vec::new();
    for binding in &user.bindings {
        let when = binding
            .when
            .as_deref()
            .filter(|w| !w.trim().is_empty())
            .map(|w| format!("（{w} のとき）"))
            .unwrap_or_default();
        lines.push((
            binding_category(&binding.command),
            format!(
                "変更 {} → {}{when}",
                key_label(&binding.keys),
                command_label(&binding.command, display)
            ),
        ));
    }
    for keys in &user.unassign {
        lines.push(("割り当てを外したキー", format!("外した {}", key_label(keys))));
    }
    let defaults: Vec<_> = defaults_for_this_os()
        .into_iter()
        .filter(|binding| {
            let keys = normalize(binding.keys);
            !user.bindings.iter().any(|b| normalize(&b.keys) == keys)
                && !user.unassign.iter().any(|u| normalize(u) == keys)
        })
        .map(|binding| {
            (
                binding_category(binding.command),
                format!(
                    "{} → {}",
                    key_label(binding.keys),
                    command_label(binding.command, display)
                ),
            )
        })
        .collect();
    let shown = defaults.len().min(default_limit);
    lines.extend(defaults.iter().take(shown).cloned());
    if defaults.len() > shown {
        lines.push(("", format!("ほか {} 件", defaults.len() - shown)));
    }
    lines
}

pub fn reset(home: &Path) -> Result<(), String> {
    hisyocode_core::settings::keybindings::reset(home)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn summary_lists_changes_before_defaults_and_caps_the_rest() {
        let dir = std::env::temp_dir().join(format!("hisyocode-keys-summary-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let summary = |limit| describe_bindings(&dir, limit, false).into_iter().map(|(_, line)| line).collect::<Vec<_>>();
        let plain = summary(3);
        assert_eq!(plain.len(), 4);
        assert!(plain.last().unwrap().starts_with("ほか "), "{plain:?}");
        bind(&dir, "ctrl-k", "settings.open").unwrap();
        unassign(&dir, "ctrl-n").unwrap();
        let lines = summary(3);
        assert_eq!(lines[0], "変更 ctrl-k → settings.open");
        assert_eq!(lines[1], "外した ctrl-n");
        // 変更したキーは既定の側から外れる。
        assert!(!lines.iter().skip(2).any(|l| l.starts_with("ctrl-k →") || l.starts_with("ctrl-n →")), "{lines:?}");
        let all = summary(1000);
        assert!(!all.iter().any(|l| l.starts_with("ほか")));
        assert!(all.len() > 20);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn looks_up_palette_and_send() {
        assert_eq!(lookup_default("ctrl-k"), Some("palette.open"));
        assert_eq!(lookup_default("Ctrl+K"), Some("palette.open"));
        assert_eq!(lookup_default("cmd-k"), Some("palette.open"));
        assert_eq!(lookup_default("ctrl-enter"), Some("composer.send"));
        assert_eq!(lookup_default("escape"), Some("palette.close"));
        assert_eq!(lookup_default("nope"), None);
        assert_eq!(lookup_default("ctrl-n"), Some("thread.new"));
        assert_eq!(lookup_default("cmd-n"), Some("thread.new"));
        assert_eq!(lookup_default("ctrl-f"), Some("find.open"));
        for (stroke, command) in [
            ("ctrl-shift-d", "terminal.split"), ("cmd-d", "terminal.split"),
            ("ctrl-shift-o", "terminal.splitDown"), ("cmd-shift-d", "terminal.splitDown"),
            ("ctrl-shift-]", "terminal.focusNext"), ("cmd-shift-]", "terminal.focusNext"),
            ("ctrl-shift-f", "terminal.search"),
        ] {
            assert_eq!(lookup_default(stroke), Some(command), "{stroke}");
        }
        assert_eq!(lookup_default("cmd-s"), Some("composer.stash"));
        assert_eq!(lookup_default("ctrl-shift-enter"), Some("composer.sendAndNew"));
        assert_eq!(lookup_default("ctrl-,"), Some("settings.open"));
        assert_eq!(lookup_default("cmd-comma"), Some("settings.open"));
        assert_eq!(lookup_default("ctrl-backspace"), Some("approval.deny"));
        assert_eq!(lookup_default("alt-s"), Some("panel.swarm"));
        assert_eq!(lookup_default("ctrl-alt-p"), Some("panel.popout"));
        assert_eq!(lookup_default("cmd-alt-p"), Some("panel.popout"));
        assert_eq!(lookup_default("f12"), Some("reader.gotoDefinition"));
        assert_eq!(lookup_default("shift-f12"), Some("reader.findReferences"));
        assert_eq!(lookup_default("ctrl-shift-r"), Some("reader.symbols"));
        assert_eq!(lookup_default("cmd-shift-r"), Some("reader.symbols"));
        // Local code-reader chords must stay out of global bindings.
        assert_eq!(lookup_default("g"), None);
        assert_eq!(lookup_default("shift-k"), None);
        assert_eq!(lookup_default("alt-left"), None);
        assert_eq!(lookup_default("alt-right"), None);
    }

    #[test]
    fn shortcut_labels_follow_os() {
        #[cfg(target_os = "macos")]
        {
            assert_eq!(plus("Y"), "⌘Y");
            assert_eq!(plus_shift("Y"), "⇧⌘Y");
            assert_eq!(plus_backspace(), "⌘⌫");
            assert_eq!(plus("N"), "⌘N");
            assert_eq!(plus(","), "⌘,");
            assert_eq!(approval_allow_label(), "今回だけ許可  ⌘Y");
            assert_eq!(approval_always_label(), "このセッションで許可  ⇧⌘Y");
            assert_eq!(approval_deny_label(), "拒否  ⌘⌫");
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(plus("Y"), "Ctrl+Y");
            assert_eq!(plus_shift("Y"), "Ctrl+Shift+Y");
            assert_eq!(plus_backspace(), "Ctrl+Backspace");
            assert_eq!(plus("N"), "Ctrl+N");
            assert_eq!(plus(","), "Ctrl+,");
            assert_eq!(approval_allow_label(), "今回だけ許可  Ctrl+Y");
            assert_eq!(approval_always_label(), "このセッションで許可  Ctrl+Shift+Y");
            assert_eq!(approval_deny_label(), "拒否  Ctrl+Backspace");
        }
    }

    #[test]
    fn user_file_overrides_and_resets() {
        let home = std::env::temp_dir().join(format!(
            "hisyocode-keys-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        assert_eq!(lookup_in_for(&home, "ctrl-k", "").as_deref(), Some("palette.open"));
        unassign(&home, "ctrl-k").unwrap();
        assert_eq!(lookup_in_for(&home, "ctrl-k", ""), None);
        bind(&home, "ctrl-k", "settings.open").unwrap();
        assert_eq!(lookup_in_for(&home, "ctrl-k", "").as_deref(), Some("settings.open"));
        reset(&home).unwrap();
        assert_eq!(lookup_in_for(&home, "ctrl-k", "").as_deref(), Some("palette.open"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn recommended_commands_and_when_survive_assignment_and_replacement() {
        let home = std::env::temp_dir().join(format!("hisyocode-keys-when-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let groups = display_groups(&home);
        for command in ["composer.locationPicker", "composer.permissionPicker", "git.branchPicker", "composer.toggleFast"] {
            assert!(groups.values().flatten().any(|row| row.command.as_deref() == Some(command) && row.keys.is_empty() && row.shortcut == "未設定"));
        }
        bind_replacing(&home, "ctrl-alt-l", "composer.locationPicker", Some("")).unwrap();
        set_binding_when(&home, "ctrl-alt-l", "composer.locationPicker", Some("composer".into())).unwrap();
        assert_eq!(lookup_in_for(&home, "ctrl-alt-l", "composer").as_deref(), Some("composer.locationPicker"));
        assert_eq!(lookup_in_for(&home, "ctrl-alt-l", "list"), None);
        bind_replacing(&home, "ctrl-alt-b", "composer.locationPicker", Some("ctrl-alt-l")).unwrap();
        assert_eq!(load(&home).bindings.iter().find(|b| normalize(&b.keys) == normalize("ctrl-alt-b")).unwrap().when.as_deref(), Some("composer"));
        set_binding_when(&home, "ctrl-p", "thread.pin", Some("composer".into())).unwrap();
        assert_eq!(lookup_in_for(&home, "ctrl-p", "composer").as_deref(), Some("thread.pin"));
        assert_eq!(lookup_in_for(&home, "ctrl-p", "list"), None);
        bind_replacing(&home, "ctrl-p", "thread.unpin", Some("")).unwrap();
        assert_eq!(load(&home).bindings.iter().find(|b| normalize(&b.keys) == normalize("ctrl-p")).unwrap().when, None);
        let _ = fs::remove_dir_all(&home);
    }
}
