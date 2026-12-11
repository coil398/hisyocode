//! 入力欄・添付・モデルと権限の切替。送信文は既存の `send` に渡す。

use hisyocode_core::agent::SlashCommand;
use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{div, px, rgb};
use crate::theme::Theme;
use hisyocode_core::session::{PermissionMode, ReasoningEffort};

const HISTORY_CAP: usize = 50;
const MAX_PROMPT_STASHES: usize = 20;
const ATTACH_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// これ以上の貼り付けは入力欄に入れず、ファイルにして添える。
const LONG_PASTE_CHARS: usize = 2000;
const LONG_PASTE_LINES: usize = 50;

const REPLY_LINES: usize = 3;
const REPLY_LINE_CHARS: usize = 120;

fn clip_chars(line: &str, max: usize) -> String {
    match line.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}

pub(crate) fn is_long_paste(text: &str) -> bool {
    text.chars().nth(LONG_PASTE_CHARS).is_some() || text.lines().nth(LONG_PASTE_LINES).is_some()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub path: PathBuf,
    pub bytes: u64,
    pub is_dir: bool,
}

impl Attachment {
    pub fn is_image(&self) -> bool { !self.is_dir && is_image(&self.path) }

    pub fn delivery_label(&self) -> &'static str {
        if self.is_image() { "画像" } else if self.is_dir { "フォルダ参照" } else { "パス参照" }
    }

    pub(crate) fn read(path: &Path, images_supported: bool) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|_| "添付ファイルがありません".to_string())?;
        if meta.is_dir() {
            return Ok(Self { path: path.to_path_buf(), bytes: 0, is_dir: true });
        }
        if !meta.is_file() { return Err("ファイルまたはフォルダ以外は添付できません".into()); }
        if !images_supported && is_image(path) { return Err(hisyocode_core::agent::IMAGE_UNSUPPORTED.into()); }
        let bytes = meta.len();
        if bytes > ATTACH_MAX_BYTES {
            return Err("添付が大きすぎます".into());
        }
        Ok(Self { path: path.to_path_buf(), bytes, is_dir: false })
    }

    /// 添付用の文字ファイルを `~/.hisyocode/attachments/<一意の名前>/<name>` に書く。`name` は添付の表示名になる。
    pub(crate) fn save_text(home: &Path, name: &str, text: &str) -> Result<Self, String> {
        let _span = hisyocode_core::dlog::slow("composer.text.save");
        if text.len() as u64 > ATTACH_MAX_BYTES {
            return Err("貼り付けが大きすぎます".into());
        }
        let (stem, extension) = match name.rsplit_once('.') {
            Some((stem, extension)) => (stem, format!(".{extension}")),
            None => (name, String::new()),
        };
        let stem: String = stem.chars()
            .map(|ch| if ch.is_whitespace() { '-' } else if ch.is_control() || "/\\:*?\"<>|".contains(ch) { '_' } else { ch })
            .take(60).collect();
        let name = format!("{stem}{extension}");
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map_err(|err| err.to_string())?.as_nanos();
        let dir = home.join(".hisyocode").join("attachments").join(format!("text-{}-{clock}", std::process::id()));
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let path = dir.join(name.trim());
        std::fs::write(&path, text).map_err(|err| err.to_string())?;
        Ok(Self { path, bytes: text.len() as u64, is_dir: false })
    }

    pub(crate) fn save_image(
        home: &Path, format: gpui::ImageFormat, bytes: Vec<u8>, images_supported: bool,
    ) -> Result<Self, String> {
        let _span = hisyocode_core::dlog::slow("composer.clipboard.save");
        if !images_supported {
            return Err(hisyocode_core::agent::IMAGE_UNSUPPORTED.into());
        }
        let extension = match format {
            gpui::ImageFormat::Svg => "svg",
            format => format.mime_type().trim_start_matches("image/"),
        };
        if bytes.is_empty() {
            return Err("画像を読み込めませんでした".into());
        }
        if bytes.len() as u64 > ATTACH_MAX_BYTES {
            return Err("画像が大きすぎます".into());
        }
        let dir = home.join(".hisyocode").join("attachments");
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map_err(|err| err.to_string())?.as_nanos();
        let path = dir.join(format!("clipboard-{}-{clock}.{extension}", std::process::id()));
        std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
        std::fs::write(&path, &bytes).map_err(|err| err.to_string())?;
        hisyocode_core::dlog::kv("composer.clipboard_image", &[
            ("format", extension), ("bytes", &bytes.len().to_string()),
        ]);
        Ok(Self { path, bytes: bytes.len() as u64, is_dir: false })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptStash {
    pub draft: String,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Composer {
    pub draft: String,
    pub attachments: Vec<Attachment>,
    /// 返信先の返答の抜粋。送るときに引用として先頭へ付ける。
    pub reply: Option<String>,
    pub model: Option<String>,
    pub effort: Option<ReasoningEffort>,
    pub service_tier: Option<hisyocode_core::agent::CodexSpeed>,
    /// Claude の ultracode。思考量とは別のオン・オフ。
    pub ultracode: bool,
    pub permission: PermissionMode,
    pub send_mode: String,
    history: Vec<String>,
    history_index: Option<usize>,
    stash: Option<String>,
    prompt_stashes: Vec<PromptStash>,
    pub(crate) attachment_epoch: u64,
    pub(crate) draft_revision: u64,
    pub(super) top: std::rc::Rc<std::cell::Cell<Option<gpui::Pixels>>>,
    pub(super) notice_top: std::rc::Rc<std::cell::Cell<Option<gpui::Pixels>>>,
}

impl Default for Composer {
    fn default() -> Self {
        Self {
            draft: String::new(),
            attachments: Vec::new(),
            reply: None,
            model: None,
            effort: None,
            service_tier: None,
            ultracode: false,
            permission: PermissionMode::Supervised,
            send_mode: "queue".into(),
            history: Vec::new(),
            history_index: None,
            stash: None,
            prompt_stashes: Vec::new(),
            attachment_epoch: 0,
            draft_revision: 0,
            top: Default::default(),
            notice_top: Default::default(),
        }
    }
}

impl Composer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_draft(&mut self, text: impl Into<String>) {
        self.draft = text.into();
        self.draft_revision += 1;
        self.history_index = None;
        self.stash = None;
    }

    /// 返信先を返答の先頭数行の抜粋にして控える。
    pub fn set_reply(&mut self, text: &str) {
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let mut excerpt: Vec<String> = lines.by_ref().take(REPLY_LINES).map(|line| clip_chars(line, REPLY_LINE_CHARS)).collect();
        if excerpt.is_empty() {
            return;
        }
        if lines.next().is_some() {
            if let Some(last) = excerpt.last_mut() {
                last.push('…');
            }
        }
        self.reply = Some(excerpt.join("\n"));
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

    #[cfg(test)]
    pub fn attach(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        self.apply_attachment(Attachment::read(path.as_ref(), true)?);
        Ok(())
    }

    pub(crate) fn apply_attachment(&mut self, attachment: Attachment) {
        if !self.attachments.iter().any(|item| item.path == attachment.path) {
            self.attachments.push(attachment);
        }
    }

    /// 添付を同じ位置のまま別のファイルに差し替える。
    pub(crate) fn replace_attachment(&mut self, old: &Path, new: Attachment) {
        if let Some(slot) = self.attachments.iter_mut().find(|item| item.path == old) {
            *slot = new;
            self.attachment_epoch += 1;
        }
    }

    pub fn detach(&mut self, path: &Path) {
        self.attachments.retain(|item| item.path != path);
    }

    pub fn cycle_permission(&mut self) {
        self.permission = match self.permission {
            PermissionMode::Supervised => PermissionMode::AutoEdits,
            PermissionMode::AutoEdits | PermissionMode::AutoReview => PermissionMode::Auto,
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

    /// 返信先の抜粋を引用にした文。返信先が無ければ空。
    pub(super) fn reply_quote(&self) -> String {
        let mut out = String::new();
        if let Some(reply) = &self.reply {
            for line in reply.lines() {
                out.push_str("> ");
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
        }
        out
    }

    pub(crate) fn prompt_text(&self) -> String {
        let mut text = self.reply_quote();
        text.push_str(&self.draft);
        append_paths(&mut text, "添付:", self.attachments.iter().filter(|attachment| !attachment.is_image()));
        text
    }

    /// 添付のパスだけを並べた文。添付が無ければ空。
    pub(crate) fn attachment_text(&self) -> String {
        let mut out = String::new();
        append_paths(&mut out, "添付:", self.attachments.iter().filter(|item| !item.is_image()));
        append_paths(&mut out, "添付画像:", self.attachments.iter().filter(|item| item.is_image()));
        out
    }

    pub fn message(&self) -> Result<String, String> {
        let text = self.draft.trim();
        if text.is_empty() && self.attachments.is_empty() {
            return Err("空".into());
        }
        let mut out = self.reply_quote();
        if self.attachments.is_empty() {
            out.push_str(text);
            return Ok(out);
        }
        if !text.is_empty() {
            out.push_str(text);
            out.push_str("\n\n");
        }
        append_paths(&mut out, "添付:", self.attachments.iter().filter(|item| !item.is_image()));
        append_paths(&mut out, "添付画像:", self.attachments.iter().filter(|item| item.is_image()));
        Ok(out)
    }

    /// `/` で始まる先頭語だけを補完対象にする。空白が入ったら閉じる。
    pub fn slash_query(&self) -> Option<&str> {
        let draft = self.draft.trim_start();
        let rest = draft.strip_prefix('/')?;
        if let Some(arg) = rest.strip_prefix("goal ") {
            if ["pause", "resume", "clear"].iter().any(|name| name.starts_with(arg)) {
                return Some(rest);
            }
        }
        if rest.contains(char::is_whitespace) {
            return None;
        }
        Some(rest)
    }

    pub(crate) fn slash_completions<'a>(&'a self, commands: &'a [SlashCommand]) -> impl Iterator<Item = (String, String)> + 'a {
        self.slash_query().into_iter().flat_map(move |query| {
            commands.iter().filter(move |command| {
                let name = command.name.trim_start_matches('/');
                !name.is_empty() && (name.contains(query)
                    || query.strip_prefix('/').is_some_and(|prefix| name.starts_with(prefix))
                    || command.description.contains(query))
            }).map(|command| (format!("/{}", command.name.trim_start_matches('/')), command.description.clone()))
        })
    }

    pub fn apply_slash(&mut self, command: &str) {
        let trimmed = self.draft.trim_start();
        let prefix_len = self.draft.len() - trimmed.len();
        let rest = if self.slash_query().is_some_and(|query| query.contains(char::is_whitespace)) {
            ""
        } else {
            trimmed.find(char::is_whitespace).map(|index| trimmed[index..].trim_start()).unwrap_or("")
        };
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
            .filter(|item| item.is_image())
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
        self.draft_revision += 1;
        self.attachments.clear();
        self.reply = None;
        self.attachment_epoch += 1;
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
            self.draft_revision += 1;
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
        !self.prompt_stashes.is_empty()
    }

    pub fn prompt_stashes(&self) -> &[PromptStash] {
        &self.prompt_stashes
    }

    pub fn take_prompt_stashes(&mut self) -> Vec<PromptStash> {
        std::mem::take(&mut self.prompt_stashes)
    }

    pub fn set_prompt_stashes(&mut self, mut stashes: Vec<PromptStash>) {
        stashes.truncate(MAX_PROMPT_STASHES);
        self.prompt_stashes = stashes;
    }

    /// 入力中の文を退避して空にする。空で退避があるときは戻す。
    pub fn stash_prompt(&mut self) -> Result<(), String> {
        let has_draft = !self.draft.trim().is_empty() || !self.attachments.is_empty();
        if !has_draft {
            return self.restore_stash();
        }
        self.prompt_stashes.insert(0, PromptStash {
            draft: self.draft.clone(),
            attachments: self.attachments.clone(),
        });
        self.prompt_stashes.truncate(MAX_PROMPT_STASHES);
        self.draft.clear();
        self.draft_revision += 1;
        self.attachments.clear();
        self.attachment_epoch += 1;
        self.history_index = None;
        Ok(())
    }

    /// 下書きと添付を入れ替え、前の分を返す。スレッドを切り替えるときに使う。
    pub fn swap_draft(&mut self, next: PromptStash) -> PromptStash {
        let previous = PromptStash {
            draft: std::mem::take(&mut self.draft),
            attachments: std::mem::take(&mut self.attachments),
        };
        self.reply = None;
        self.set_draft(next.draft);
        self.attachments = next.attachments;
        self.attachment_epoch += 1;
        previous
    }

    #[cfg(test)]
    pub(crate) fn history_is_empty(&self) -> bool {
        self.history.is_empty()
    }

    pub fn restore_stash(&mut self) -> Result<(), String> {
        self.restore_stash_at(0)
    }

    pub fn restore_stash_at(&mut self, index: usize) -> Result<(), String> {
        if index >= self.prompt_stashes.len() {
            return Err("退避した入力がありません".into());
        }
        let stashed = self.prompt_stashes.remove(index);
        if !self.draft.trim().is_empty() || !self.attachments.is_empty() {
            self.prompt_stashes.insert(0, PromptStash {
                draft: self.draft.clone(),
                attachments: self.attachments.clone(),
            });
            self.prompt_stashes.truncate(MAX_PROMPT_STASHES);
        }
        self.draft = stashed.draft;
        self.draft_revision += 1;
        self.attachments = stashed.attachments;
        self.attachment_epoch += 1;
        self.history_index = None;
        Ok(())
    }

    pub fn remove_stash_at(&mut self, index: usize) -> bool {
        if index < self.prompt_stashes.len() {
            self.prompt_stashes.remove(index);
            true
        } else {
            false
        }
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
        window_picker: Option<gpui::Stateful<gpui::Div>>,
        width: gpui::Pixels,
        focused: bool,
        placeholder: &str,
        wysiwyg: bool,
        lang: hisyocode_core::ui_prefs::UiLanguage,
        window: &gpui::Window,
        cx: &mut gpui::Context<crate::root::RootView>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let label = |ja| hisyocode_core::i18n::ui_label(lang, ja);
        let top = self.top.clone();
        let input_height = window.viewport_size().height * 0.4;
        div()
            .id("composer")
            .debug_selector(|| "composer".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(crate::theme::SP_2)
            .w_full()
            .min_w(px(0.))
            .pb(crate::theme::SP_2)
            .rounded(crate::theme::R_LG)
            .bg(rgb(theme.card))
            .border_1()
            .border_color(rgb(if focused { theme.line_strong } else { theme.line }))
            .text_color(rgb(theme.fg[0]))
            .drag_over::<crate::root::DragLink>(move |style, _, _, _| {
                style.border_color(rgb(theme.ring))
            })
            .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| style.border_color(rgb(theme.ring)))
            .can_drop(move |value, _, _| {
                value.downcast_ref::<crate::root::DragLink>().is_some()
                    || value.downcast_ref::<gpui::ExternalPaths>().is_some()
            })
            .on_drop(cx.listener(|root, link: &crate::root::DragLink, window, cx| {
                root.insert_link_to_composer(&link.text, window, cx);
                cx.notify();
            }))
            .on_drop(cx.listener(|root, paths: &gpui::ExternalPaths, _, cx| {
                root.attach_dropped_paths(paths.paths(), cx);
                root.focus_composer();
                cx.notify();
            }))
            .child(gpui::canvas(move |bounds, _, _| top.set(Some(bounds.top())),
                |_, (), _, _| {}).absolute().inset_0())
            .when_some(self.reply.clone(), |composer, reply| composer.child(
                div().id("composer-reply").debug_selector(|| "composer-reply".into())
                    .flex().items_start().gap_2().min_w_0()
                    .mx(crate::theme::SP_3).mt(crate::theme::SP_3).px_2().py_1()
                    .rounded(crate::theme::R_SM).bg(rgb(theme.bg[2]))
                    .child(crate::ui::icon(crate::ui::Icon::Reply, px(12.), theme.fg[2]))
                    .child(div().flex_1().min_w_0().max_h(px(64.)).overflow_hidden()
                        .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                        .child(gpui::SharedString::from(reply)))
                    .child(crate::ui::icon_close_button("remove-reply", "返信を外す", theme)
                        .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                            root.composer.reply = None;
                            cx.notify();
                        }))),
            ))
            .when(!self.attachments.is_empty(), |composer| composer.child(
                div().id("composer-attachments").flex().flex_wrap().gap_1()
                    .mx(crate::theme::SP_3).mt(crate::theme::SP_3)
                    .max_h(px(82.)).overflow_y_scroll()
                    .children(self.attachments.iter().enumerate().map(|(index, item)| {
                        let path = item.path.clone();
                        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
                        let image = item.is_image();
                        let animated = path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("gif"));
                        let is_dir = item.is_dir;
                        let tooltip = if image {
                            label("画像として送信 · クリックで書き込み").to_owned()
                        } else if is_dir {
                            format!("{} · {}", label("フォルダのパスを参照として送信"), path.display())
                        } else {
                            format!("{} · {}", label("ファイルのパスを参照として送信"), path.display())
                        };
                        let open_path = path.clone();
                        div().when(image && !animated, |chip| chip.image_cache(crate::ui::file_image_cache(&path)))
                            .id(("composer-attachment", index)).flex().items_center().gap_1()
                            .h(px(36.)).max_w(px(200.)).px_1().rounded(crate::theme::R_SM)
                            .bg(rgb(theme.bg[2])).text_size(crate::theme::TEXT_MICRO)
                            .debug_selector(move || format!("composer-attachment-{index}"))
                            .tooltip(crate::theme::tooltip(tooltip))
                            .when(image, |chip| chip.child(
                                div().id(("composer-attachment-open", index)).flex_shrink_0().cursor_pointer()
                                    .debug_selector(|| "composer-attachment-open".into())
                                    .tooltip(crate::theme::tooltip(label("画像として送信 · クリックで書き込み")))
                                    .on_click(cx.listener(move |root, _: &gpui::ClickEvent, window, cx| {
                                        root.open_annotation(&open_path, window, cx);
                                    }))
                                    .map(|thumbnail| {
                                        if animated {
                                            thumbnail.child(crate::transcript_image::file_thumbnail(path.clone()).size(px(28.)))
                                        } else {
                                            thumbnail.child(gpui::img(path.clone()).size(px(28.))
                                                .object_fit(gpui::ObjectFit::Contain))
                                        }
                                    })))
                            .when(!image, |chip| chip.child(crate::ui::icon(
                                if is_dir { crate::ui::Icon::Folder } else { crate::ui::Icon::File }, px(14.), theme.fg[1])))
                            .child(crate::theme::single_line(name))
                            .when(!image, |chip| chip.child(div().text_size(crate::theme::TEXT_MICRO)
                                .text_color(rgb(theme.fg[2])).child("参照")))
                            .child(crate::ui::icon_close_button(("remove-attachment", index), label("添付を外す"), theme)
                                .on_click(cx.listener(move |root, _: &gpui::ClickEvent, _, cx| {
                                    root.composer.detach(&path);
                                    cx.notify();
                                })))
                    })),
            ))
            .child(crate::ui::animated_height(
                "composer-input-height", (width - px(2.)).max(px(0.)),
                div()
                    .id("composer-input")
                    .cursor_text()
                    .w_full()
                    .min_w(px(0.))
                    .px(crate::theme::SP_3)
                    .when(self.attachments.is_empty() && self.reply.is_none(), |field| field.pt(crate::theme::SP_3))
                    .whitespace_normal()
                    .child(crate::root::composer_input_field(input, &self.draft, placeholder, wysiwyg, cx)
                        .max_h(input_height)),
                crate::theme::MOTION_FAST,
            ))
            .children(window_picker)
            .child(toolbar)
    }
}

pub(crate) fn is_image(path: &Path) -> bool {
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

use hisyocode_core::settings_catalog::provider_permission_text as permission_text;

pub fn effort_label(effort: &ReasoningEffort) -> String {
    match effort {
        ReasoningEffort::Minimal => "最小".to_string(),
        ReasoningEffort::Low => "低".to_string(),
        ReasoningEffort::Medium => "中".to_string(),
        ReasoningEffort::High => "高".to_string(),
        ReasoningEffort::XHigh => "最高".to_string(),
        ReasoningEffort::Other(name) => hisyocode_core::model_catalog::common_effort_label(name).unwrap_or(name).to_string(),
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
    fn long_pastes_are_detected_by_length_or_lines() {
        assert!(!is_long_paste("短い文"));
        assert!(!is_long_paste(&"あ".repeat(LONG_PASTE_CHARS)));
        assert!(is_long_paste(&"あ".repeat(LONG_PASTE_CHARS + 1)));
        assert!(!is_long_paste(&"a\n".repeat(LONG_PASTE_LINES)));
        assert!(is_long_paste(&"a\n".repeat(LONG_PASTE_LINES + 1)));
    }

    #[test]
    fn pasted_text_is_saved_as_an_attachment_file() {
        let home = std::env::temp_dir().join(format!("paste-attachment-test-{}", std::process::id()));
        let item = Attachment::save_text(&home, "貼り付け.txt", "本文\n二行目").unwrap();
        assert!(item.path.starts_with(home.join(".hisyocode/attachments")));
        assert_eq!(std::fs::read_to_string(&item.path).unwrap(), "本文\n二行目");
        assert_eq!(item.path.file_name().unwrap(), "貼り付け.txt");
        assert!(!is_image(&item.path));
        let _ = std::fs::remove_dir_all(&home);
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
    fn attach_accepts_files_and_folders_with_correct_delivery_types() {
        let mut composer = Composer::new();
        assert_eq!(
            composer.attach("/tmp/example-missing-hisyocode-attach"),
            Err("添付ファイルがありません".into())
        );
        let dir = std::env::temp_dir().join(format!("hisyocode-folder-{}.png", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = temp_file("document.pdf", b"pdf");
        let image = temp_file("photo.png", b"png");
        composer.attach(&dir).unwrap();
        composer.attach(&pdf).unwrap();
        composer.attach(&image).unwrap();
        assert!(composer.attachments[0].is_dir);
        assert!(!composer.attachments[0].is_image());
        assert_eq!(composer.attachments[0].delivery_label(), "フォルダ参照");
        assert!(!composer.attachments[1].is_dir);
        assert!(!composer.attachments[1].is_image());
        assert_eq!(composer.attachments[1].delivery_label(), "パス参照");
        assert!(composer.attachments[2].is_image());
        assert_eq!(composer.attachments[2].delivery_label(), "画像");
        assert!(composer.prompt_text().contains(&format!("添付:\n{}", dir.display())));
        assert!(composer.prompt_text().contains(&pdf.display().to_string()));
        assert!(!composer.prompt_text().contains(&image.display().to_string()));
        assert_eq!(composer.image_paths(), [image.clone()]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&pdf);
        let _ = std::fs::remove_file(&image);
    }

    #[test]
    fn attached_gif_stays_in_image_paths_as_the_original_file() {
        let gif_bytes = [
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00,
            0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02,
            0x44, 0x01, 0x00, 0x3b,
        ];
        let gif = temp_file("motion.gif", &gif_bytes);
        let mut composer = Composer::new();

        composer.attach(&gif).unwrap();

        assert_eq!(composer.image_paths(), [gif.clone()]);
        assert_eq!(std::fs::read(&gif).unwrap(), gif_bytes);
        let _ = std::fs::remove_file(&gif);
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
            ("claude", ["毎回確認", "編集は自動", "自動判定", "確認なし"]),
            ("codex", ["毎回確認", "編集は自動", "自動判定", "確認なし"]),
            ("agy", ["毎回確認", "編集は自動", "自動判定", "確認なし"]),
            ("other", ["毎回確認", "編集は自動", "自動判定", "確認なし"]),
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
        assert!(text.entries().iter().all(|entry| !matches!(entry, gpui::ClipboardEntry::Image(_))));
        assert_eq!(text.text().as_deref(), Some("貼り付ける文字"));
        composer.apply_attachment(Attachment::save_image(&home, image.format, image.bytes.clone(), true).unwrap());
        let pasted = composer.image_paths()[0].clone();
        assert!(pasted.starts_with(home.join(".hisyocode/attachments")));
        assert_eq!(std::fs::read(&pasted).unwrap(), image.bytes);
        for path in [drop_image.clone(), drop_text].iter().filter(|path| is_image(path)) {
            composer.apply_attachment(Attachment::read(path, true).unwrap());
        }
        assert_eq!(composer.prompt_text(), "既存の入力");
        assert_eq!(composer.image_paths(), [pasted.clone(), drop_image.clone()]);
        composer.detach(&pasted);
        assert_eq!(composer.image_paths(), [drop_image]);
    }

    #[test]
    fn unsupported_provider_rejects_images_but_keeps_file_and_text_input() {
        let home = std::env::temp_dir();
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, vec![1, 2, 3]);
        let file = temp_file("provider-note.txt", b"text");
        let image_path = temp_file("provider-shot.png", b"png");
        let hint = hisyocode_core::agent::IMAGE_UNSUPPORTED;
        let mut composer = Composer::new();
        assert_eq!(Attachment::save_image(&home, image.format, image.bytes, false), Err(hint.into()));
        assert_eq!(Attachment::read(&image_path, false), Err(hint.into()));
        assert!(composer.attachments.is_empty());
        composer.apply_attachment(Attachment::read(&file, false).unwrap());
        assert!(composer.image_paths().is_empty());
        assert!(composer.prompt_text().contains("provider-note.txt"));
        std::fs::remove_file(file).unwrap();
        std::fs::remove_file(image_path).unwrap();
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
    fn slash_completion_filters_the_supplied_commands() {
        let mut composer = Composer::new();
        let commands = [
            SlashCommand { name: "guide".into(), description: "手順".into() },
            SlashCommand { name: "plugin:review".into(), description: "レビュー".into() },
        ];
        assert!(composer.slash_query().is_none());
        composer.set_draft("/");
        assert_eq!(composer.slash_completions(&commands).count(), 2);
        composer.set_draft("/gui");
        assert_eq!(composer.slash_completions(&commands).collect::<Vec<_>>(), [("/guide".into(), "手順".into())]);
        composer.set_draft("/goal pa");
        composer.apply_slash("/goal pause");
        assert_eq!(composer.draft, "/goal pause ");
        composer.set_draft("/gui");
        composer.apply_slash("/guide");
        assert_eq!(composer.draft, "/guide ");
        composer.set_draft("/レビュー");
        assert_eq!(composer.slash_completions(&commands).next().unwrap().0, "/plugin:review");
        composer.set_draft("/foo bar");
        assert!(composer.slash_query().is_none());
    }

    #[test]
    fn stash_prompt_saves_and_restores() {
        let mut composer = Composer::new();
        assert_eq!(composer.stash_prompt(), Err("退避した入力がありません".into()));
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
        assert_eq!(composer.prompt_stashes()[0].draft, "別の文");
    }

    #[test]
    fn stashes_restore_by_index_swap_and_remove() {
        let mut composer = Composer::new();
        composer.set_draft("一つ目");
        composer.stash_prompt().unwrap();
        composer.set_draft("二つ目");
        composer.stash_prompt().unwrap();
        composer.set_draft("現在");
        composer.restore_stash_at(1).unwrap();
        assert_eq!(composer.draft, "一つ目");
        assert_eq!(composer.prompt_stashes()[0].draft, "現在");
        assert_eq!(composer.prompt_stashes()[1].draft, "二つ目");
        assert!(composer.remove_stash_at(1));
        assert!(!composer.remove_stash_at(9));
        assert_eq!(composer.prompt_stashes().len(), 1);
    }

    #[test]
    fn prompt_stashes_are_limited_to_twenty() {
        let mut composer = Composer::new();
        for index in 0..25 {
            composer.set_draft(format!("下書き {index}"));
            composer.stash_prompt().unwrap();
        }
        assert_eq!(composer.prompt_stashes().len(), 20);
        assert_eq!(composer.prompt_stashes()[0].draft, "下書き 24");
        assert_eq!(composer.prompt_stashes()[19].draft, "下書き 5");
    }

    #[test]
    fn reply_quotes_the_excerpt_ahead_of_the_message_and_clears_on_send() {
        let mut composer = Composer::new();
        composer.set_reply("一行目\n\n二行目\n三行目\n四行目");
        assert_eq!(composer.reply.as_deref(), Some("一行目\n二行目\n三行目…"));
        composer.set_draft("了解");
        assert_eq!(composer.prompt_text(), "> 一行目\n> 二行目\n> 三行目…\n\n了解");
        assert_eq!(composer.take_sent().unwrap(), "> 一行目\n> 二行目\n> 三行目…\n\n了解");
        assert!(composer.reply.is_none());
        composer.set_reply("   ");
        assert!(composer.reply.is_none());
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
