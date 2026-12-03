//! 入力欄の `@` でファイルとフォルダを選んで入れる。

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;

use gpui::Context;
use hisyocode_core::project_files;

use super::{Focus, InputField, RootView};

const MENTION_LIMIT: usize = 50;

/// 作業フォルダの中のファイルとフォルダ。`@` を打ったときに一度だけ集める。
pub(crate) struct MentionIndex {
    root: PathBuf,
    entries: Vec<PathBuf>,
    directories: HashSet<PathBuf>,
}

/// キャレット直前の `@語`。語の始まりが行頭か空白の直後のときだけ。範囲は `@` から。
pub(crate) fn mention_at(text: &str, caret: usize) -> Option<(Range<usize>, &str)> {
    let head = text.get(..caret)?;
    let start = head.rfind(char::is_whitespace).map_or(0, |at| at + head[at..].chars().next().map_or(1, char::len_utf8));
    let word = &head[start..];
    let query = word.strip_prefix('@')?;
    Some((start..caret, query))
}

impl RootView {
    /// 今の入力欄の `@語`。入力欄を触っている間だけ。
    pub(super) fn mention_query(&self) -> Option<(Range<usize>, String)> {
        if self.focus != Focus::Composer || self.displaying_hermes() || self.displaying_web_plugin() {
            return None;
        }
        let (range, query) = mention_at(&self.composer.draft, self.composer_caret())?;
        Some((range, query.to_owned()))
    }

    /// 候補。名前は入力欄に入れる `@パス`（フォルダは末尾が `/`）。
    pub(super) fn mention_items(&self) -> Vec<(String, String)> {
        let Some((_, query)) = self.mention_query() else { return Vec::new() };
        let Some(index) = self.mention_index.as_ref() else { return Vec::new() };
        project_files::ranked_paths(&index.entries, &query)
            .into_iter()
            .take(MENTION_LIMIT)
            .map(|path| {
                let suffix = if index.directories.contains(&path) { "/" } else { "" };
                (format!("@{}{suffix}", project_files::relative_label(&path)), String::new())
            })
            .collect()
    }

    /// `@` を打っている間、作業フォルダの一覧を用意する。閉じたら捨てる。
    pub(super) fn refresh_mention_index(&mut self, cx: &mut Context<Self>) {
        if self.mention_query().is_none() {
            self.mention_index = None;
            return;
        }
        let Some(cwd) = self.active_cwd() else { return };
        let Ok(project) = hisyocode_core::terminal::ProjectDirectory::new(&cwd, self.composer_location()) else { return };
        let Ok(root) = project_files::filesystem_root(&project) else { return };
        if self.mention_index.as_ref().is_some_and(|index| index.root == root) {
            return;
        }
        self.mention_index = Some(MentionIndex { root: root.clone(), entries: Vec::new(), directories: HashSet::new() });
        cx.spawn(async move |view, cx| {
            let walk = root.clone();
            let found = cx.background_executor().spawn(async move { project_files::index(&walk, false) }).await;
            let _ = view.update(cx, |root_view, cx| {
                if let Some(index) = root_view.mention_index.as_mut().filter(|index| index.root == root) {
                    // 空白を含むパスは `@語` に収まらないので候補にしない。
                    let keep = |path: &PathBuf| !project_files::relative_label(path).contains(char::is_whitespace);
                    index.directories = found.directories.iter().filter(|path| keep(path)).cloned().collect();
                    index.entries = found.files.into_iter().chain(found.directories).filter(|path| keep(path)).collect();
                    cx.notify();
                }
            });
        }).detach();
    }

    /// 選んだ候補で `@語` を置き換える。フォルダは続けて中を選べるよう空白を足さない。
    pub(super) fn apply_mention(&mut self, item: &str) {
        let Some((range, _)) = self.mention_query() else { return };
        let mut text = self.composer.draft.clone();
        let mut insert = item.to_owned();
        if !insert.ends_with('/') {
            insert.push(' ');
        }
        let caret = range.start + insert.len();
        text.replace_range(range, &insert);
        self.commit_input(InputField::Composer, text, caret);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mention_word_starts_at_a_boundary() {
        assert_eq!(mention_at("@sr", 3), Some((0..3, "sr")));
        assert_eq!(mention_at("見て @src/m", "見て @src/m".len()), Some((7..7 + "@src/m".len(), "src/m")));
        assert_eq!(mention_at("見て @", "見て @".len()), Some((7..8, "")));
        assert_eq!(mention_at("a@b", 3), None);
        assert_eq!(mention_at("@a b", 4), None);
        assert_eq!(mention_at("先頭 @x 続き", "先頭 @x".len()), Some((7..9, "x")));
    }
}
