//! 入力欄でファイル・フォルダや PR・Issue の参照を補完する。

use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;

use gpui::Context;
use hisyocode_core::{git::github::Data, project::project_files, terminal::ProjectDirectory};

use super::{Focus, InputField, RootView, ThreadKey};

const MENTION_LIMIT: usize = 50;
const HASH_MENTION_LIMIT: usize = 20;

#[derive(Clone, PartialEq, Eq)]
enum MentionRoot {
    Local(ProjectDirectory),
    Remote(ThreadKey),
}

/// 作業フォルダの中のファイルとフォルダ。`@` を打ったときに一度だけ集める。
pub(crate) struct MentionIndex {
    root: MentionRoot,
    entries: Vec<PathBuf>,
    directories: HashSet<PathBuf>,
}

/// キャレット直前の `@語`。語の始まりが行頭か空白の直後のときだけ。範囲は `@` から。
pub(crate) fn mention_at(text: &str, caret: usize) -> Option<(Range<usize>, &str)> {
    mention_word_at(text, caret, '@')
}

pub(crate) fn hash_mention_at(text: &str, caret: usize) -> Option<(Range<usize>, &str)> {
    mention_word_at(text, caret, '#')
}

fn mention_word_at(text: &str, caret: usize, prefix: char) -> Option<(Range<usize>, &str)> {
    let head = text.get(..caret)?;
    let start = head.rfind(char::is_whitespace).map_or(0, |at| at + head[at..].chars().next().map_or(1, char::len_utf8));
    let word = &head[start..];
    let query = word.strip_prefix(prefix)?;
    Some((start..caret, query))
}

fn hash_items<'a>(lists: impl IntoIterator<Item = &'a Data>, query: &str) -> Vec<(String, String)> {
    let query = query.to_lowercase();
    let mut matches = Vec::new();
    for list in lists {
        let mut consider = |issue, number: u64, title: &'a str| {
            let number_text = number.to_string();
            let rank = if number_text == query {
                0
            } else if number_text.starts_with(&query) {
                1
            } else if title.to_lowercase().contains(&query) {
                2
            } else {
                return;
            };
            matches.push((rank, issue, number, title));
        };
        match list {
            Data::Pulls(pulls) => pulls.iter().for_each(|pr| consider(false, pr.number, &pr.title)),
            Data::Issues(issues) => issues.iter().for_each(|issue| consider(true, issue.number, &issue.title)),
            _ => {}
        }
    }
    matches.sort_unstable();
    let mut seen = HashSet::new();
    matches.into_iter()
        .filter(|(_, issue, number, _)| seen.insert((*issue, *number)))
        .take(HASH_MENTION_LIMIT)
        .map(|(_, issue, number, title)| {
            let kind = if issue { "Issue" } else { "PR" };
            (format!("#{number}"), format!("{kind}: {title}"))
        })
        .collect()
}

impl RootView {
    /// 今の入力欄の `@語`。入力欄を触っている間だけ。
    pub(in crate::root) fn mention_query(&self) -> Option<(Range<usize>, String)> {
        if self.focus != Focus::Composer || self.delegate_dialog.is_some() || self.displaying_hermes() || self.displaying_web_plugin() {
            return None;
        }
        let (range, query) = mention_at(&self.composer.draft, self.composer_caret())?;
        Some((range, query.to_owned()))
    }

    pub(in crate::root) fn hash_mention_query(&self) -> Option<(Range<usize>, &str)> {
        if !self.slash_keys_active() || self.is_composing() || self.displaying_hermes() {
            return None;
        }
        let caret = self.composer_caret();
        if self.hash_mention_dismissed.as_ref().is_some_and(|(draft, at)| {
            draft == &self.composer.draft && *at == caret
        }) {
            return None;
        }
        hash_mention_at(&self.composer.draft, caret)
    }

    pub(in crate::root) fn hash_mention_items(&self) -> Vec<(String, String)> {
        let Some((_, query)) = self.hash_mention_query() else { return Vec::new() };
        hash_items(self.github.reference_lists(), query)
    }

    pub(in crate::root) fn dismiss_hash_mention(&mut self) -> bool {
        if self.hash_mention_items().is_empty() {
            return false;
        }
        self.hash_mention_dismissed = Some((self.composer.draft.clone(), self.composer_caret()));
        true
    }

    /// 候補。名前は入力欄に入れる `@パス`（フォルダは末尾が `/`）。
    pub(in crate::root) fn mention_items(&self) -> Vec<(String, String)> {
        let Some((range, query)) = self.mention_query() else { return Vec::new() };
        let mut items: Vec<_> = self.mention_index.as_ref().into_iter().flat_map(|index| {
            project_files::ranked_paths(&index.entries, &query)
                .into_iter().take(MENTION_LIMIT)
                .map(|path| {
                    let suffix = if index.directories.contains(&path) { "/" } else { "" };
                    (format!("@{}{suffix}", project_files::relative_label(&path)), String::new())
                })
        }).collect();
        if range.start == 0 {
            let files = &items;
            let delegation: Vec<_> = self.delegate_mention_items(&query).into_iter()
                .filter(|(token, _)| !files.iter().any(|(path, _)| path.trim_end_matches('/') == token))
                .collect();
            items.truncate(MENTION_LIMIT.saturating_sub(delegation.len()));
            items.extend(delegation);
        }
        items
    }

    pub(in crate::root) fn indexed_mention_path_exists(&self, token: &str) -> bool {
        self.mention_index.as_ref().is_some_and(|index| {
            let current = match &index.root {
                MentionRoot::Remote(key) => self.displayed_key().as_ref() == Some(key),
                MentionRoot::Local(project) => self.active_cwd()
                    .and_then(|cwd| ProjectDirectory::new(&cwd, self.composer_location()).ok())
                    .as_ref() == Some(project),
            };
            current && index.entries.iter().any(|path| {
                path.to_str().is_some_and(|path| path.eq_ignore_ascii_case(token))
            })
        })
    }

    /// `@` を打っている間、作業フォルダの一覧を用意する。
    pub(in crate::root) fn refresh_mention_index(&mut self, cx: &mut Context<Self>) {
        if self.mention_query().is_none() {
            if !self.composer.draft.starts_with('@') {
                self.mention_index = None;
            }
            return;
        }
        let (root, remote) = if let Some((panel, thread)) = self.selected_remote() {
            if !panel.connected() { return; }
            (MentionRoot::Remote(panel.key(thread)), Some((panel.agent(), thread.clone())))
        } else {
            let Some(cwd) = self.active_cwd() else { return };
            let Ok(project) = ProjectDirectory::new(&cwd, self.composer_location()) else { return };
            (MentionRoot::Local(project), None)
        };
        if self.mention_index.as_ref().is_some_and(|index| index.root == root) {
            return;
        }
        self.mention_index = Some(MentionIndex { root: root.clone(), entries: Vec::new(), directories: HashSet::new() });
        cx.spawn(async move |view, cx| {
            let indexed = root.clone();
            let found = cx.background_executor().spawn(async move {
                match (indexed, remote) {
                    (MentionRoot::Local(project), _) => {
                        let Ok(path) = project_files::filesystem_root(&project) else {
                            return (Vec::new(), Vec::new());
                        };
                        let found = project_files::index(&path, false);
                        (found.files, found.directories)
                    }
                    (_, Some((agent, thread))) => {
                        let Ok(listing) = agent.project_files(&thread, &[String::new()], true, true) else {
                            return (Vec::new(), Vec::new());
                        };
                        let directories = listing.listings.into_iter().filter_map(Result::ok).flatten()
                            .filter(|entry| entry.directory).map(|entry| PathBuf::from(entry.path)).collect();
                        let files = listing.index.into_iter().flat_map(|index| index.files).map(PathBuf::from).collect();
                        (files, directories)
                    }
                    _ => (Vec::new(), Vec::new()),
                }
            }).await;
            let _ = view.update(cx, |root_view, cx| {
                if let Some(index) = root_view.mention_index.as_mut().filter(|index| index.root == root) {
                    // 空白を含むパスは `@語` に収まらないので候補にしない。
                    let (files, directories) = found;
                    let keep = |path: &PathBuf| !project_files::relative_label(path).contains(char::is_whitespace);
                    index.directories = directories.iter().filter(|path| keep(path)).cloned().collect();
                    index.entries = files.into_iter().chain(directories).filter(keep).collect();
                    cx.notify();
                }
            });
        }).detach();
    }

    /// 選んだ候補で `@語` を置き換える。フォルダは続けて中を選べるよう空白を足さない。
    pub(in crate::root) fn apply_mention(&mut self, item: &str) {
        let range = if item.starts_with('#') {
            self.hash_mention_query().map(|(range, _)| range)
        } else {
            self.mention_query().map(|(range, _)| range)
        };
        let Some(range) = range else { return };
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
    fn hash_mention_word_starts_at_a_boundary() {
        for (text, start, query) in [("#12", 0, "12"), ("確認 #fix", 7, "fix"), ("確認\n#", 7, ""), ("確認　#修", 9, "修")] {
            assert_eq!(hash_mention_at(text, text.len()), Some((start..text.len(), query)));
        }
        for text in ["foo#1", "確認#1", "#12 bar", "@src"] {
            assert_eq!(hash_mention_at(text, text.len()), None);
        }
        assert_eq!(hash_mention_at("#修", 2), None);
        assert_eq!(mention_at("#12", 3), None);
    }

    #[test]
    fn hash_candidates_rank_and_deduplicate_prs_and_issues() {
        let pulls = Data::Pulls(serde_json::from_str(r#"[
            {"number": 123, "title": "Number match", "headRefName": "topic", "statusCheckRollup": [], "url": "", "isCrossRepository": false},
            {"number": 9, "title": "Fix 12", "headRefName": "topic", "statusCheckRollup": [], "url": "", "isCrossRepository": false},
            {"number": 12, "title": "Exact", "headRefName": "topic", "statusCheckRollup": [], "url": "", "isCrossRepository": false}
        ]"#).unwrap());
        let issues = Data::Issues(serde_json::from_str(r#"[
            {"number": 2, "title": "FIX 12", "labels": [], "updatedAt": ""},
            {"number": 120, "title": "Issue number match", "labels": [], "updatedAt": ""}
        ]"#).unwrap());
        assert_eq!(hash_items([&issues, &pulls, &pulls], "12"), [
            ("#12".into(), "PR: Exact".into()),
            ("#123".into(), "PR: Number match".into()),
            ("#120".into(), "Issue: Issue number match".into()),
            ("#9".into(), "PR: Fix 12".into()),
            ("#2".into(), "Issue: FIX 12".into()),
        ]);
        assert_eq!(hash_items([&issues, &pulls], "fIx"), [
            ("#9".into(), "PR: Fix 12".into()),
            ("#2".into(), "Issue: FIX 12".into()),
        ]);
        let many_title_matches = Data::Pulls((1..=25).map(|number| serde_json::json!({
            "number": number + 100, "title": format!("mentions 42 item {number}"), "headRefName": "topic",
            "statusCheckRollup": [], "url": "", "isCrossRepository": false,
        })).map(|value| serde_json::from_value(value).unwrap()).collect());
        let exact_issue = Data::Issues(vec![serde_json::from_str(r#"{"number":42,"title":"Exact issue","labels":[],"updatedAt":""}"#).unwrap()]);
        let ranked = hash_items([&many_title_matches, &exact_issue], "42");
        assert_eq!(ranked[0], ("#42".into(), "Issue: Exact issue".into()));
        assert_eq!(ranked.len(), HASH_MENTION_LIMIT);
    }

    #[gpui::test]
    fn dismiss_hash_mention_does_not_claim_escape_without_candidates(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.focus = Focus::Composer;
            root.composer.draft = "#missing".into();
            root
        });
        view.update(cx, |root, _| {
            assert!(root.hash_mention_items().is_empty());
            assert!(!root.dismiss_hash_mention());
        });
    }

    #[gpui::test]
    fn hash_completion_keys_close_and_insert_references(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::with_sessions(Vec::new());
            root.new_thread.open = true;
            root.new_thread.cwd = dir.path().display().to_string();
            root.focus = Focus::Composer;
            let now = cx.background_executor().now();
            root.seed_test_issue("github.com/example/project", serde_json::from_str(
                r#"{"number": 42, "title": "Fix build", "labels": [], "updatedAt": ""}"#,
            ).unwrap(), now);
            root.seed_test_pulls(serde_json::from_str(r#"[{"number": 8, "title": "Fix tests", "headRefName": "topic", "statusCheckRollup": [], "url": "", "isCrossRepository": false}]"#).unwrap(), now);
            root.fill.prefs.right_panel.open = false;
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(720.)));
        cx.simulate_input("確認 #fix");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("slash-command-#42").is_some());
        cx.simulate_keystrokes("escape");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            assert!(root.completion_items().is_empty());
            assert_eq!(root.composer.draft, "確認 #fix");
        });
        cx.simulate_input("x");
        cx.simulate_keystrokes("backspace");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_keystrokes("down enter");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "確認 #42 "));
        cx.simulate_input("#fix");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_keystrokes("tab");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "確認 #42 #8 "));
        cx.simulate_input("#fix");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let item = cx.debug_bounds("slash-command-#8").unwrap().center();
        cx.simulate_click(item, gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, "確認 #42 #8 #8 "));
    }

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
