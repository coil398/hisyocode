use std::{
    borrow::Cow, collections::{BTreeMap, HashMap}, io::Cursor, ops::Range, path::{Path, PathBuf}, rc::Rc, sync::Arc,
};

use gpui::prelude::*;
use gpui::{
    div, img, rgb, uniform_list, AnyElement, ClickEvent, Context, Div, FontWeight, Image,
    ImageFormat, ListHorizontalSizingBehavior, RenderImage, ScrollHandle, Stateful, UniformListScrollHandle, Window,
};
use hisyocode_core::{
    context_chips,
    text::file_view::{self, FileDraft, HtmlBlock, HtmlBlockKind, Kind, PdfPage, TextFile},
    i18n::{format_error, ui_label},
    ui_prefs::UiLanguage,
};

use crate::{
    root::{input_field, Focus, InputField, SelectableText, TextRegion},
    transcript::markdown as transcript_markdown,
    transcript::view::MarkdownView,
    ui::ButtonVariant,
};

use super::{markdown_path, theme, ui, FilePreview, FileTabScope, LoadedPreview, PreviewTarget, RootView, Theme};

pub(super) enum Document {
    Plain,
    Table(Result<Arc<file_view::Table>, &'static str>),
    Html(Vec<file_view::HtmlBlock>),
    Markdown(transcript_markdown::Document),
    Archive(file_view::Archive),
    Pdf(Vec<Page>),
}

pub(super) enum Page {
    Text(String),
    Image(Arc<Image>),
}

impl Document {
    pub(super) fn parse(file: &TextFile) -> Self {
        match file.kind {
            Kind::Table => Self::Table(file_view::Table::parse(&file.path, &file.text).map(Arc::new)),
            Kind::Html => Self::Html(file_view::html_blocks(file.source_text())),
            Kind::Text if markdown_path(&file.path) => Self::Markdown(transcript_markdown::parse(&file.text)),
            _ => Self::Plain,
        }
    }

    pub(super) fn load(file: &TextFile) -> Result<Self, String> {
        match file.kind {
            Kind::Archive => file_view::Archive::load(&file.path).map(Self::Archive),
            Kind::Pdf => Ok(Self::Pdf(
                file_view::pdf_pages(&file.path)
                    .into_iter()
                    .map(|page| match page {
                        PdfPage::Text(text) => Page::Text(text),
                        PdfPage::Png(bytes) => {
                            Page::Image(Arc::new(Image::from_bytes(ImageFormat::Png, bytes)))
                        }
                    })
                    .collect(),
            )),
            _ => Ok(Self::parse(file)),
        }
    }

    pub(super) fn has_source(&self) -> bool {
        matches!(self, Self::Table(_) | Self::Html(_) | Self::Markdown(_))
    }
}

#[derive(Default)]
pub(super) struct DocumentState {
    pub source: bool,
    edit: Option<FileDraft>,
    revision: Option<Revision>,
    page: usize,
    entry: Option<(usize, Result<EntryBody, &'static str>)>,
    confirmation: Option<Discard>,
    save_error: Option<file_view::SaveError>,
    saved: bool,
    scroll: ScrollHandle,
    table_scroll: UniformListScrollHandle,
}

impl DocumentState {
    pub(super) fn new(source: bool, edit: Option<FileDraft>) -> Self {
        Self { source, edit, ..Self::default() }
    }

    pub(super) fn editing(&self) -> bool {
        self.edit.is_some()
    }
}

#[derive(Default)]
pub(in crate::root) struct FileDrafts {
    home: Option<PathBuf>,
    pending: BTreeMap<FileTabScope, BTreeMap<PathBuf, Option<FileDraft>>>,
}

impl FileDrafts {
    pub(super) fn load(&self, scope: &FileTabScope, path: &Path) -> Option<FileDraft> {
        if let Some(draft) = self.pending.get(scope).and_then(|paths| paths.get(path)) {
            return draft.clone();
        }
        match FileDraft::load(self.home.as_deref()?, &scope.draft_key(), path) {
            Ok(draft) => draft,
            Err(error) => {
                hisyocode_core::dlog::err("file_preview.draft.load", &error);
                None
            }
        }
    }
}

fn editor_text(original: &str) -> Cow<'_, str> {
    if original.contains("\r\n") {
        Cow::Owned(original.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(original)
    }
}

fn file_edit_changed(draft: &FileDraft) -> bool {
    draft.text != editor_text(&draft.original)
}

fn edited_source(draft: &FileDraft) -> Cow<'_, str> {
    if !file_edit_changed(draft) {
        return Cow::Borrowed(&draft.original);
    }
    let breaks = draft.original.bytes().filter(|&byte| byte == b'\n').count();
    let crlf = draft.original.matches("\r\n").count();
    match crlf {
        0 => Cow::Borrowed(&draft.text),
        count if count == breaks => Cow::Owned(draft.text.replace('\n', "\r\n")),
        _ => Cow::Owned(restore_mixed_endings(&draft.original, &draft.text, crlf >= breaks - crlf)),
    }
}

fn restore_mixed_endings(original: &str, edited: &str, prefer_crlf: bool) -> String {
    fn positions<'a>(lines: impl Iterator<Item = &'a str>) -> HashMap<&'a str, Vec<usize>> {
        let mut positions = HashMap::<_, Vec<_>>::new();
        for (index, line) in lines.enumerate() {
            positions.entry(line).or_default().push(index);
        }
        positions
    }

    fn next_match(positions: &HashMap<&str, Vec<usize>>, line: &str, after: usize) -> usize {
        positions.get(line)
            .and_then(|indices| indices.get(indices.partition_point(|&index| index <= after)))
            .map_or(usize::MAX, |&index| index - after)
    }

    // The common text on either side of an edit also identifies surviving
    // line breaks when the edit splits or joins a line.
    let normalized = editor_text(original);
    let shared_prefix = normalized.bytes().zip(edited.bytes()).take_while(|(a, b)| a == b);
    let (prefix_bytes, prefix_breaks) = shared_prefix.fold((0, 0), |(bytes, breaks), (byte, _)| {
        (bytes + 1, breaks + usize::from(byte == b'\n'))
    });
    let suffix_breaks = normalized.bytes().rev().zip(edited.bytes().rev())
        .take(normalized.len().min(edited.len()) - prefix_bytes)
        .take_while(|(a, b)| a == b)
        .filter(|(byte, _)| *byte == b'\n').count();
    let original: Vec<_> = original.split('\n').map(|line| {
        line.strip_suffix('\r').map_or((line, false), |content| (content, true))
    }).collect();
    let edited: Vec<_> = edited.split('\n').collect();
    let prefix = original.iter().zip(&edited).take_while(|((line, _), edit)| line == *edit).count();
    let suffix = original[prefix..].iter().rev().zip(edited[prefix..].iter().rev())
        .take_while(|((line, _), edit)| line == *edit).count();
    let (old, new) = (&original[prefix..original.len() - suffix], &edited[prefix..edited.len() - suffix]);
    let old_positions = positions(old.iter().map(|&(line, _)| line));
    let new_positions = positions(new.iter().copied());
    let mut endings = Vec::with_capacity(edited.len());
    endings.extend(original[..prefix].iter().map(|&(_, crlf)| crlf));
    let (mut i, mut j) = (0, 0);
    while j < new.len() {
        let Some(&(line, crlf)) = old.get(i) else {
            endings.resize(endings.len() + new.len() - j, endings.last().copied().unwrap_or(prefer_crlf));
            break;
        };
        if line != new[j] {
            let deleted = next_match(&old_positions, new[j], i);
            let inserted = next_match(&new_positions, line, j);
            if deleted < inserted {
                i += deleted;
                continue;
            }
            if inserted < usize::MAX {
                endings.resize(endings.len() + inserted, endings.last().copied().unwrap_or(prefer_crlf));
                j += inserted;
                continue;
            }
        }
        endings.push(crlf);
        i += 1;
        j += 1;
    }
    endings.extend(original[original.len() - suffix..].iter().map(|&(_, crlf)| crlf));
    let copy_endings = |start: usize, originals: &[(&str, bool)], endings: &mut [bool]| {
        for (ending, &(_, crlf)) in endings[start..].iter_mut().zip(originals) {
            *ending = crlf;
        }
    };
    copy_endings(0, &original[..prefix_breaks], &mut endings);
    copy_endings(
        edited.len() - 1 - suffix_breaks,
        &original[original.len() - 1 - suffix_breaks..original.len() - 1],
        &mut endings,
    );
    let mut source = String::with_capacity(edited.iter().map(|line| line.len() + 1).sum());
    for (index, (line, crlf)) in edited.iter().zip(endings).enumerate() {
        source.push_str(line);
        if index + 1 < edited.len() {
            source.push_str(if crlf { "\r\n" } else { "\n" });
        }
    }
    source
}

fn display_span(text: &mut String, value: &str, separator: &str) -> Range<usize> {
    let start = text.len();
    text.push_str(value);
    let end = text.len();
    text.push_str(separator);
    start..end
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::root) enum PreviewImage {
    Archive(Arc<RenderImage>),
    Pdf(Arc<Image>),
}

enum EntryBody {
    Text(TextFile, Document),
    Image(Arc<RenderImage>),
}

#[derive(Clone, Copy)]
enum Discard {
    Edit,
    Reload,
    Close,
}

pub(super) enum Position {
    Line(usize),
    Cell { line: usize, column: usize, heading: String },
    Page(usize),
    Entry(String),
}

impl Position {
    fn label(&self, path: &str, lang: UiLanguage) -> String {
        match self {
            Self::Line(line) => format!("{path}:{line}"),
            Self::Cell { line, column, heading } => match lang {
                UiLanguage::Ja => format!("{path} {line}行目・{column}列目{heading}"),
                UiLanguage::En => format!("{path} (line {line}, column {column}){heading}"),
            },
            Self::Page(page) => match lang {
                UiLanguage::Ja => format!("{path} {page}ページ"),
                UiLanguage::En => format!("{path} (page {page})"),
            },
            Self::Entry(name) => format!("{path} / {name}"),
        }
    }
}

struct Revision {
    position: Position,
    excerpt: String,
    note: String,
}

const ASK: &str = "AI に修正を頼む";
const UNSUPPORTED_ENTRY: &str = "ZIP 内のファイルをプレビューできませんでした";

fn excerpt(text: &str) -> String {
    let end = text.char_indices().nth(400).map_or(text.len(), |(offset, _)| offset);
    let mut excerpt = text[..end].trim().to_owned();
    if end < text.len() {
        excerpt.push('…');
    }
    excerpt
}

fn button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    active: bool,
    theme: Theme,
    cx: &mut Context<RootView>,
    action: impl Fn(&mut RootView) -> Result<(), String> + 'static,
) -> Stateful<Div> {
    ui::compact_button(id, label, ButtonVariant::Secondary, active, enabled, theme)
        .debug_selector(move || id.into())
        .when(enabled, |button| {
            button.on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.last_error = action(root).err();
                root.ensure_focus_for_window(window, cx).focus(window);
                cx.notify();
            }))
        })
}

impl RootView {
    pub(in crate::root) fn start_file_draft_store(&mut self, home: &Path, cx: &mut Context<Self>) {
        self.file_drafts.home = Some(home.to_owned());
        cx.on_app_quit(|root, _| {
            root.flush_file_drafts();
            std::future::ready(())
        }).detach();
    }

    pub(in crate::root) fn flush_file_drafts(&mut self) {
        let Some(home) = &self.file_drafts.home else { return };
        self.file_drafts.pending.retain(|scope, paths| {
            let key = scope.draft_key();
            paths.retain(|path, draft| match FileDraft::store(home, &key, path, draft.as_ref()) {
                Ok(()) => false,
                Err(error) => {
                    hisyocode_core::dlog::err("file_preview.draft.save", &error);
                    true
                }
            });
            !paths.is_empty()
        });
    }

    fn clear_file_draft(&mut self, path: &Path) {
        if self.file_drafts.home.is_some() {
            let scope = self.file_tab_scope();
            self.file_drafts.pending.entry(scope).or_default().insert(path.to_owned(), None);
            self.flush_file_drafts();
        }
    }

    pub(in crate::root) fn sync_file_preview_image(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        let next = if visible && !self.file_preview_pending() {
            self.active_file_preview().zip(self.active_document_state()).and_then(|(preview, state)| {
                match &preview.document {
                    Document::Pdf(pages) => match pages.get(state.page)? {
                        Page::Image(image) => Some(PreviewImage::Pdf(image.clone())),
                        Page::Text(_) => None,
                    },
                    Document::Archive(_) => match &state.entry {
                        Some((_, Ok(EntryBody::Image(image)))) => Some(PreviewImage::Archive(image.clone())),
                        _ => None,
                    },
                    _ => None,
                }
            })
        } else {
            None
        };
        if self.file_preview_image == next {
            return;
        }
        let image = match std::mem::replace(&mut self.file_preview_image, next) {
            Some(PreviewImage::Archive(image)) => Some(image),
            Some(PreviewImage::Pdf(source)) => {
                let image = source.clone().get_render_image(window, cx);
                source.remove_asset(cx);
                image
            }
            None => None,
        };
        if let Some(image) = image {
            let _ = window.drop_image(image);
        }
    }

    fn active_document_state(&self) -> Option<&DocumentState> {
        let tabs = self.file_tabs.get(&self.file_tab_scope())?;
        Some(&tabs.files[tabs.active?].state)
    }

    fn active_document_state_mut(&mut self) -> Option<&mut DocumentState> {
        let scope = self.file_tab_scope();
        let tabs = self.file_tabs.get_mut(&scope)?;
        Some(&mut tabs.files[tabs.active?].state)
    }

    pub(in crate::root) fn file_document_input(&self) -> Option<InputField> {
        if self.file_preview_pending() {
            return None;
        }
        let state = self.active_document_state()?;
        if state.confirmation.is_some() {
            return None;
        }
        if state.edit.is_some() {
            return Some(InputField::FileEditor);
        }
        state.revision.as_ref().map(|_| InputField::FileRevision)
    }

    pub(in crate::root) fn file_document_text(&self, field: InputField) -> &str {
        let Some(state) = self.active_document_state() else {
            return "";
        };
        if field == InputField::FileEditor {
            state.edit.as_ref().map_or("", |edit| edit.text.as_str())
        } else {
            state.revision.as_ref().map_or("", |revision| revision.note.as_str())
        }
    }

    pub(in crate::root) fn set_file_document_text(&mut self, field: InputField, text: String) {
        if field == InputField::FileEditor {
            let scope = self.file_tab_scope();
            let Some(path) = self.file_view().map(|file| file.path.clone()) else { return };
            let persist = self.file_drafts.home.is_some();
            let Some(edit) = self.active_document_state_mut().and_then(|state| state.edit.as_mut()) else {
                return;
            };
            if edit.text != text {
                edit.text = text;
                if persist {
                    let draft = file_edit_changed(edit).then(|| edit.clone());
                    self.file_drafts.pending.entry(scope).or_default().insert(path, draft);
                }
            }
        } else if let Some(revision) = self.active_document_state_mut().and_then(|state| state.revision.as_mut()) {
            revision.note = text;
        }
    }

    pub(in crate::root) fn save_file_edit(&mut self) -> Result<(), String> {
        let preview = self.active_file_preview().cloned().ok_or("ファイルがありません")?;
        let state = self.active_document_state_mut().ok_or("ファイルがありません")?;
        if state.confirmation.is_some() {
            return Ok(());
        }
        let Some(edit) = &state.edit else {
            return Ok(());
        };
        let _span = hisyocode_core::dlog::slow("file_preview.save");
        let text = edited_source(edit);
        if let Err(error) = file_view::save_text(&preview.file.path, &edit.original, &text) {
            hisyocode_core::dlog::err("file_preview.save", error.message());
            state.save_error = Some(error);
            return Ok(());
        }
        let file = TextFile::from_source(preview.file.path.clone(), preview.file.kind, text.into_owned());
        state.edit = None;
        let source = state.source;
        self.clear_file_draft(&preview.file.path);
        self.apply_file_preview(
            self.file_tab_scope(),
            LoadedPreview::editable(file),
            preview.lines.target.map(|index| index + 1),
            false,
            None,
        );
        let state = self.active_document_state_mut().unwrap();
        state.source = source;
        state.saved = true;
        self.reset_file_document_input();
        self.focus_composer();
        Ok(())
    }

    pub(super) fn request_close_edited_file(&mut self, index: usize) -> bool {
        let scope = self.file_tab_scope();
        let Some(tabs) = self.file_tabs.get_mut(&scope) else {
            return false;
        };
        let tab = &mut tabs.files[index];
        if !tab.state.edit.as_ref().is_some_and(file_edit_changed) {
            return false;
        }
        tab.state.confirmation = Some(Discard::Close);
        tabs.select(Some(index));
        self.reset_file_document_input();
        self.focus = Focus::FileDocument;
        true
    }

    pub(in crate::root) fn escape_file_document(&mut self) -> bool {
        if self.focus != Focus::FileDocument {
            return false;
        }
        let Some(state) = self.active_document_state_mut() else {
            return false;
        };
        if state.confirmation.take().is_some() {
            return true;
        }
        if state.revision.take().is_some() {
            self.reset_file_document_input();
            self.focus_composer();
            return true;
        }
        if state.edit.is_some() {
            self.request_discard(Discard::Edit);
            return true;
        }
        false
    }

    fn request_discard(&mut self, action: Discard) {
        let Some(state) = self.active_document_state_mut() else {
            return;
        };
        if state.edit.as_ref().is_some_and(file_edit_changed) {
            state.confirmation = Some(action);
        } else {
            self.discard_file_edit(action);
        }
    }

    fn discard_file_edit(&mut self, action: Discard) {
        let Some(preview) = self.active_file_preview().cloned() else {
            return;
        };
        let Some(state) = self.active_document_state_mut() else {
            return;
        };
        state.confirmation = None;
        if matches!(action, Discard::Reload) {
            match PreviewTarget::load(&preview.file.path, false) {
                Ok(PreviewTarget::File(loaded)) => {
                    let source = state.source;
                    state.edit = None;
                    self.apply_file_preview(
                        self.file_tab_scope(),
                        loaded,
                        preview.lines.target.map(|index| index + 1),
                        false,
                        None,
                    );
                    self.active_document_state_mut().unwrap().source = source;
                }
                _ => {
                    self.last_error = Some("ファイルを読み直せませんでした".into());
                    return;
                }
            }
        } else {
            state.edit = None;
            state.save_error = None;
        }
        self.clear_file_draft(&preview.file.path);
        if matches!(action, Discard::Close) {
            self.close_active_file_tab();
        }
        self.reset_file_document_input();
        self.focus_composer();
    }

    fn start_file_edit(&mut self) -> Result<(), String> {
        let preview = self.active_file_preview().cloned().ok_or("ファイルがありません")?;
        if !preview.editable {
            return Ok(());
        }
        let source = self.active_document_state().unwrap().source;
        let file = file_view::load(&preview.file.path)?;
        let edit = FileDraft {
            original: file.source_text().to_owned(),
            text: editor_text(file.source_text()).into_owned(),
        };
        self.apply_file_preview(
            self.file_tab_scope(),
            LoadedPreview::editable(file),
            preview.lines.target.map(|index| index + 1),
            false,
            None,
        );
        let state = self.active_document_state_mut().unwrap();
        state.source = source;
        state.edit = Some(edit);
        state.revision = None;
        state.saved = false;
        self.clear_readonly_selection();
        self.reset_file_document_input();
        self.focus = Focus::FileDocument;
        Ok(())
    }

    fn toggle_file_source(&mut self) -> Result<(), String> {
        if let Some(state) = self.active_document_state_mut() {
            state.source = !state.source;
        }
        self.clear_readonly_selection();
        self.context_menu = None;
        Ok(())
    }

    fn select_archive_entry(&mut self, index: usize) -> Result<(), String> {
        let preview = self.active_file_preview().cloned().ok_or("ファイルがありません")?;
        let Document::Archive(archive) = &preview.document else {
            return Ok(());
        };
        let Some(entry) = archive.entries().get(index).filter(|entry| !entry.directory) else {
            return Ok(());
        };
        let path = std::path::PathBuf::from(&entry.name);
        let kind = file_view::kind_for(&path);
        let body = archive.extract(index).and_then(|bytes| match kind {
            Kind::Image => archive_image(bytes).map(EntryBody::Image).ok_or(UNSUPPORTED_ENTRY),
            kind if kind.editable() => {
                let text = file_view::decode_text(bytes).map_err(|_| UNSUPPORTED_ENTRY)?;
                let file = TextFile::from_source(path, kind, text);
                let document = Document::parse(&file);
                Ok(EntryBody::Text(file, document))
            }
            _ => Err(UNSUPPORTED_ENTRY),
        });
        let state = self.active_document_state_mut().unwrap();
        state.entry = Some((index, body));
        state.source = false;
        state.scroll.set_offset(Default::default());
        state.revision = None;
        self.reset_file_document_input();
        self.focus_composer();
        Ok(())
    }

    fn move_pdf_page(&mut self, offset: isize) -> Result<(), String> {
        let Some(preview) = self.active_file_preview() else {
            return Ok(());
        };
        let Document::Pdf(pages) = &preview.document else {
            return Ok(());
        };
        let last = pages.len().saturating_sub(1);
        let state = self.active_document_state_mut().unwrap();
        state.page = state.page.saturating_add_signed(offset).min(last);
        state.revision = None;
        state.scroll.set_offset(Default::default());
        self.reset_file_document_input();
        self.focus_composer();
        Ok(())
    }

    pub(super) fn can_request_file_revision(&self) -> bool {
        !self.composer_secret()
            && !self.displaying_web_plugin()
            && (self.new_composer() || self.transcript_session().is_some())
    }

    fn request_file_revision(&mut self, position: Position, text: &str) {
        if !self.can_request_file_revision() {
            return;
        }
        if let Some(state) = self.active_document_state_mut() {
            state.revision = Some(Revision { position, excerpt: excerpt(text), note: String::new() });
            self.clear_readonly_selection();
            self.reset_file_document_input();
            self.focus = Focus::FileDocument;
        }
    }

    fn insert_file_revision(&mut self) -> Result<(), String> {
        if !self.can_request_file_revision() {
            return Ok(());
        }
        let lang = self.fill.prefs.language;
        let path = self.active_file_preview().ok_or("ファイルがありません")?.file.path.display().to_string();
        let state = self.active_document_state_mut().unwrap();
        if state.revision.as_ref().is_none_or(|revision| revision.note.trim().is_empty()) {
            return Ok(());
        }
        let revision = state.revision.take().unwrap();
        let location = revision.position.label(&path, lang);
        let citation = if revision.excerpt.is_empty() {
            String::new()
        } else {
            format!(
                "\n{}",
                revision.excerpt.lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n")
            )
        };
        let note = format!(
            "{}{}\n\n{}",
            ui_label(lang, "次の箇所を修正してください。"),
            citation,
            revision.note.trim()
        );
        let chip = if lang == UiLanguage::Ja {
            context_chips::preview_note(&location, &note)
        } else {
            format!("{}: {location}\n{note}", ui_label(lang, "プレビュー注釈"))
        };
        self.show_conversation();
        self.reset_file_document_input();
        let draft = &mut self.composer.draft;
        if !draft.is_empty() {
            draft.push_str("\n\n");
        }
        draft.push_str(&chip);
        self.reset_composer_input();
        Ok(())
    }

    pub(super) fn file_line_revision_button(
        index: usize,
        preview: &Rc<FilePreview>,
        view: &gpui::Entity<Self>,
        lang: UiLanguage,
        theme: Theme,
    ) -> Stateful<Div> {
        let preview = preview.clone();
        let view = view.clone();
        ui::icon_button(
            ("file-revision-line", index),
            ui::Icon::MessageSquare,
            ui_label(lang, ASK),
            ButtonVariant::Ghost,
            false,
            true,
            theme,
        )
        .h(theme::text_units(19.))
        .w(theme::text_units(19.))
        .flex_shrink_0()
        .debug_selector(move || format!("file-revision-line-{}", index + 1))
        .on_click(move |_, window, cx| {
            view.update(cx, |root, cx| {
                if !root.active_file_preview().is_some_and(|current| Rc::ptr_eq(current, &preview)) {
                    return;
                }
                let line = &preview.text[preview.lines.index.ranges[index].clone()];
                root.request_file_revision(Position::Line(index + 1), line);
                root.ensure_focus_for_window(window, cx).focus(window);
                cx.notify();
            })
        })
    }

    pub(super) fn render_document_toolbar(
        &self,
        preview: &FilePreview,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let state = self.active_document_state().unwrap();
        let lang = self.fill.prefs.language;
        let tr = move |text| ui_label(lang, text);
        let toolbar = div().flex().flex_wrap().items_center().gap_1();
        if let Some(edit) = &state.edit {
            return toolbar
                .child(button(
                    "file-save",
                    tr("保存"),
                    file_edit_changed(edit),
                    false,
                    theme,
                    cx,
                    Self::save_file_edit,
                ))
                .child(button("file-cancel-edit", tr("キャンセル"), true, false, theme, cx, |root| {
                    root.request_discard(Discard::Edit);
                    Ok(())
                }))
                .when(state.save_error == Some(file_view::SaveError::Conflict), |bar| {
                    bar.child(button("file-reload", tr("読み直す"), true, false, theme, cx, |root| {
                        root.request_discard(Discard::Reload);
                        Ok(())
                    }))
                });
        }
        toolbar
            .when(preview.document.has_source(), |toolbar| {
                toolbar.child(button(
                    "file-toggle-source",
                    tr(if state.source { "プレビュー" } else { "ソース" }),
                    true,
                    state.source,
                    theme,
                    cx,
                    Self::toggle_file_source,
                ))
            })
            .when(preview.editable, |toolbar| {
                toolbar.child(button("file-edit", tr("編集"), true, false, theme, cx, Self::start_file_edit))
            })
            .when(matches!(preview.document, Document::Html(_) | Document::Pdf(_)), |toolbar| {
                let html = preview.file.kind == Kind::Html;
                toolbar.child(button(
                    "file-open-external",
                    tr("外部で開く"),
                    true,
                    false,
                    theme,
                    cx,
                    move |root| {
                        let file = root.file_view().ok_or("ファイルがありません")?;
                        if html {
                            file_view::open_html_in_browser(&file.path)
                        } else {
                            file_view::open_external(&file.path).map(|_| ())
                        }
                    },
                ))
            })
    }

    pub(super) fn render_document_override(
        &self,
        preview: &FilePreview,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = self.active_document_state()?;
        let lang = self.fill.prefs.language;
        let tr = move |text| ui_label(lang, text);
        if let Some(edit) = &state.edit {
            return Some(
                ui::input_shell("file-editor-shell", self.focus == Focus::FileDocument, false, theme)
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .m_2()
                    .font_family(theme::font_mono())
                    .child(
                        input_field(&self.text_input, InputField::FileEditor, &edit.text, tr("ファイルを編集"), cx)
                            .debug_selector(|| "file-editor".into()),
                    )
                    .into_any_element(),
            );
        }
        if state.source {
            return None;
        }
        let content = match &preview.document {
            Document::Plain => return None,
            Document::Archive(archive) => self.render_archive(archive, state, theme, cx).into_any_element(),
            Document::Pdf(pages) => self.render_pdf(pages, state, theme, cx).into_any_element(),
            body => self.render_document_body(body, &preview.file, true, theme, cx).into_any_element(),
        };
        Some(content)
    }

    pub(super) fn render_document_feedback(
        &self,
        preview: &FilePreview,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let state = self.active_document_state().unwrap();
        let lang = self.fill.prefs.language;
        let tr = move |text| ui_label(lang, text);
        let mut notices = div().flex().flex_col();
        if let Some(error) = state.save_error {
            notices = notices.child(
                div().p_2().child(ui::error_banner_shell(theme).child(format_error(lang, error.message()))),
            );
        } else if state.saved {
            notices =
                notices.child(div().px_3().py_1().text_color(rgb(theme.fg[1])).child(tr("保存しました")));
        }
        if let Some(action) = state.confirmation {
            notices = notices.child(
                ui::modal_surface(theme).gap_2().m_2().child(tr("変更を破棄しますか？")).child(
                    div()
                        .flex()
                        .gap_2()
                        .child(button(
                            "file-keep-edit",
                            tr("編集に戻る"),
                            true,
                            false,
                            theme,
                            cx,
                            |root| {
                                root.active_document_state_mut().unwrap().confirmation = None;
                                root.focus = Focus::FileDocument;
                                Ok(())
                            },
                        ))
                        .child(
                            ui::compact_button(
                                "file-discard-edit",
                                tr("破棄する"),
                                ButtonVariant::Danger,
                                false,
                                true,
                                theme,
                            )
                            .debug_selector(|| "file-discard-edit".into())
                            .on_click(cx.listener(move |root, _, window, cx| {
                                root.last_error = None;
                                root.discard_file_edit(action);
                                root.ensure_focus_for_window(window, cx).focus(window);
                                cx.notify();
                            })),
                        ),
                ),
            );
        }
        if let Some(revision) = &state.revision {
            let label = revision.position.label(&preview.file.path.display().to_string(), lang);
            notices = notices.child(
                ui::modal_surface(theme)
                    .gap_2()
                    .m_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(tr(ASK)))
                    .child(div().text_color(rgb(theme.fg[1])).child(theme::single_line(label)))
                    .child(
                        ui::input_shell(
                            "file-revision-shell",
                            self.focus == Focus::FileDocument,
                            false,
                            theme,
                        )
                        .child(
                            input_field(
                                &self.text_input,
                                InputField::FileRevision,
                                &revision.note,
                                tr("修正メモ"),
                                cx,
                            )
                            .debug_selector(|| "file-revision-input".into()),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(button(
                                "file-revision-insert",
                                tr("入力欄へ入れる"),
                                !revision.note.trim().is_empty(),
                                false,
                                theme,
                                cx,
                                Self::insert_file_revision,
                            ))
                            .child(button(
                                "file-revision-cancel",
                                tr("キャンセル"),
                                true,
                                false,
                                theme,
                                cx,
                                |root| {
                                    root.active_document_state_mut().unwrap().revision = None;
                                    root.reset_file_document_input();
                                    root.focus_composer();
                                    Ok(())
                                },
                            )),
                    ),
            );
        }
        notices
    }

    fn render_document_body(
        &self,
        body: &Document,
        file: &TextFile,
        can_request: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let lang = self.fill.prefs.language;
        let tr = move |text| ui_label(lang, text);
        let state = self.active_document_state().unwrap();
        let path: Arc<Path> = if can_request {
            file.path.as_path().into()
        } else {
            self.file_view().unwrap().path.join(&file.path).into()
        };
        let surface = div()
            .id("document-body")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_scroll()
            .track_scroll(&state.scroll)
            .p_3();
        match body {
            Document::Table(Ok(table)) if table.header.line != 0 => {
                let view = cx.entity();
                let can_request = can_request && self.can_request_file_revision();
                let source = can_request.then(|| self.active_file_preview().unwrap().text.clone());
                let columns = table
                    .rows
                    .iter()
                    .map(|row| row.cells.len())
                    .max()
                    .unwrap_or(0)
                    .max(table.header.cells.len());
                let header = table.clone();
                let mut plain = String::new();
                let spans: Vec<Vec<_>> = std::iter::once(&table.header).chain(&table.rows).map(|row| {
                    row.cells.iter().enumerate().map(|(column, cell)| {
                        let display = cell.replace(['\r', '\n'], " ");
                        let separator = if column + 1 == row.cells.len() { "\n" } else { "\t" };
                        let range = display_span(&mut plain, &display, separator);
                        (display, range)
                    }).collect()
                }).collect();
                let selection = SelectableText::new(TextRegion::File(path), plain.into(), None, cx);
                let cell_selection = selection.clone();
                let row = move |row: &file_view::TableRow, spans: &[(String, Range<usize>)], is_header| {
                    let line = row.line;
                    let number = div()
                        .id(("file-table-line", line))
                        .w(theme::text_units(48.))
                        .flex_shrink_0()
                        .text_right()
                        .px_2()
                        .text_color(rgb(theme.fg[1]))
                        .child(line.to_string())
                        .debug_selector(move || format!("file-table-line-{line}"))
                        .when_some(source.clone(), |number, source| {
                            let view = view.clone();
                            let range = row.source_range.clone();
                            number.cursor_pointer().tooltip(theme::tooltip(tr(ASK))).on_click(move |_, window, cx| {
                                view.update(cx, |root, cx| {
                                    root.request_file_revision(Position::Line(line), &source[range.clone()]);
                                    root.ensure_focus_for_window(window, cx).focus(window);
                                    cx.notify();
                                })
                            })
                        });
                    div()
                        .flex()
                        .items_center()
                        .min_h(theme::CONTROL_SM_H)
                        .when(is_header, |row| row.bg(rgb(theme.card)))
                        .child(number)
                        .children((0..columns).map(|column| {
                            let value = row.cells.get(column).cloned().unwrap_or_default();
                            let clickable = can_request && column < row.cells.len();
                            let tooltip = if clickable && !value.is_empty() {
                                format!("{}\n{value}", tr(ASK))
                            } else if clickable {
                                tr(ASK).to_owned()
                            } else {
                                value.clone()
                            };
                            let control = div()
                                .id(("file-table-cell", column))
                                .w(theme::text_units(152.))
                                .flex_shrink_0()
                                .px_2()
                                .py_1()
                                .border_b_1()
                                .border_color(rgb(theme.line))
                                .when(is_header, |cell| cell.font_weight(FontWeight::SEMIBOLD))
                                .children(spans.get(column).map(|(display, range)| {
                                    let span = cell_selection.span(range.clone());
                                    theme::single_line_with_paint(display.clone().into(), move |bounds, line, visible, window, cx| {
                                        span.paint_single_line(bounds, line, visible, window, cx);
                                    })
                                }))
                                .debug_selector(move || format!("file-table-cell-{line}-{}", column + 1))
                                .tooltip(theme::tooltip(tooltip));
                            if clickable {
                                let view = view.clone();
                                let heading = header
                                    .header
                                    .cells
                                    .get(column)
                                    .filter(|s| !s.is_empty() && !is_header)
                                    .map(|text| format!(" ({})", excerpt(text)))
                                    .unwrap_or_default();
                                control.cursor_pointer().on_click(move |_, window, cx| {
                                    view.update(cx, |root, cx| {
                                        if root.has_readonly_selection() {
                                            return;
                                        }
                                        root.request_file_revision(
                                            Position::Cell {
                                                line,
                                                column: column + 1,
                                                heading: heading.clone(),
                                            },
                                            &value,
                                        );
                                        root.ensure_focus_for_window(window, cx).focus(window);
                                        cx.notify();
                                    })
                                })
                            } else {
                                control
                            }
                        }))
                };
                // Keep row heights and column widths fixed so scrolling can render only visible rows.
                let table = table.clone();
                let truncated = table.truncated;
                let rows = uniform_list("file-table-rows", table.rows.len() + 1, move |range, _, _| {
                    range
                        .map(|index| {
                            let data = if index == 0 { &table.header } else { &table.rows[index - 1] };
                            row(data, &spans[index], index == 0).id(("file-table-row", index))
                        })
                        .collect()
                })
                .track_scroll(state.table_scroll.clone())
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .flex_1()
                .min_h_0()
                .w_full();
                let bar = state.table_scroll.0.borrow().base_handle.clone();
                let width = theme::text_units(48. + 152. * columns as f32);
                let body = div()
                    .id("file-table")
                    .debug_selector(|| "file-table".into())
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .p_3()
                    .when(truncated, |body| body.child(tr("表の一部を表示しています")))
                    .child(rows)
                    .child(ui::HorizontalScrollbarRow::new("file-table-bar", bar, div().w(width), theme));
                selection.with_context_menu(selection.wrap(body, cx), None)
            }
            Document::Table(Err(error)) => surface.child(tr(error)),
            Document::Table(Ok(_)) => surface.child(tr("表は空です")),
            Document::Html(blocks) => {
                let mut plain = String::new();
                let spans: Vec<Vec<_>> = blocks.iter().map(|block| {
                    if block.kind == HtmlBlockKind::TableRow {
                        block.cells.iter().enumerate().map(|(column, cell)| {
                            let separator = if column + 1 == block.cells.len() { "\n" } else { "\t" };
                            display_span(&mut plain, &cell.text, separator)
                        }).collect()
                    } else {
                        let start = plain.len();
                        if block.kind == HtmlBlockKind::Item {
                            plain.push_str("• ");
                        }
                        let range = display_span(&mut plain, &block.text, "\n");
                        vec![start..range.end]
                    }
                }).collect();
                let plain: Arc<str> = plain.into();
                let selection = SelectableText::new(TextRegion::File(path), plain.clone(), None, cx);
                let render = |(block, ranges): (&HtmlBlock, &Vec<Range<usize>>)| {
                    if block.kind == HtmlBlockKind::TableRow {
                        return div()
                            .flex()
                            .items_start()
                            .border_b_1()
                            .border_color(rgb(theme.line))
                            .children(block.cells.iter().zip(ranges).map(|(cell, range)| {
                                div()
                                    .w(theme::text_units(152.))
                                    .flex_shrink_0()
                                    .px_2()
                                    .py_1()
                                    .when(cell.header, |cell| cell.font_weight(FontWeight::SEMIBOLD))
                                    .child(crate::transcript::prose::Prose::new(&cell.text, Vec::new())
                                        .selectable(selection.span(range.clone())))
                            }));
                    }
                    if block.kind == HtmlBlockKind::Preformatted {
                        return selection.span(ranges[0].clone()).atom(div()
                            .font_family(theme::font_mono())
                            .whitespace_nowrap()
                            .child(block.text.clone()));
                    }
                    let range = ranges[0].clone();
                    div()
                        .min_w_0()
                        .when(matches!(block.kind, HtmlBlockKind::Heading(_)), |block| {
                            block.font_weight(FontWeight::SEMIBOLD)
                        })
                        .when(block.kind == HtmlBlockKind::Heading(1), |block| {
                            block.text_size(theme::TEXT_XL)
                        })
                        .when(block.kind == HtmlBlockKind::Heading(2), |block| {
                            block.text_size(theme::TEXT_LG)
                        })
                        .child(crate::transcript::prose::Prose::new(&plain[range.clone()], Vec::new())
                            .selectable(selection.span(range)))
                };
                let mut body = div().flex().flex_col().gap_2();
                let mut index = 0;
                // Consecutive table rows form one table and move together.
                for run in blocks.chunk_by(|a, b| a.kind == HtmlBlockKind::TableRow && b.kind == HtmlBlockKind::TableRow) {
                    let rows = run.iter().zip(&spans[index..]).map(render);
                    body = if matches!(run[0].kind, HtmlBlockKind::TableRow | HtmlBlockKind::Preformatted) {
                        body.child(ui::HorizontalScroll::new(("file-html-scroll", index), theme)
                            .content(div().flex().flex_col().gap_2().children(rows)))
                    } else {
                        body.children(rows)
                    };
                    index += run.len();
                }
                let surface = selection.wrap(surface.debug_selector(|| "file-html".into()).child(body), cx);
                selection.with_context_menu(surface, None)
            }
            Document::Markdown(document) => {
                let view = MarkdownView::for_document(theme, cx);
                let selection = SelectableText::new(
                    TextRegion::File(path),
                    document.plain.clone(),
                    Some(Arc::from(file.text.as_str())),
                    cx,
                );
                surface.debug_selector(|| "file-markdown".into()).child(
                    selection
                        .with_context_menu(view.render(document, (u32::MAX, 1), false, &selection, cx), None),
                )
            }
            _ => surface.child(crate::transcript::prose::Prose::new(&file.text, Vec::new())),
        }
    }

    fn render_pdf(&self, pages: &[Page], state: &DocumentState, theme: Theme, cx: &mut Context<Self>) -> Div {
        let lang = self.fill.prefs.language;
        let tr = move |text| ui_label(lang, text);
        let Some(page) = pages.get(state.page) else {
            return div().p_3().child(tr("この PDF は外部ビューアで開けます"));
        };
        let number = state.page + 1;
        let text = match page {
            Page::Text(text) => excerpt(text),
            _ => String::new(),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_2()
            .p_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(button("file-pdf-prev", tr("前ページ"), number > 1, false, theme, cx, |root| {
                        root.move_pdf_page(-1)
                    }))
                    .child(format!("{number} / {}", pages.len()))
                    .child(button(
                        "file-pdf-next",
                        tr("次ページ"),
                        number < pages.len(),
                        false,
                        theme,
                        cx,
                        |root| root.move_pdf_page(1),
                    ))
                    .when(self.can_request_file_revision(), |bar| {
                        bar.child(button("file-pdf-revision", tr(ASK), true, false, theme, cx, move |root| {
                            root.request_file_revision(Position::Page(number), &text);
                            Ok(())
                        }))
                    }),
            )
            .child(
                div()
                    .id("file-pdf-page")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .track_scroll(&state.scroll)
                    .child(match page {
                        Page::Text(text) => ui::HorizontalScroll::new(("file-pdf-text", state.page), theme)
                            .content(div()
                                .font_family(theme::font_mono())
                                .whitespace_nowrap()
                                .child(text.clone()))
                            .into_any_element(),
                        Page::Image(image) => img(image.clone())
                            .size_full()
                            .object_fit(gpui::ObjectFit::Contain)
                            .into_any_element(),
                    }),
            )
    }

    fn render_archive(
        &self,
        archive: &file_view::Archive,
        state: &DocumentState,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let lang = self.fill.prefs.language;
        let tr = move |text| ui_label(lang, text);
        if let Some((index, body)) = &state.entry {
            let name = archive.entries()[*index].name.clone();
            let text = match body {
                Ok(EntryBody::Text(file, _)) => excerpt(&file.text),
                _ => String::new(),
            };
            let inner = match body {
                Ok(EntryBody::Text(file, document)) => {
                    self.render_document_body(document, file, false, theme, cx).into_any_element()
                }
                Ok(EntryBody::Image(image)) => img(image.clone())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .object_fit(gpui::ObjectFit::Contain)
                    .into_any_element(),
                Err(error) => div().p_3().child(tr(error)).into_any_element(),
            };
            return div()
                .debug_selector(|| "file-archive-entry".into())
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .px_3()
                        .py_1()
                        .child(button("file-archive-back", tr("戻る"), true, false, theme, cx, |root| {
                            let state = root.active_document_state_mut().unwrap();
                            state.entry = None;
                            state.revision = None;
                            state.scroll.set_offset(Default::default());
                            root.reset_file_document_input();
                            root.focus_composer();
                            Ok(())
                        }))
                        .child(theme::single_line(name.clone()))
                        .when(self.can_request_file_revision(), |bar| {
                            bar.child(button(
                                "file-archive-revision",
                                tr(ASK),
                                true,
                                false,
                                theme,
                                cx,
                                move |root| {
                                    root.request_file_revision(Position::Entry(name.clone()), &text);
                                    Ok(())
                                },
                            ))
                        }),
                )
                .child(inner);
        }

        let view = cx.entity();
        div()
            .child(
                div()
                    .id("file-archive-list")
                    .debug_selector(|| "file-archive-list".into())
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&state.scroll)
                    .p_3()
                    .gap_1()
                    .when(archive.entries().is_empty(), |list| list.child(tr("ZIP は空です")))
                    .children(archive.entries().iter().enumerate().map(|(index, entry)| {
                        let method = match entry.method {
                            0 => "Store".to_owned(),
                            8 => "Deflate".to_owned(),
                            other => other.to_string(),
                        };
                        let view = view.clone();
                        ui::button_shell(
                            ("file-archive-row", index),
                            ButtonVariant::Ghost,
                            false,
                            !entry.directory,
                            theme,
                        )
                        .debug_selector(move || format!("file-archive-row-{index}"))
                        .w_full()
                        .min_w_0()
                        .flex_shrink_0()
                        .justify_start()
                        .child(ui::icon(
                            if entry.directory { ui::Icon::Folder } else { ui::Icon::File },
                            theme::SP_3,
                            theme.fg[1],
                        ))
                        .child(div().flex_1().min_w_0().child(theme::single_line(entry.name.clone())))
                        .when(!entry.directory, |row| {
                            row.child(format!("{} B · {method}", entry.size)).on_click(
                                move |_, window, cx| {
                                    view.update(cx, |root, cx| {
                                        root.last_error = root.select_archive_entry(index).err();
                                        root.ensure_focus_for_window(window, cx).focus(window);
                                        cx.notify();
                                    })
                                },
                            )
                        })
                    })),
            )
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
    }
}

fn archive_image(bytes: Vec<u8>) -> Option<Arc<RenderImage>> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let mut pixels = decoded.thumbnail(1600, 1600).into_rgba8();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
}
