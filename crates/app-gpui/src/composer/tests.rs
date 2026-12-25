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
    assert!(!composer.attachments[1].is_dir);
    assert!(!composer.attachments[1].is_image());
    assert!(composer.attachments[2].is_image());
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
fn permission_labels_match_each_provider() {
    use hisyocode_core::providers::mode_filter::ALL;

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
    assert_eq!(composer.send_mode, "now");
    assert_eq!(composer.send_mode_label(), "すぐ送る");
    composer.cycle_send_mode();
    assert_eq!(composer.send_mode, "queue");
    assert_eq!(composer.send_mode_label(), "キュー");
    composer.cycle_send_mode();
    assert_eq!(composer.send_mode, "now");
}
