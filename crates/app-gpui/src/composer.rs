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
            send_mode: "now".into(),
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
                        let root = cx.weak_entity();
                        div().when(image && !animated, |chip| chip.image_cache(crate::ui::file_image_cache(&path)))
                            .when(image, |chip| crate::transcript::image::ImageTarget::file(&path).attach(chip, root))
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
                                            thumbnail.child(crate::transcript::image::file_thumbnail(path.clone()).size(px(28.)))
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
        ReasoningEffort::Other(name) => hisyocode_core::providers::model_catalog::common_effort_label(name).unwrap_or(name).to_string(),
    }
}

#[cfg(test)]
mod tests;
