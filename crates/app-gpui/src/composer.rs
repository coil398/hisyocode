//! 入力欄・添付・モデルと権限の切替。送信文は既存の `send` に渡す。

use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{div, px, rgb};
use crate::theme::Theme;
use hisyocode_core::session::{PermissionMode, ReasoningEffort};

const HISTORY_CAP: usize = 50;
const ATTACH_MAX_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptStash {
    pub draft: String,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Composer {
    pub draft: String,
    pub attachments: Vec<Attachment>,
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub permission: PermissionMode,
    pub send_mode: String,
    history: Vec<String>,
    history_index: Option<usize>,
    stash: Option<String>,
    prompt_stash: Option<PromptStash>,
}

impl Default for Composer {
    fn default() -> Self {
        Self {
            draft: String::new(),
            attachments: Vec::new(),
            model: None,
            effort: None,
            permission: PermissionMode::Supervised,
            send_mode: "queue".into(),
            history: Vec::new(),
            history_index: None,
            stash: None,
            prompt_stash: None,
        }
    }
}

impl Composer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_draft(&mut self, text: impl Into<String>) {
        self.draft = text.into();
        self.history_index = None;
        self.stash = None;
    }

    pub fn insert(&mut self, text: &str) {
        self.draft.push_str(text);
        self.history_index = None;
        self.stash = None;
    }

    pub fn backspace(&mut self) {
        self.draft.pop();
        self.history_index = None;
        self.stash = None;
    }

    pub fn attach(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        let path = path.as_ref();
        let meta = std::fs::metadata(path).map_err(|_| "添付ファイルがない".to_string())?;
        if !meta.is_file() {
            return Err("添付はファイルのみ".into());
        }
        let bytes = meta.len();
        if bytes > ATTACH_MAX_BYTES {
            return Err("添付が大きすぎる".into());
        }
        if self.attachments.iter().any(|item| item.path == path) {
            return Ok(());
        }
        self.attachments.push(Attachment {
            path: path.to_path_buf(),
            bytes,
        });
        Ok(())
    }

    pub(super) fn attach_file(&mut self, path: &Path, images_supported: bool) -> Result<(), String> {
        if !images_supported && is_image(path) {
            return Err(hisyocode_core::agent::IMAGE_UNSUPPORTED.into());
        }
        self.attach(path)
    }

    pub(super) fn attach_clipboard(
        &mut self,
        home: &Path,
        item: &gpui::ClipboardItem,
        images_supported: bool,
    ) -> Result<bool, String> {
        let Some(image) = item.entries().iter().find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(image),
            _ => None,
        }) else { return Ok(false) };
        if !images_supported {
            return Err(hisyocode_core::agent::IMAGE_UNSUPPORTED.into());
        }
        let extension = match image.format {
            gpui::ImageFormat::Svg => "svg",
            format => format.mime_type().trim_start_matches("image/"),
        };
        if image.bytes.is_empty() {
            return Err("画像が空".into());
        }
        if image.bytes.len() as u64 > ATTACH_MAX_BYTES {
            return Err("画像が大きすぎる".into());
        }
        let dir = home.join(".hisyocode").join("attachments");
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map_err(|err| err.to_string())?.as_nanos();
        let path = dir.join(format!("clipboard-{}-{clock}.{extension}", std::process::id()));
        std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        std::fs::write(&path, &image.bytes).map_err(|err| err.to_string())?;
        self.attach(path)?;
        hisyocode_core::dlog::kv("composer.clipboard_image", &[
            ("format", extension), ("bytes", &image.bytes.len().to_string()),
        ]);
        Ok(true)
    }

    pub(super) fn attach_dropped_images(&mut self, paths: &[PathBuf]) -> Result<(), String> {
        let mut result = Ok(());
        for path in paths.iter().filter(|path| is_image(path)) {
            if let Err(error) = self.attach(path) {
                result = Err(error);
            }
        }
        result
    }

    pub fn detach(&mut self, path: &Path) {
        self.attachments.retain(|item| item.path != path);
    }

    pub fn cycle_permission(&mut self) {
        self.permission = match self.permission {
            PermissionMode::Supervised => PermissionMode::AutoEdits,
            PermissionMode::AutoEdits => PermissionMode::Auto,
            PermissionMode::Auto => PermissionMode::FullAccess,
            PermissionMode::FullAccess => PermissionMode::Supervised,
        };
    }

    pub fn cycle_effort(&mut self) {
        self.effort = match self.effort {
            None => Some(ReasoningEffort::Minimal),
            Some(ReasoningEffort::Minimal) => Some(ReasoningEffort::Low),
            Some(ReasoningEffort::Low) => Some(ReasoningEffort::Medium),
            Some(ReasoningEffort::Medium) => Some(ReasoningEffort::High),
            Some(ReasoningEffort::High) => Some(ReasoningEffort::XHigh),
            Some(ReasoningEffort::XHigh) | Some(ReasoningEffort::Other(_)) => None,
        };
    }

    pub fn set_model(&mut self, model: Option<String>) {
        let model = model.and_then(|name| {
            let name = name.trim();
            if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            }
        });
        self.model = model;
    }

    pub fn model_line(&self) -> String {
        let model = self.model.as_deref().unwrap_or("既定");
        match &self.effort {
            Some(effort) => format!("{model} {}", effort_label(effort)),
            None => model.to_string(),
        }
    }

    pub(crate) fn prompt_text(&self) -> String {
        let mut text = self.draft.clone();
        append_paths(&mut text, "添付:", self.attachments.iter().filter(|attachment| !is_image(&attachment.path)));
        text
    }

    pub fn message(&self) -> Result<String, String> {
        let text = self.draft.trim();
        if text.is_empty() && self.attachments.is_empty() {
            return Err("空".into());
        }
        if self.attachments.is_empty() {
            return Ok(text.to_string());
        }
        let mut out = String::new();
        if !text.is_empty() {
            out.push_str(text);
            out.push_str("\n\n");
        }
        append_paths(&mut out, "添付:", self.attachments.iter().filter(|item| !is_image(&item.path)));
        append_paths(&mut out, "添付画像:", self.attachments.iter().filter(|item| is_image(&item.path)));
        Ok(out)
    }

    /// `/` で始まる先頭語だけを補完対象にする。空白が入ったら閉じる。
    pub fn slash_query(&self) -> Option<&str> {
        let draft = self.draft.trim_start();
        let rest = draft.strip_prefix('/')?;
        if rest.contains(char::is_whitespace) {
            return None;
        }
        Some(rest)
    }

    pub fn slash_completions(&self, skills: &[(String, String)]) -> Vec<(String, String)> {
        self.slash_matches(skills).collect()
    }

    fn slash_matches<'a>(&'a self, skills: &'a [(String, String)]) -> impl Iterator<Item = (String, String)> + 'a {
        self.slash_query().into_iter().flat_map(move |query| {
            [
                ("goal", "目標を書く"),
                ("compact", "会話を圧縮する"),
                ("clear", "同じスレッドで新しいセッション"),
            ].into_iter()
                .chain(skills.iter().map(|(id, description)| (id.as_str(), description.as_str())))
                .filter(move |(id, description)| {
                    !id.is_empty() && (id.contains(query)
                        || query.strip_prefix('/').is_some_and(|prefix| id.starts_with(prefix))
                        || description.contains(query))
                })
                .map(|(id, description)| (format!("/{id}"), description.to_owned()))
        })
    }

    pub fn apply_slash(&mut self, command: &str) {
        let trimmed = self.draft.trim_start();
        let prefix_len = self.draft.len() - trimmed.len();
        let rest = trimmed.find(char::is_whitespace).map(|index| trimmed[index..].trim_start()).unwrap_or("");
        let mut next = command.trim().to_string();
        if !rest.is_empty() {
            next.push(' ');
            next.push_str(rest);
        } else if !next.ends_with(' ') {
            next.push(' ');
        }
        self.draft = format!("{}{next}", &self.draft[..prefix_len]);
        self.history_index = None;
        self.stash = None;
    }

    pub fn dollar_query(&self) -> Option<&str> {
        let draft = self.draft.trim_start();
        let rest = draft.strip_prefix('$')?;
        if rest.contains(char::is_whitespace) {
            return None;
        }
        Some(rest)
    }

    pub fn dollar_completions(&self, skills: &[(String, String)]) -> Vec<(String, String)> {
        self.dollar_matches(skills).collect()
    }

    fn dollar_matches<'a>(&'a self, skills: &'a [(String, String)]) -> impl Iterator<Item = (String, String)> + 'a {
        self.dollar_query().into_iter().flat_map(move |query| {
            skills.iter()
                .filter(move |(id, description)| !id.is_empty() && (id.contains(query) || description.contains(query)))
                .map(|(id, description)| (format!("${id}"), description.clone()))
        })
    }

    pub(crate) fn completions<'a>(&'a self, skills: &'a [(String, String)]) -> impl Iterator<Item = (String, String)> + 'a {
        self.slash_matches(skills).chain(self.dollar_matches(skills))
    }

    pub fn apply_dollar(&mut self, command: &str) {
        self.apply_slash(command);
    }

    pub fn insert_text(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.draft.is_empty() || self.draft.ends_with(char::is_whitespace) {
            self.draft.push_str(text);
        } else {
            self.draft.push(' ');
            self.draft.push_str(text);
        }
        self.history_index = None;
    }

    pub fn image_paths(&self) -> Vec<PathBuf> {
        self.attachments
            .iter()
            .filter(|item| is_image(&item.path))
            .map(|item| item.path.clone())
            .collect()
    }

    pub fn take_sent(&mut self) -> Result<String, String> {
        let message = self.message()?;
        if self.history.last().map(String::as_str) != Some(self.draft.trim()) && !self.draft.trim().is_empty() {
            self.history.push(self.draft.trim().to_string());
            if self.history.len() > HISTORY_CAP {
                self.history.remove(0);
            }
        }
        self.draft.clear();
        self.attachments.clear();
        self.history_index = None;
        self.stash = None;
        Ok(message)
    }

    pub fn recall_previous(&mut self) -> bool {
        match self.history_index {
            None => {
                let Some(index) = self.history.len().checked_sub(1) else { return false };
                self.stash = Some(self.draft.clone());
                self.history_index = Some(index);
                self.draft = self.history[index].clone();
            }
            Some(0) => return false,
            Some(index) => {
                let index = index - 1;
                self.history_index = Some(index);
                self.draft = self.history[index].clone();
            }
        }
        true
    }

    pub fn recall_next(&mut self) -> bool {
        let Some(index) = self.history_index else {
            return false;
        };
        if index + 1 < self.history.len() {
            let index = index + 1;
            self.history_index = Some(index);
            self.draft = self.history[index].clone();
        } else {
            self.history_index = None;
            self.draft = self.stash.take().unwrap_or_default();
        }
        true
    }

    pub fn cycle_send_mode(&mut self) {
        self.send_mode = if self.send_mode == "now" {
            "queue".into()
        } else {
            "now".into()
        };
    }

    pub fn send_mode_label(&self) -> &'static str {
        match self.send_mode.as_str() {
            "now" => "すぐ送る",
            "steer" => "割り込み送信",
            _ => "キュー",
        }
    }

    pub fn has_prompt_stash(&self) -> bool {
        self.prompt_stash.is_some()
    }

    /// 入力中の文を退避して空にする。空で退避があるときは戻す。
    pub fn stash_prompt(&mut self) -> Result<(), String> {
        let has_draft = !self.draft.trim().is_empty() || !self.attachments.is_empty();
        if !has_draft {
            return self.restore_stash();
        }
        self.prompt_stash = Some(PromptStash {
            draft: self.draft.clone(),
            attachments: self.attachments.clone(),
        });
        self.draft.clear();
        self.attachments.clear();
        self.history_index = None;
        Ok(())
    }

    pub fn restore_stash(&mut self) -> Result<(), String> {
        let Some(stashed) = self.prompt_stash.take() else {
            return Err("退避した入力がない".into());
        };
        if !self.draft.trim().is_empty() || !self.attachments.is_empty() {
            self.prompt_stash = Some(PromptStash {
                draft: self.draft.clone(),
                attachments: self.attachments.clone(),
            });
        }
        self.draft = stashed.draft;
        self.attachments = stashed.attachments;
        self.history_index = None;
        Ok(())
    }

    pub fn cite(&mut self, text: &str) {
        let quoted = text
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        if quoted.is_empty() {
            return;
        }
        if self.draft.is_empty() {
            self.draft = format!("{quoted}\n\n");
        } else if self.draft.ends_with('\n') {
            self.draft.push_str(&quoted);
            self.draft.push_str("\n\n");
        } else {
            self.draft.push('\n');
            self.draft.push_str(&quoted);
            self.draft.push_str("\n\n");
        }
        self.history_index = None;
    }

    pub(crate) fn element(
        &self,
        input: &crate::root::TextInput,
        toolbar: impl IntoElement,
        focused: bool,
        images_supported: bool,
        cx: &mut gpui::Context<crate::root::RootView>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        div()
            .id("composer")
            .debug_selector(|| "composer".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .w_full()
            .min_w(px(0.))
            .px(crate::theme::SP_3)
            .py(crate::theme::SP_3)
            .rounded(crate::theme::R_LG)
            .bg(rgb(theme.card))
            .border_1()
            .border_color(rgb(if focused { theme.ring } else { theme.line }))
            .when(!focused, |composer| {
                composer.hover(|style| style.border_color(rgb(theme.line_strong)))
            })
            .text_color(rgb(theme.fg[0]))
            .drag_over::<crate::root::DragLink>(move |style, _, _, _| {
                style.border_color(rgb(theme.accent))
            })
            .can_drop(move |value, _, _| {
                value.downcast_ref::<crate::root::DragLink>().is_some()
                    || (images_supported
                        && value
                            .downcast_ref::<gpui::ExternalPaths>()
                            .is_some_and(|paths| paths.paths().iter().any(|path| is_image(path))))
            })
            .on_drop(cx.listener(|root, link: &crate::root::DragLink, window, cx| {
                root.insert_link_to_composer(&link.text, window, cx);
                cx.notify();
            }))
            .on_drop(cx.listener(|root, paths: &gpui::ExternalPaths, _, cx| {
                if root.composer_supports_images() {
                    root.last_error = root.composer.attach_dropped_images(paths.paths()).err();
                }
                root.focus_composer();
                cx.notify();
            }))
            .when(!self.attachments.is_empty(), |composer| composer.child(
                div().id("composer-attachments").flex().flex_wrap().gap_1()
                    .max_h(px(82.)).overflow_y_scroll()
                    .children(self.attachments.iter().enumerate().map(|(index, item)| {
                        let path = item.path.clone();
                        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
                        div().id(("composer-attachment", index)).flex().items_center().gap_1()
                            .h(px(36.)).max_w(px(200.)).px_1().rounded(crate::theme::R_SM)
                            .bg(rgb(theme.bg[2])).text_size(crate::theme::TEXT_MICRO)
                            .when(is_image(&path), |chip| chip.child(
                                gpui::img(path.clone()).size(px(28.)).flex_shrink_0()
                                    .object_fit(gpui::ObjectFit::Contain)))
                            .child(crate::theme::single_line(name))
                            .child(crate::root::toolbar_button(("remove-attachment", index), "×", "添付を外す", theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.composer.detach(&path);
                                    cx.notify();
                                })))
                    })),
            ))
            .child(
                div()
                    .id("composer-input")
                    .cursor_text()
                    .w_full()
                    .min_w(px(0.))
                    .whitespace_normal()
                    .child(crate::root::input_field(input, crate::root::InputField::Composer, &self.draft, "入力…", cx)),
            )
            .child(toolbar)
    }
}

fn is_image(path: &Path) -> bool {
    hisyocode_core::agent::mime_of(path).is_some()
}

fn append_paths<'a>(out: &mut String, header: &str, items: impl Iterator<Item = &'a Attachment>) {
    let items: Vec<_> = items.collect();
    if items.is_empty() {
        return;
    }
    if !out.is_empty() && !out.ends_with("\n\n") {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(header);
    for item in items {
        out.push('\n');
        out.push_str(&item.path.display().to_string());
    }
}

pub(crate) fn permission_description(provider: Option<&str>, mode: &PermissionMode) -> &'static str {
    permission_text(provider, mode).1
}

pub fn permission_label(provider: Option<&str>, mode: &PermissionMode) -> &'static str {
    permission_text(provider, mode).0
}

fn permission_text(provider: Option<&str>, mode: &PermissionMode) -> (&'static str, &'static str) {
    use PermissionMode::*;

    match (provider, mode) {
        (Some("claude" | "agy"), Supervised) => ("Default", "承認が必要な操作を確認"),
        (Some("claude" | "agy"), AutoEdits) => ("Accept edits", "ファイル編集は自動で許可、ほかは都度確認"),
        (Some("claude" | "agy"), Auto) => ("Auto", "危険な操作だけ確認"),
        (Some("claude"), FullAccess) => ("Bypass permissions", "操作を確認なしで実行"),
        (Some("agy"), FullAccess) => ("Bypass", "許可できる操作を自動で承認"),
        (Some("codex"), Supervised) => ("Read Only", "読み取りのみ、編集と通信は確認"),
        (Some("codex"), AutoEdits) => ("Default", "フォルダ内で編集・実行、範囲外の編集と通信は確認"),
        (Some("codex"), Auto) => ("Default（承認なし）", "フォルダ内で編集・実行、範囲外の編集と通信は制限"),
        (Some("codex"), FullAccess) => ("Full Access", "サンドボックスと承認確認なしで実行"),
        (_, Supervised) => ("毎回確認", "編集もコマンドも毎回確認"),
        (_, AutoEdits) => ("編集のみ自動", "ファイルの編集は自動、コマンドは確認"),
        (_, Auto) => ("自動判定", "危険な操作だけ確認"),
        (_, FullAccess) => ("確認なし", "すべての操作を確認なしで実行"),
    }
}

pub fn effort_label(effort: &ReasoningEffort) -> String {
    match effort {
        ReasoningEffort::Minimal => "最小".to_string(),
        ReasoningEffort::Low => "低".to_string(),
        ReasoningEffort::Medium => "中".to_string(),
        ReasoningEffort::High => "高".to_string(),
        ReasoningEffort::XHigh => "最高".to_string(),
        ReasoningEffort::Other(name) => name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_file(name: &str, body: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "hisyocode-attach-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(body).unwrap();
        path
    }

    #[test]
    fn empty_message_is_rejected() {
        let mut composer = Composer::new();
        assert_eq!(composer.message(), Err("空".into()));
        composer.set_draft("  ");
        assert_eq!(composer.message(), Err("空".into()));
    }

    #[test]
    fn attach_appends_paths_and_clears_on_send() {
        let path = temp_file("note.txt", b"hello");
        let mut composer = Composer::new();
        composer.set_draft("見て");
        composer.attach(&path).unwrap();
        let message = composer.take_sent().unwrap();
        assert!(message.starts_with("見て\n\n添付:\n"));
        assert!(message.contains(&path.display().to_string()));
        assert!(composer.draft.is_empty());
        assert!(composer.attachments.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn attach_rejects_missing_and_dir() {
        let mut composer = Composer::new();
        assert_eq!(
            composer.attach("/tmp/example-missing-hisyocode-attach"),
            Err("添付ファイルがない".into())
        );
        assert_eq!(composer.attach(std::env::temp_dir()), Err("添付はファイルのみ".into()));
    }

    #[test]
    fn history_up_and_down() {
        let mut composer = Composer::new();
        composer.set_draft("one");
        composer.take_sent().unwrap();
        composer.set_draft("two");
        composer.take_sent().unwrap();
        composer.set_draft("draft");
        composer.recall_previous();
        assert_eq!(composer.draft, "two");
        composer.recall_previous();
        assert_eq!(composer.draft, "one");
        composer.recall_previous();
        assert_eq!(composer.draft, "one");
        composer.recall_next();
        assert_eq!(composer.draft, "two");
        composer.recall_next();
        assert_eq!(composer.draft, "draft");
    }

    #[test]
    fn cycles_permission_and_effort() {
        let mut composer = Composer::new();
        assert_eq!(composer.permission, PermissionMode::Supervised);
        composer.cycle_permission();
        assert_eq!(composer.permission, PermissionMode::AutoEdits);
        composer.cycle_permission();
        composer.cycle_permission();
        assert_eq!(composer.permission, PermissionMode::FullAccess);
        composer.cycle_permission();
        assert_eq!(composer.permission, PermissionMode::Supervised);
        composer.cycle_effort();
        assert_eq!(composer.model_line(), "既定 最小");
        composer.set_model(Some("demo".into()));
        assert_eq!(composer.model_line(), "demo 最小");
    }

    #[test]
    fn permission_labels_match_each_provider() {
        use hisyocode_core::mode_filter::ALL;

        for (provider, labels) in [
            ("claude", ["Default", "Accept edits", "Auto", "Bypass permissions"]),
            ("codex", ["Read Only", "Default", "Default（承認なし）", "Full Access"]),
            ("agy", ["Default", "Accept edits", "Auto", "Bypass"]),
            ("other", ["毎回確認", "編集のみ自動", "自動判定", "確認なし"]),
        ] {
            assert_eq!(ALL.map(|mode| permission_label(Some(provider), &mode)), labels);
        }
        assert_eq!(permission_label(None, &PermissionMode::Supervised), "毎回確認");
    }


    #[test]
    fn clipboard_image_persists_and_dropped_images_use_the_same_prompt_paths() {
        let home = std::env::temp_dir().join("clipboard-attachment-test");
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![1, 2, 3]);
        let drop_image = temp_file("dropped.webp", b"image");
        let drop_text = temp_file("not-image.txt", b"text");
        let mut composer = Composer::new();
        composer.set_draft("既存の入力");
        let text = gpui::ClipboardItem::new_string("貼り付ける文字".into());
        assert!(!composer.attach_clipboard(&home, &text, true).unwrap());
        assert_eq!(text.text().as_deref(), Some("貼り付ける文字"));
        assert!(composer.attach_clipboard(&home, &gpui::ClipboardItem::new_image(&image), true).unwrap());
        let pasted = composer.image_paths()[0].clone();
        assert!(pasted.starts_with(home.join(".hisyocode/attachments")));
        assert_eq!(std::fs::read(&pasted).unwrap(), image.bytes);
        composer.attach_dropped_images(&[drop_image.clone(), drop_text]).unwrap();
        assert_eq!(composer.prompt_text(), "既存の入力");
        assert_eq!(composer.image_paths(), [pasted.clone(), drop_image.clone()]);
        composer.detach(&pasted);
        assert_eq!(composer.image_paths(), [drop_image]);
    }

    #[test]
    fn unsupported_provider_rejects_images_but_keeps_file_and_text_input() {
        let home = std::env::temp_dir();
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![1, 2, 3]);
        let clipboard = gpui::ClipboardItem::new_image(&image);
        let file = temp_file("provider-note.txt", b"text");
        let hint = hisyocode_core::agent::IMAGE_UNSUPPORTED;
        let mut composer = Composer::new();
        assert_eq!(composer.attach_clipboard(&home, &clipboard, false), Err(hint.into()));
        assert_eq!(composer.attach_file(Path::new("shot.png"), false), Err(hint.into()));
        assert!(composer.attachments.is_empty());
        composer.attach_file(&file, false).unwrap();
        assert!(composer.image_paths().is_empty());
        assert!(composer.prompt_text().contains("provider-note.txt"));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn image_attachments_use_a_separate_header() {
        let note = temp_file("note.txt", b"hello");
        let image = temp_file("shot.png", b"png");
        let mut composer = Composer::new();
        composer.set_draft("見て");
        composer.attach(&note).unwrap();
        composer.attach(&image).unwrap();
        let message = composer.message().unwrap();
        assert!(message.contains("添付:\n") && message.contains(&note.display().to_string()), "{message}");
        assert!(message.contains("添付画像:\n") && message.contains(&image.display().to_string()), "{message}");
        let _ = std::fs::remove_file(&note);
        let _ = std::fs::remove_file(&image);
    }

    #[test]
    fn slash_completions_include_builtins_and_skills() {
        let mut composer = Composer::new();
        assert!(composer.slash_query().is_none());
        composer.set_draft("/g");
        let items = composer.slash_completions(&[("guide".into(), "手順".into())]);
        assert!(items.iter().any(|(command, _)| command == "/goal"), "{items:?}");
        assert!(!items.iter().any(|(command, _)| command == "/compact"), "{items:?}");
        composer.set_draft("/gui");
        let items = composer.slash_completions(&[("guide".into(), "手順".into())]);
        assert_eq!(items[0].0, "/guide");
        composer.apply_slash("/guide");
        assert_eq!(composer.draft, "/guide ");
        composer.set_draft("/foo bar");
        assert!(composer.slash_query().is_none());
    }

    #[test]
    fn dollar_completions_filter_skills() {
        let mut composer = Composer::new();
        assert!(composer.dollar_query().is_none());
        composer.set_draft("$gu");
        let items = composer.dollar_completions(&[("guide".into(), "手順".into()), ("other".into(), "別".into())]);
        assert_eq!(items[0].0, "$guide");
        composer.apply_dollar("$guide");
        assert_eq!(composer.draft, "$guide ");
        composer.set_draft("");
        composer.insert_text("@codex/docs-1");
        composer.insert_text("続き");
        assert_eq!(composer.draft, "@codex/docs-1 続き");
    }

    #[test]
    fn stash_prompt_saves_and_restores() {
        let mut composer = Composer::new();
        assert_eq!(composer.stash_prompt(), Err("退避した入力がない".into()));
        composer.set_draft("下書き");
        composer.stash_prompt().unwrap();
        assert_eq!(composer.draft, "");
        assert!(composer.has_prompt_stash());
        composer.stash_prompt().unwrap();
        assert_eq!(composer.draft, "下書き");
        assert!(!composer.has_prompt_stash());
        composer.set_draft("新しい");
        composer.stash_prompt().unwrap();
        composer.set_draft("別の文");
        composer.restore_stash().unwrap();
        assert_eq!(composer.draft, "新しい");
        assert_eq!(composer.prompt_stash.as_ref().map(|item| item.draft.as_str()), Some("別の文"));
    }

    #[test]
    fn cite_appends_quoted_lines() {
        let mut composer = Composer::new();
        composer.cite("方針
リスト");
        assert_eq!(composer.draft, "> 方針
> リスト

");
        composer.cite("追加");
        assert_eq!(composer.draft, "> 方針
> リスト

> 追加

");
    }

    #[test]
    fn cycle_send_mode_toggles_queue_and_now() {
        let mut composer = Composer::new();
        assert_eq!(composer.send_mode, "queue");
        assert_eq!(composer.send_mode_label(), "キュー");
        composer.cycle_send_mode();
        assert_eq!(composer.send_mode, "now");
        assert_eq!(composer.send_mode_label(), "すぐ送る");
        composer.cycle_send_mode();
        assert_eq!(composer.send_mode, "queue");
    }
}
