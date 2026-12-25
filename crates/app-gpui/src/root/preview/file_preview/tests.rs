use super::*;

fn click_preview(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

fn open_document<'a>(
    cx: &'a mut gpui::TestAppContext, dir: &Path, path: &Path,
) -> (gpui::Entity<RootView>, &'a mut gpui::VisualTestContext) {
    open_document_at(cx, dir, path, None, None)
}

fn open_document_at<'a>(
    cx: &'a mut gpui::TestAppContext,
    dir: &Path,
    path: &Path,
    line: Option<usize>,
    draft_home: Option<&Path>,
) -> (gpui::Entity<RootView>, &'a mut gpui::VisualTestContext) {
    let (view, cx) = cx.add_window_view(|window, cx| {
        let mut root = RootView::new();
        if let Some(home) = draft_home {
            root.start_file_draft_store(home, cx);
            super::super::observe_main_window_close(window, cx);
        }
        root.open_folder_path(dir).unwrap();
        root.load_file_view_at(path, line).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    view.update(cx, |root, cx| root.sync_file_preview(cx));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    (view, cx)
}

#[gpui::test]
fn file_preview_formatted_documents_select_and_copy(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    for (name, source, selector, expected) in [
        ("report.csv", "Name,Value\nMay,123\n", "file-table-cell-2-2", "Name\tValue\nMay\t123\n"),
        ("report.tsv", "Name\tValue\nMay\t123\n", "file-table-cell-2-2", "Name\tValue\nMay\t123\n"),
        ("report.html", "<head><title>Hidden</title><h1>Report</h1><p>May 123</p>", "file-html", "Report\nMay 123\n"),
    ] {
        let path = folder.path().join(name);
        std::fs::write(&path, source).unwrap();
        let (_, visual) = open_document(cx, folder.path(), &path);
        let bounds = visual.debug_bounds(selector).unwrap();
        let point = bounds.center();
        let open_menu = |visual: &mut gpui::VisualTestContext| {
            let modifiers = gpui::Modifiers::default();
            visual.simulate_mouse_move(point, None, modifiers);
            visual.simulate_mouse_down(point, MouseButton::Right, modifiers);
            visual.simulate_mouse_up(point, MouseButton::Right, modifiers);
            visual.update(crate::ui_diagnostics::draw_for_bounds);
        };
        open_menu(visual);
        click_preview(visual, "text-menu-select-all");
        open_menu(visual);
        click_preview(visual, "text-menu-copy");
        visual.update(|_, cx| {
            assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(expected), "{name}");
        });
        if selector == "file-table-cell-2-2" {
            let modifiers = gpui::Modifiers::default();
            let start = gpui::point(bounds.left() + px(1.), point.y);
            visual.simulate_mouse_move(start, None, modifiers);
            visual.simulate_mouse_down(start, MouseButton::Left, modifiers);
            visual.simulate_mouse_move(point, MouseButton::Left, modifiers);
            visual.simulate_mouse_up(point, MouseButton::Left, modifiers);
            visual.update(crate::ui_diagnostics::draw_for_bounds);
            open_menu(visual);
            click_preview(visual, "text-menu-copy");
            visual.update(|_, cx| {
                assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("123"), "{name}");
            });
        }
    }
}

#[gpui::test]
fn wide_file_previews_scroll_sideways(cx: &mut gpui::TestAppContext) {
    use crate::ui::scroll_tests::{assert_bar_row_drags, assert_scrolls_sideways};
    let folder = tempfile::tempdir().unwrap();
    let wide = "wide_value ".repeat(60);
    for (name, source, ids) in [
        ("code.rs", format!("fn main() {{}}\n// {wide}\n"), &[][..]),
        ("table.csv", format!("{}\n{}\n", vec!["列"; 30].join(","), vec!["値"; 30].join(",")), &[]),
        ("page.html", format!("<h1>表</h1><table><tr>{0}</tr><tr>{0}</tr></table><pre>{wide}</pre>", "<td>値</td>".repeat(20)),
            &["file-html-scroll-1", "file-html-scroll-3"]),
    ] {
        let path = folder.path().join(name);
        std::fs::write(&path, source).unwrap();
        let (_, cx) = open_document_at(cx, folder.path(), &path, (name == "code.rs").then_some(2), None);
        for id in ids {
            assert_scrolls_sideways(cx, id, 0);
        }
        match name {
            "code.rs" => assert_bar_row_drags(cx, "file-code", "file-preview-target", "file-preview-target"),
            "table.csv" => assert_bar_row_drags(cx, "file-table-bar", "file-table-line-1", "file-table-cell-1-30"),
            _ => {}
        }
    }
}

#[gpui::test]
fn fenced_lines_in_a_prose_preview_scroll_together(cx: &mut gpui::TestAppContext) {
    use crate::ui::scroll_tests::{assert_scrolls_sideways, draw};
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("notes.md");
    std::fs::write(&path, format!("説明\n```sh\nshort\n{}\n```\n続き\n", "long-argument ".repeat(60))).unwrap();
    let (_, cx) = open_document(cx, folder.path(), &path);
    if cx.debug_bounds("file-markdown").is_some() {
        click_preview(cx, "file-toggle-source");
    }
    draw(cx);
    assert_scrolls_sideways(cx, "file-preview-code-0", 0);
}

#[gpui::test]
fn file_preview_csv_table_and_position_request(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("report.csv");
    std::fs::write(&path, "Month,Revenue\nMay,123\nJune,456\n").unwrap();
    let (view, cx) = open_document(cx, folder.path(), &path);
    assert!(cx.debug_bounds("file-table").is_some());
    assert!(cx.debug_bounds("file-table-cell-1-2").is_some());
    click_preview(cx, "file-toggle-source");
    assert!(cx.debug_bounds("file-preview-text").is_some());
    click_preview(cx, "file-toggle-source");
    view.update(cx, |root, _| {
        root.composer.draft = "Existing draft".into();
        root.fill.prefs.language = hisyocode_core::ui_prefs::UiLanguage::Ja;
    });
    click_preview(cx, "file-table-cell-3-2");
    cx.simulate_input("Update the forecast");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-revision-insert");
    view.update(cx, |root, _| {
        assert!(root.file_view().is_none());
        assert_eq!(root.focus, super::super::Focus::Composer);
        let draft = &root.composer.draft;
        assert!(draft.starts_with("Existing draft\n\n"));
        assert!(draft.contains("report.csv 3行目・2列目 (Revenue)"), "{draft}");
        assert!(draft.contains("> 456"));
        assert!(draft.contains("Update the forecast"));
    });
}

#[gpui::test]
fn file_preview_table_line_requests_the_whole_source_record(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("forecast.csv");
    std::fs::write(&path, "Month,Revenue\r\nMay,\"first\r\nsecond\"\r\nJune,456\r\n").unwrap();
    let (view, cx) = open_document(cx, folder.path(), &path);
    click_preview(cx, "file-table-line-2");
    cx.simulate_input("Review the row");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-revision-insert");
    view.read_with(cx, |root, _| {
        let draft = &root.composer.draft;
        assert!(draft.contains("forecast.csv:2"), "{draft}");
        assert!(draft.contains("> May,\"first\n> second\""), "{draft}");
        assert!(!draft.contains("June"), "{draft}");
        assert!(draft.contains("Review the row"));
    });
}

#[gpui::test]
fn file_preview_arrow_keys_keep_composer_history_out_of_document_fields(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("note.txt");
    std::fs::write(&path, "first\nlast").unwrap();
    let (view, cx) = open_document(cx, folder.path(), &path);
    let check_arrows = |cx: &mut gpui::VisualTestContext, field, text| {
        view.update(cx, |root, _| {
            root.composer.set_draft("a sent prompt longer than either document field");
            root.composer.take_sent().unwrap();
            root.composer.set_draft("unsent composer");
        });
        cx.simulate_keystrokes("ctrl-home up");
        view.update(cx, |root, _| {
            assert_eq!(root.composer.draft, "unsent composer");
            assert_eq!(root.file_document_text(field), text);
            assert!(root.composer.recall_previous());
        });
        cx.simulate_keystrokes("ctrl-end down");
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "a sent prompt longer than either document field");
            assert_eq!(root.file_document_text(field), text);
        });
    };
    click_preview(cx, "file-edit");
    check_arrows(cx, super::super::InputField::FileEditor, "first\nlast");
    click_preview(cx, "file-cancel-edit");
    click_preview(cx, "file-revision-line-1");
    cx.simulate_input("top");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("bottom");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    check_arrows(cx, super::super::InputField::FileRevision, "top\nbottom");
}

#[gpui::test]
fn file_preview_crlf_editor_saves_csv_without_splitting_rows(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("report.csv");
    std::fs::write(&path, "Name,Notes\r\nMay,old\r\n").unwrap();
    let (view, cx) = open_document(cx, folder.path(), &path);
    click_preview(cx, "file-edit");
    view.read_with(cx, |root, _| {
        assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "Name,Notes\nMay,old\n");
    });
    cx.simulate_keystrokes("ctrl-home down home ctrl-shift-end");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("May,\"first\"\r\nJune,last\r\n".into()));
    cx.simulate_keystrokes("ctrl-v ctrl-home down end left enter");
    cx.simulate_input("second!");
    cx.simulate_keystrokes("backspace ctrl-s");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let saved = std::fs::read_to_string(&path).unwrap();
    assert_eq!(saved, "Name,Notes\r\nMay,\"first\r\nsecond\"\r\nJune,last\r\n");
    let table = file_view::Table::parse(&path, &saved).unwrap();
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.rows[0].cells, ["May", "first\r\nsecond"]);
    assert_eq!(table.rows[1].line, 4);
    assert!(cx.debug_bounds("file-table-cell-4-2").is_some());
}

#[gpui::test]
fn file_preview_saves_mixed_line_endings(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("mixed.txt");
    std::fs::write(&path, b"a\r\nb\n").unwrap();
    let (_, cx) = open_document(cx, folder.path(), &path);
    click_preview(cx, "file-edit");
    cx.simulate_keystrokes("ctrl-home shift-end");
    cx.simulate_input("A");
    cx.simulate_keystrokes("ctrl-s");
    assert_eq!(std::fs::read(&path).unwrap(), b"A\r\nb\n");

    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-edit");
    cx.simulate_keystrokes("ctrl-home end delete ctrl-s");
    assert_eq!(std::fs::read(&path).unwrap(), b"Ab\n");
}

#[gpui::test]
fn file_preview_restores_only_the_current_threads_draft_and_keeps_palette_focus(cx: &mut gpui::TestAppContext) {
    use super::super::{tests::session, Focus, InputField};
    use hisyocode_core::session::TurnStatus;

    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("note.txt");
    std::fs::write(&path, "base").unwrap();
    let (view, cx) = cx.add_window_view(|_, cx| {
        let mut root = RootView::with_sessions(vec![
            session("file-draft-a", "A", TurnStatus::Completed),
            session("file-draft-b", "B", TurnStatus::Completed),
        ]);
        root.start_file_draft_store(folder.path(), cx);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    let open = |cx: &mut gpui::VisualTestContext, index| {
        view.update(cx, |root, cx| {
            root.select_key(&ThreadKey::of(&root.list.sessions[index]));
            root.load_file_view(&path).unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };
    for (index, draft) in [(0, "draft A"), (1, "draft B")] {
        open(cx, index);
        click_preview(cx, "file-edit");
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input(draft);
    }
    open(cx, 0);
    click_preview(cx, "file-cancel-edit");
    click_preview(cx, "file-discard-edit");
    view.update(cx, |root, cx| {
        assert!(root.file_drafts.load(&root.file_tab_scope(), root.file_view().unwrap().path.as_path()).is_none());
        let key = ThreadKey::of(&root.list.sessions[1]);
        root.file_tabs.remove(&FileTabScope::Thread(key.clone()));
        root.select_key(&key);
        root.palette.begin(false);
        root.palette.argument = Some(("file.open", "ファイルを開く"));
        root.palette.edit_query(path.display().to_string());
        root.focus = Focus::Palette;
        root.open_file_from_palette().unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    view.read_with(cx, |root, _| {
        assert!(!root.palette.open);
        assert_eq!(root.focus, Focus::FileDocument);
        assert_eq!(root.file_document_text(InputField::FileEditor), "draft B");
    });
    cx.simulate_input("!");
    view.read_with(cx, |root, _| assert!(root.file_document_text(InputField::FileEditor).contains('!')));
}

#[gpui::test]
fn file_preview_restores_drafts_after_close_and_quit_and_clears_them(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("note.txt");
    std::fs::write(&path, "base\r\n").unwrap();
    let path = hisyocode_core::git::checkpoint::strip_verbatim(path.canonicalize().unwrap());
    let home = folder.path();
    {
        let (view, visual) = open_document_at(cx, home, &path, None, Some(home));
        click_preview(visual, "file-edit");
        visual.simulate_keystrokes("ctrl-a");
        visual.simulate_input("close draft");
        let key = view.read_with(visual, |root, _| root.file_tab_scope().draft_key());
        assert!(file_view::FileDraft::load(home, &key, &path).unwrap().is_none());
        assert!(visual.simulate_close());
        visual.update(|window, _| window.remove_window());
    }
    {
        let (view, visual) = open_document_at(cx, home, &path, None, Some(home));
        assert!(visual.debug_bounds("file-editor").is_some());
        view.read_with(visual, |root, _| {
            assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "close draft");
        });
        click_preview(visual, "file-save");
        assert_eq!(std::fs::read(&path).unwrap(), b"close draft");
        let key = view.read_with(visual, |root, _| root.file_tab_scope().draft_key());
        assert!(file_view::FileDraft::load(home, &key, &path).unwrap().is_none());
        click_preview(visual, "file-edit");
        visual.simulate_keystrokes("ctrl-a");
        visual.simulate_input("quit draft");
    }
    cx.update(|app| app.shutdown());
    // Restore against the original base even when the disk copy changed while closed.
    std::fs::write(&path, "external").unwrap();
    {
        let (view, visual) = open_document_at(cx, home, &path, None, Some(home));
        assert!(visual.debug_bounds("file-editor").is_some());
        view.read_with(visual, |root, _| {
            assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "quit draft");
        });
        click_preview(visual, "file-save");
        assert!(visual.debug_bounds("file-reload").is_some());
        assert_eq!(std::fs::read(&path).unwrap(), b"external");
        click_preview(visual, "file-cancel-edit");
        click_preview(visual, "file-discard-edit");
        let key = view.read_with(visual, |root, _| root.file_tab_scope().draft_key());
        assert!(file_view::FileDraft::load(home, &key, &path).unwrap().is_none());
    }
    let (_, visual) = open_document_at(cx, home, &path, None, Some(home));
    assert!(visual.debug_bounds("file-editor").is_none());
    assert!(visual.debug_bounds("file-edit").is_some());
}

#[gpui::test]
fn file_preview_zip_list_entry_and_return(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("archive.zip");
    // Deflated folder/data.csv with one header and one data row.
    let zip = b"\
            \x50\x4b\x03\x04\x14\x00\x00\x00\x08\x00\x00\x00\x21\x00\xe6\x69\
            \x9e\x81\x18\x00\x00\x00\x16\x00\x00\x00\x0f\x00\x00\x00\x66\x6f\
            \x6c\x64\x65\x72\x2f\x64\x61\x74\x61\x2e\x63\x73\x76\xf3\x4b\xcc\
            \x4d\xd5\x09\x4b\xcc\x29\x4d\xe5\x8a\xca\x2c\x50\x28\xca\x2f\xd7\
            \x31\x31\xe2\x02\x00\x50\x4b\x01\x02\x14\x03\x14\x00\x00\x00\x08\
            \x00\x00\x00\x21\x00\xe6\x69\x9e\x81\x18\x00\x00\x00\x16\x00\x00\
            \x00\x0f\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x80\x01\x00\
            \x00\x00\x00\x66\x6f\x6c\x64\x65\x72\x2f\x64\x61\x74\x61\x2e\x63\
            \x73\x76\x50\x4b\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00\x3d\x00\
            \x00\x00\x45\x00\x00\x00\x00\x00\
        ";
    std::fs::write(&path, zip).unwrap();
    let (view, cx) = open_document_at(cx, folder.path(), &path, Some(4), None);
    assert!(cx.debug_bounds("file-archive-list").is_some());
    click_preview(cx, "file-archive-row-0");
    assert!(cx.debug_bounds("file-archive-entry").is_some());
    assert!(cx.debug_bounds("file-table-cell-2-2").is_some());
    assert!(cx.debug_bounds("file-edit").is_none());
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    click_preview(cx, "file-archive-back");
    assert!(cx.debug_bounds("file-archive-list").is_some());
    click_preview(cx, "file-archive-row-0");
    click_preview(cx, "file-archive-revision");
    cx.simulate_input("Update the archive data");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-revision-insert");
    view.update(cx, |root, _| {
        assert!(root.composer.draft.contains("archive.zip / folder/data.csv"));
        assert!(root.composer.draft.contains("> Zip row,42"));
    });
}

#[gpui::test]
fn file_preview_edit_save_refresh_and_protect_external_changes(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("note.txt");
    std::fs::write(&path, "first\nsecond").unwrap();
    let (view, cx) = open_document(cx, folder.path(), &path);
    std::fs::write(&path, "fresh\nsecond").unwrap();
    click_preview(cx, "file-edit");
    assert!(cx.debug_bounds("file-editor").is_some());
    view.read_with(cx, |root, _| {
        assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "fresh\nsecond");
        assert_eq!(root.file_view().unwrap().source_text(), "fresh\nsecond");
    });
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("changed");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("saved line");
    cx.simulate_keystrokes("ctrl-s");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed\nsaved line");
    assert!(cx.debug_bounds("file-preview-text").is_some());
    view.update(cx, |root, _| assert_eq!(root.file_view().unwrap().text, "changed\nsaved line"));

    click_preview(cx, "file-edit");
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("unsaved draft");
    std::fs::write(&path, "external write").unwrap();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-save");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "external write");
    view.update(cx, |root, _| {
        assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "unsaved draft");
        assert_eq!(root.file_view().unwrap().text, "changed\nsaved line");
    });
    click_preview(cx, "file-reload");
    click_preview(cx, "file-keep-edit");
    view.update(cx, |root, _| {
        assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "unsaved draft");
    });
    click_preview(cx, "file-reload");
    click_preview(cx, "file-discard-edit");
    view.update(cx, |root, _| assert_eq!(root.file_view().unwrap().text, "external write"));
    click_preview(cx, "file-revision-line-1");
    cx.simulate_input("Fix the first line");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-revision-insert");
    view.update(cx, |root, _| {
        assert!(root.composer.draft.contains("note.txt:1"));
        assert!(root.composer.draft.contains("> external write"));
    });
}

#[gpui::test]
fn file_preview_pdf_page_navigation_and_request(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("paper.pdf");
    let apply = |root: &mut RootView, pages| {
        let file = file_view::TextFile::from_source(path.clone(), Kind::Pdf, String::new());
        let mut loaded = LoadedPreview::prepare(file);
        loaded.document = Document::Pdf(pages);
        root.apply_file_preview(root.file_tab_scope(), loaded, Some(4), false, None);
    };
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.open_folder_path(folder.path()).unwrap();
        apply(&mut root, Vec::new());
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("file-open-external").is_some());
    assert!(cx.debug_bounds("file-pdf-next").is_none());
    view.update(cx, |root, cx| {
        apply(root, vec![document::Page::Text("Abstract".into()), document::Page::Text("Conclusion".into())]);
        root.fill.prefs.language = hisyocode_core::ui_prefs::UiLanguage::En;
        cx.notify();
    });
    view.update(cx, |root, cx| {
        apply(root, vec![document::Page::Text(format!("{}\n{}", "wide ".repeat(300), "行\n".repeat(200))), document::Page::Text("Conclusion".into())]);
        cx.notify();
    });
    crate::ui::scroll_tests::assert_scrolls_sideways(cx, "file-pdf-text-0", 0);
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-pdf-next");
    click_preview(cx, "file-pdf-revision");
    cx.simulate_input("Update the conclusion");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "file-revision-insert");
    view.update(cx, |root, _| {
        assert!(root.composer.draft.contains("paper.pdf (page 2)"));
        assert!(root.composer.draft.contains("> Conclusion"));
        assert!(root.composer.draft.contains("Update the conclusion"));
    });
}

#[gpui::test]
fn file_preview_markdown_and_html_switch_to_source(cx: &mut gpui::TestAppContext) {
    let folder = tempfile::tempdir().unwrap();
    let markdown = folder.path().join("guide.md");
    let html = folder.path().join("guide.html");
    std::fs::write(&markdown, "# Heading\n\n- Item\n").unwrap();
    std::fs::write(&html, "<h1>Heading</h1><ul><li>Item</li></ul>").unwrap();
    let (view, cx) = open_document(cx, folder.path(), &markdown);
    assert!(cx.debug_bounds("file-markdown").is_some());
    click_preview(cx, "file-toggle-source");
    assert!(cx.debug_bounds("file-preview-text").is_some());
    view.update(cx, |root, cx| {
        root.load_file_view_at(&html, None).unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("file-html").is_some());
    assert!(cx.debug_bounds("file-open-external").is_some());
    click_preview(cx, "file-toggle-source");
    assert!(cx.debug_bounds("file-preview-text").is_some());
    click_preview(cx, "file-edit");
    view.update(cx, |root, _| {
        assert_eq!(root.file_document_text(super::super::InputField::FileEditor),
            "<h1>Heading</h1><ul><li>Item</li></ul>");
    });
    cx.simulate_keystrokes("ctrl-a");
    cx.simulate_input("<h1>Updated</h1>");
    cx.simulate_keystrokes("ctrl-s");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(std::fs::read_to_string(&html).unwrap(), "<h1>Updated</h1>");
    view.update(cx, |root, _| {
        let file = root.file_view().unwrap();
        assert_eq!(file.text, "Updated");
        assert_eq!(file.source_text(), "<h1>Updated</h1>");
    });

}

#[gpui::test]
fn file_preview_diff_comment_click_and_shift_save(cx: &mut gpui::TestAppContext) {
    use hisyocode_core::git::diff_comments::{self, CommentSide};

    let home = tempfile::tempdir().unwrap();
    let cwd = hisyocode_core::git::checkpoint::strip_verbatim(home.path().canonicalize().unwrap());
    let path = cwd.join("example.rs");
    std::fs::write(&path, "first\nsecond\nthird\n").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::new();
        root.term_base = Some(cwd.clone());
        root.open_folder_path(&cwd).unwrap();
        root.load_file_view(&path).unwrap();
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    view.update(cx, |root, cx| root.sync_file_preview(cx));
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector, shift| {
        let row = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(row.center(), gpui::Modifiers { shift, ..Default::default() });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };
    click(cx, "file-comment-line-3", false);
    view.update(cx, |root, _| {
        assert_eq!(root.palette.argument_hint.as_deref(), Some("example.rs:3 へコメント"));
        root.palette.query = "単一行".into();
        root.dispatch("diff.comment").unwrap();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click(cx, "file-comment-line-1", true);
    view.update(cx, |root, _| {
        assert_eq!(root.palette.argument_hint.as_deref(), Some("example.rs:1-3 へコメント"));
        root.palette.query = "範囲".into();
        root.dispatch("diff.comment").unwrap();
    });
    let comments = diff_comments::list(&cwd, &cwd);
    assert_eq!(comments.len(), 2);
    let single = &comments[0];
    assert_eq!((single.line, single.end_line, single.side, single.excerpt.as_deref()),
        (3, None, Some(CommentSide::New), Some("third")));
    let range = &comments[1];
    assert_eq!((range.line, range.end_line, range.excerpt.as_deref()), (1, Some(3), Some("first\nsecond\nthird")));
}

#[gpui::test]
fn image_preview_closes_from_the_margin_and_image_close_button(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide.png");
    image::RgbImage::new(400, 100).save(&path).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| RootView::new());
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));

    let open = |cx: &mut gpui::VisualTestContext, path: &Path| {
        view.update(cx, |root, cx| {
            root.load_file_view(path).unwrap();
            root.sync_file_preview(cx);
        });
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        }
    };
    let open_tabs = |cx: &gpui::VisualTestContext| {
        view.read_with(cx, |root, _| root.file_tabs[&root.file_tab_scope()].files.len())
    };

    open(cx, &path);
    let area = cx.debug_bounds("file-preview-image-area").unwrap();
    let image = cx.debug_bounds("file-preview-image").unwrap();
    let close = cx.debug_bounds("file-preview-image-close").unwrap();
    assert!(image.contains(&close.center()));
    assert!(close.center().x > image.center().x && close.center().y < image.center().y);
    cx.simulate_mouse_down(image.center(), MouseButton::Right, gpui::Modifiers::default());
    cx.simulate_mouse_up(image.center(), MouseButton::Right, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click_preview(cx, "image-menu-copy-path");
    cx.run_until_parked();
    cx.update(|_, cx| assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(path.display().to_string())));
    cx.simulate_click(image.center(), gpui::Modifiers::default());
    assert_eq!(open_tabs(cx), 1);

    let margin = gpui::point(area.center().x, (area.top() + image.top()) / 2.);
    assert!(area.contains(&margin) && !image.contains(&margin));
    cx.simulate_click(margin, gpui::Modifiers::default());
    assert_eq!(open_tabs(cx), 0);

    open(cx, &path);
    let close = cx.debug_bounds("file-preview-image-close").unwrap().center();
    cx.simulate_click(close, gpui::Modifiers::default());
    assert_eq!(open_tabs(cx), 0);

    let second = dir.path().join("second.png");
    std::fs::copy(&path, &second).unwrap();
    let second = hisyocode_core::git::checkpoint::strip_verbatim(second.canonicalize().unwrap());
    open(cx, &path);
    cx.simulate_mouse_down(margin, MouseButton::Left, gpui::Modifiers::default());
    open(cx, &second);
    cx.simulate_mouse_up(margin, MouseButton::Left, gpui::Modifiers::default());
    assert_eq!(open_tabs(cx), 2);
    assert!(view.read_with(cx, |root, _| root.file_view().unwrap().path == second));
}

#[gpui::test]
fn file_tabs_switch_and_close_without_losing_the_conversation(cx: &mut gpui::TestAppContext) {
    use super::super::right_panel::PanelTab;
    use super::super::tests::{session, temp_home};
    use hisyocode_core::{session::TurnStatus, threads::ThreadKey};

    let dir = temp_home("file-tabs");
    std::fs::create_dir_all(&dir).unwrap();
    let first = dir.join("one.txt");
    let second = dir.join("two.rs");
    std::fs::write(&first, "first file").unwrap();
    std::fs::write(&second, "fn second() {}").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut first_thread = session("file-tabs-one", "最初の会話", TurnStatus::Completed);
        first_thread.cwd = Some(dir.clone());
        let second_thread = session("file-tabs-two", "別の会話", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![first_thread, second_thread]);
        root.list.select(0);
        root.show_panel_tab(PanelTab::Files);
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let position = cx.debug_bounds(selector).unwrap().center();
        cx.simulate_click(position, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    };
    let active = |cx: &gpui::VisualTestContext| {
        view.read_with(cx, |root, _| root.file_view().map(|file| file.path.clone()))
    };
    let open_tabs = |cx: &gpui::VisualTestContext| {
        view.read_with(cx, |root, _| {
            root.file_tabs.get(&root.file_tab_scope()).map_or(0, |tabs| tabs.files.len())
        })
    };

    let initial_detail = cx.debug_bounds("detail").unwrap();
    assert!(cx.debug_bounds("conversation-tab").is_none());
    assert_eq!(open_tabs(cx), 0);
    click(cx, "project-file-0");
    assert_eq!(active(cx).as_ref(), Some(&first));
    assert!(cx.debug_bounds("file-tab-0").is_some());
    assert!(cx.debug_bounds("file-view").is_some());
    assert!(cx.debug_bounds("composer.citePreview").is_some());
    assert!(cx.debug_bounds("file.openEditor").is_some());
    assert_eq!(open_tabs(cx), 1);

    cx.simulate_resize(gpui::size(px(1300.), px(800.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click(cx, "conversation-tab");
    assert!(active(cx).is_none());
    let restored_detail = cx.debug_bounds("detail").unwrap();
    assert!(restored_detail.size.width > initial_detail.size.width);
    assert!(cx.debug_bounds("composer").is_some());
    assert!(cx.debug_bounds("file-tab-0").is_some());
    click(cx, "file-tab-0");
    assert_eq!(active(cx).as_ref(), Some(&first));

    cx.simulate_keystrokes("escape");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(active(cx).is_none());
    assert_eq!(open_tabs(cx), 1);

    cx.simulate_keystrokes("ctrl-tab");
    assert_eq!(active(cx).as_ref(), Some(&first));
    cx.simulate_keystrokes("ctrl-w");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(active(cx).is_none());
    assert_eq!(open_tabs(cx), 0);
    assert_eq!(cx.debug_bounds("detail").unwrap().top(), initial_detail.top());

    click(cx, "project-file-0");
    click(cx, "project-file-1");
    click(cx, "project-file-1");
    assert_eq!(active(cx).as_ref(), Some(&second));
    assert!(cx.debug_bounds("file-tab-1").is_some());
    assert_eq!(open_tabs(cx), 2);
    cx.simulate_keystrokes("escape");
    assert!(active(cx).is_none());
    cx.simulate_keystrokes("ctrl-shift-tab");
    assert_eq!(active(cx).as_ref(), Some(&second));

    for index in [1, 0] {
        view.update(cx, |root, cx| {
            root.select_key(&ThreadKey::of(&root.list.sessions[index]));
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        if index == 1 {
            assert!(active(cx).is_none());
            assert_eq!(open_tabs(cx), 0);
        }
    }
    assert_eq!(active(cx).as_ref(), Some(&second));
    assert!(cx.debug_bounds("file-tab-1").is_some());

    let position = cx.debug_bounds("file-tab-0").unwrap().center();
    cx.simulate_mouse_down(position, MouseButton::Middle, gpui::Modifiers::default());
    cx.simulate_mouse_up(position, MouseButton::Middle, gpui::Modifiers::default());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(active(cx).as_ref(), Some(&second));
    assert_eq!(open_tabs(cx), 1);

    let position = cx.debug_bounds("file-tab-0").unwrap().center();
    cx.simulate_event(gpui::MouseMoveEvent { position, ..Default::default() });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    click(cx, "file-tab-close-0");
    assert!(active(cx).is_none());
    assert_eq!(open_tabs(cx), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui::test]
fn preview_loads_tabs_in_order_and_cancels_obsolete_line_jump(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let first = home.path().join("first.txt");
    let second = home.path().join("second.rs");
    std::fs::write(&first, "one\ntwo").unwrap();
    std::fs::write(&second, "one\ntwo").unwrap();
    let view = cx.new(|_| RootView::new());
    view.update(cx, |root, cx| {
        root.load_file_view(&first).unwrap();
        root.load_file_view_at(&second, Some(2)).unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        let tabs = &root.file_tabs[&root.file_tab_scope()];
        assert_eq!(tabs.files[0].file.path, first);
        assert_eq!(tabs.files[1].file.path, second);
        assert_eq!(root.active_file_preview().unwrap().lines.target, Some(1));
        root.load_file_view_at(&first, Some(2)).unwrap();
        root.sync_file_preview(cx);
        root.show_conversation();
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert!(root.file_view().is_none());
        let tabs = &root.file_tabs[&root.file_tab_scope()];
        assert!(tabs.files[0].lines.target.is_none());
        root.load_file_view(&home.path().join("missing.txt")).unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert_eq!(root.last_error.as_deref(), Some("ファイルがありません"));
        assert_eq!(root.file_tabs[&root.file_tab_scope()].files.len(), 2);
    });
}

#[gpui::test]
fn remote_files_browse_and_jump_to_the_linked_line(cx: &mut gpui::TestAppContext) {
    use super::super::right_panel::PanelTab;
    use hisyocode_core::agent::{location::Location, FakeAdapter, FakeScript, ProviderId, StartParams, Supervisor};
    use hisyocode_core::text::links::{self, Remote};
    use hisyocode_server::{backend::MemoryBackend, pairing::OsIssuer, ws::Server};

    let base = tempfile::tempdir().unwrap();
    let project = base.path().join("project");
    std::fs::create_dir_all(project.join("src")).unwrap();
    let file = project.join("src/hello.rs");
    let contents = "fn main() {\n    println!(\"remote\");\n}\n";
    std::fs::write(&file, contents).unwrap();
    let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("remote-files-ui")))]);
    let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
        project: None,
        cwd: project.clone(), additional_folders: Vec::new(), model: None,
        permission_mode: hisyocode_core::session::PermissionMode::Supervised, initial_prompt: None,
        resume_native_id: None, fork_from_native_id: None, effort: None, location: Location::Native,
        side_session: false,
        account_profile: None, service_tier: None,
    }).unwrap();
    let mut server = Server::bind(
        ([127, 0, 0, 1], 0).into(), OsIssuer, MemoryBackend::with_supervisor(supervisor),
        Arc::new(std::time::SystemTime::now),
    ).unwrap();
    let (id, token) = {
        let _links = crate::remote::LINK_FIXTURES.lock().unwrap();
        links::issue("remote files UI").unwrap()
    };
    let view = cx.new(|_| {
        let mut root = RootView::with_sessions(Vec::new());
        root.set_remotes(vec![Remote {
            id: id.clone(), name: "remote".into(), token, origin: format!("http://{}", server.local_addr()),
            routes: Vec::new(),
        }]);
        root.new_thread.open = true;
        root.new_thread.remote = Some(id.clone());
        root.start_folder_picker(base.path().display().to_string());
        root
    });
    view.update(cx, |root, cx| root.sync_folder_browser(cx));
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        for key in ["down", "down", "right"] {
            assert!(root.composer_menu_key(key));
        }
        root.sync_folder_browser(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert!(root.composer_menu_key("enter"));
        assert_eq!(
            Path::new(&root.new_thread.cwd).canonicalize().ok(),
            Some(project.canonicalize().unwrap()),
            "folder picker path={:?}", root.new_thread.cwd,
        );
        root.select_remote(id.clone(), thread);
        root.show_panel_tab(PanelTab::Files);
        root.sync_project_files(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        root.project_files_key("right").unwrap().unwrap();
        root.sync_project_files(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        root.project_files_key("down").unwrap().unwrap();
        root.project_files_key("enter").unwrap().unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, cx| {
        assert!(root.remote_file_preview());
        assert_eq!(root.file_view().unwrap().text, contents);
        root.show_conversation();
        root.open_transcript_file("src/hello.rs", Some(2), None, &Location::Native).unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    view.read_with(cx, |root, _| {
        let preview = root.active_file_preview().unwrap();
        assert_eq!(preview.file.path.canonicalize().unwrap(), file.canonicalize().unwrap());
        assert_eq!(preview.lines.target, Some(1));
        assert_eq!(root.file_tabs[&root.file_tab_scope()].files.len(), 1);
    });
    server.shutdown();
    let _links = crate::remote::LINK_FIXTURES.lock().unwrap();
    links::revoke(&id).unwrap();
}

#[test]
fn compare_folder_is_a_directory_target_not_a_failed_file_preview() {
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("compare");
    std::fs::create_dir(&folder).unwrap();
    let file = folder.join("before-after.jpg");
    std::fs::write(&file, b"stub image").unwrap();
    assert!(matches!(PreviewTarget::load(&folder, true), Ok(PreviewTarget::Directory(path))
        if path == hisyocode_core::git::checkpoint::strip_verbatim(folder.canonicalize().unwrap())));
    assert!(matches!(PreviewTarget::load(&file, true), Ok(PreviewTarget::File(preview))
        if preview.file.kind == Kind::Image));
}

#[test]
fn large_audio_is_an_external_target() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("audio.m4a");
    std::fs::File::create(&file).unwrap().set_len(file_view::MAX_BYTES + 1).unwrap();
    assert!(matches!(PreviewTarget::load(&file, true), Ok(PreviewTarget::External(path))
        if path == hisyocode_core::git::checkpoint::strip_verbatim(file.canonicalize().unwrap())));
}

#[gpui::test]
fn draft_preview_resolves_on_load_and_stays_with_its_pc_and_distro(cx: &mut gpui::TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    let view = cx.new(|_| RootView::new());
    view.update(cx, |root, cx| {
        root.new_thread.open = true;
        root.new_thread.cwd = dir.path().to_string_lossy().into_owned();
        root.open_transcript_file("notes.txt", None, Some(dir.path()), &super::super::Location::Native).unwrap();
        std::fs::write(&path, "local").unwrap();
        root.sync_file_preview(cx);
    });
    cx.run_until_parked();
    view.update(cx, |root, _| {
        assert_eq!(root.file_view().unwrap().text, "local");
        root.new_thread.remote = Some("other".into());
        assert!(root.file_view().is_none());
        root.new_thread.remote = None;
        root.new_thread.location = super::super::Location::Wsl { distro: "Ubuntu".into() };
        assert!(root.file_view().is_none());
        let ubuntu = root.file_tab_scope();
        root.new_thread.location = super::super::Location::Wsl { distro: "Debian".into() };
        assert!(root.file_tab_scope() != ubuntu);
        root.new_thread.location = super::super::Location::Native;
        assert_eq!(root.file_view().unwrap().path, hisyocode_core::git::checkpoint::strip_verbatim(path.canonicalize().unwrap()));
    });
}

#[test]
fn japanese_markdown_lines_wrap_outside_code_fences() {
    let text = "日本語の文章
````text
日本語のコード
```
まだコード
````
続きの文章";
    let lines = LineIndex::new(text, true);
    assert_eq!(lines.fenced, [None, Some(0), Some(0), Some(0), Some(0), Some(0), None]);
    assert_eq!((lines.fences[0].lines.clone(), lines.fences[0].widest), (1..6, 2));
    assert_eq!(&text[lines.ranges[0].clone()], "日本語の文章");
    assert_eq!(&text[lines.ranges[6].clone()], "続きの文章");
}
