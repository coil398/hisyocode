//! Composer branch controls and the working-tree diff panel.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use crate::{theme, ui::{self, ButtonVariant, Icon}};
use gpui::{AnyElement, ClickEvent, Context, ListAlignment, ListState, StyledText, div, list, px, rgb};
use hisyocode_core::git::checkpoint;
use hisyocode_core::session::{AgentKind, Session, SessionId, TurnItem};
use hisyocode_core::git::diff_comments::{self, CommentSide, DiffComment};
use hisyocode_core::git::diff_review::{self, FindingSeverity, FindingSide, ReviewDepth, ReviewFinding};
use hisyocode_core::git::git_flow;
use hisyocode_core::git::project_git::{self, Branches, DiffScope, DiffSearchHit, FileDiff, PatchRequest, PatchUpdate, UntrackedPatch};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::watch::ProjectWatcher;

use crate::latest::Latest;
use super::{Focus, GitStatusView, RootView, Theme, text_input::{InputField, input_field}, file_preview::Syntax, git_flow_view::{Author, GitFlow}, project_terminal::ProjectTarget, right_panel::PanelTab, toolbar_button};

mod commit_branch;
mod review;
mod search_scope;
mod view;

pub(in crate::root) const DISCARD_CONFIRM: &str = "diff.discard";

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffEdit {
    Stage,
    Unstage,
    Discard,
}

impl DiffEdit {
    fn label(self) -> &'static str {
        match self {
            Self::Stage => "ステージ",
            Self::Unstage => "解除",
            Self::Discard => "破棄",
        }
    }

    fn icon(self) -> Icon {
        match self {
            Self::Stage => Icon::Plus,
            Self::Unstage => Icon::Minus,
            Self::Discard => Icon::Undo2,
        }
    }
}

enum EditTarget {
    File(PathBuf, bool),
    Hunk(FileDiff, usize),
}

impl EditTarget {
    fn apply(self, project: &ProjectDirectory, edit: DiffEdit) -> Result<(), String> {
        match (self, edit) {
            (Self::File(path, _), DiffEdit::Stage) => project_git::stage_file(project, &path),
            (Self::File(path, _), DiffEdit::Unstage) => project_git::unstage_file(project, &path),
            (Self::File(path, untracked), DiffEdit::Discard) => project_git::discard_file(project, &path, untracked),
            (Self::Hunk(file, index), DiffEdit::Stage) => project_git::stage_hunk(project, &file, index),
            (Self::Hunk(file, index), DiffEdit::Unstage) => project_git::unstage_hunk(project, &file, index),
            (Self::Hunk(file, index), DiffEdit::Discard) => project_git::discard_hunk(project, &file, index),
        }
    }
}

enum DiffAction {
    Edit(DiffEdit, EditTarget),
    Draft,
    Commit { push: bool },
    Push,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiffActionOwner {
    project: ProjectDirectory,
    thread: Option<ThreadKey>,
    selection: u64,
}

#[derive(Default)]
struct DiffCommit {
    owner: Option<DiffActionOwner>,
    generation: u64,
    open: bool,
    message: String,
    discard: Option<EditTarget>,
    queued: Option<DiffAction>,
    running: bool,
    drafting: bool,
}

struct DiffReviewState {
    open: bool,
    reviewer: AgentKind,
    reviewer_chosen: bool,
    depth: ReviewDepth,
    queued: bool,
    running: bool,
    generation: u64,
    owner: Option<DiffActionOwner>,
    scope: Option<DiffScope>,
    scope_label: String,
    findings: Vec<ReviewFinding>,
    selected_ids: BTreeSet<usize>,
    sent_ids: BTreeSet<usize>,
    active_finding: Option<usize>,
    pending_jump: Option<(usize, PathBuf)>,
    reveal: Rc<Cell<bool>>,
    ran: bool,
}

impl Default for DiffReviewState {
    fn default() -> Self {
        Self {
            open: false, reviewer: diff_review::default_reviewer(None), reviewer_chosen: false,
            depth: ReviewDepth::default(), queued: false, running: false, generation: 0, owner: None,
            scope: None, scope_label: String::new(), findings: Vec::new(), selected_ids: BTreeSet::new(),
            sent_ids: BTreeSet::new(), active_finding: None, pending_jump: None, reveal: Rc::default(), ran: false,
        }
    }
}

impl DiffReviewState {
    fn clear_results(&mut self) {
        let generation = self.generation + 1;
        *self = Self {
            open: self.open, reviewer: self.reviewer.clone(), reviewer_chosen: self.reviewer_chosen,
            depth: self.depth, generation, owner: self.owner.clone(), ..Self::default()
        };
    }

    fn apply_findings(&mut self, findings: Vec<ReviewFinding>) {
        let only_low = findings.iter().all(|item| item.severity == FindingSeverity::Low);
        self.selected_ids = findings.iter().filter(|item| only_low || item.severity != FindingSeverity::Low)
            .map(|item| item.id).collect();
        self.findings = findings;
        self.ran = true;
    }

    fn matches(&self, generation: u64, owner: Option<&DiffActionOwner>) -> bool {
        self.generation == generation && self.owner.as_ref() == owner
    }

    fn toggle_selection(&mut self, id: usize) {
        if !self.selected_ids.remove(&id) { self.selected_ids.insert(id); }
    }
}

pub(in crate::root) struct DiffReviewBatch {
    owner: DiffActionOwner,
    generation: u64,
    ids: BTreeSet<usize>,
}

#[cfg(test)]
type ReviewCompletion = fn(&Path, &AgentKind, &hisyocode_core::agent::location::Location, Option<&str>, &str, u64, u64, bool)
    -> Result<String, &'static str>;

fn complete_review(
    home: &Path, agent: &AgentKind, location: &hisyocode_core::agent::location::Location,
    account: Option<&str>, prompt: &str, seconds: u64, limit: u64, fast_model: bool,
) -> Result<String, &'static str> {
    hisyocode_core::session::titles::TitleCli.complete_with_fast_model(home, agent, location, account, prompt, seconds, limit, fast_model)
}

fn scoped_selection(mode: DiffMode, choice: Option<&DiffChoice>) -> Option<DiffScope> {
    match mode {
        DiffMode::Working => Some(DiffScope::Working),
        DiffMode::Staged => Some(DiffScope::Staged),
        DiffMode::Unstaged => Some(DiffScope::Unstaged),
        _ => choice.and_then(|choice| choice.scope.clone()),
    }
}

fn review_location_matches(item: &ReviewFinding, old: Option<u32>, new: Option<u32>) -> bool {
    item.line.is_some() && item.line == match item.side { FindingSide::Old => old, FindingSide::New => new }
}

fn review_file_index(item: &ReviewFinding, files: &[FileDiff]) -> Option<usize> {
    if item.file.is_empty() { return None; }
    let wanted = Path::new(&item.file);
    files.iter().position(|file| file.path == wanted).or_else(|| {
        let mut candidates = files.iter().enumerate().filter(|(_, file)| {
            file.path.ends_with(wanted) || wanted.ends_with(&file.path)
                || (item.side == FindingSide::Old && review_previous_path(file) == Some(wanted))
        });
        let (index, _) = candidates.next()?;
        candidates.next().is_none().then_some(index)
    })
}

fn review_previous_path(file: &FileDiff) -> Option<&Path> {
    file.summary.iter().find_map(|summary| summary.strip_prefix("rename from ").map(Path::new))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::root) enum DiffMode {
    #[default]
    Working,
    Staged,
    Unstaged,
    Turn,
    Branch,
    Commit,
}

impl DiffMode {
    const ALL: [Self; 6] = [Self::Working, Self::Staged, Self::Unstaged, Self::Turn, Self::Branch, Self::Commit];

    fn label(self) -> &'static str {
        match self {
            Self::Working => "作業中",
            Self::Staged => "ステージ",
            Self::Unstaged => "未ステージ",
            Self::Turn => "ターン",
            Self::Branch => "ブランチ",
            Self::Commit => "コミット",
        }
    }

    fn has_choices(self) -> bool {
        matches!(self, Self::Turn | Self::Branch | Self::Commit)
    }
}

#[derive(Clone, PartialEq)]
struct DiffChoice {
    label: String,
    scope: Option<DiffScope>,
    summary: Option<String>,
    turn_index: Option<u32>,
}

struct ScopedDiffResult {
    choices: Vec<DiffChoice>,
    selected: Option<usize>,
    summary: Option<String>,
    files: Result<Vec<FileDiff>, String>,
}

fn load_diff_choices(project: &ProjectDirectory, mode: DiffMode, session: Option<&Session>) -> Result<Vec<DiffChoice>, String> {
    Ok(match mode {
        DiffMode::Turn => {
            let Some(session) = session else { return Ok(Vec::new()); };
            let mut ranges: HashMap<_, _> = checkpoint::turn_diff_ranges_for(session, project).into_iter()
                .map(|range| (range.turn, range)).collect();
            session.turns.iter().rev().map(|turn| {
                if let Some(range) = ranges.remove(&turn.index) {
                    DiffChoice {
                        label: range.label,
                        scope: Some(DiffScope::Turn {
                            turn: range.turn, from_commit: range.from_commit, to_commit: range.to_commit,
                        }),
                        summary: None,
                        turn_index: Some(turn.index),
                    }
                } else {
                    let changes: Vec<_> = turn.items.iter().filter_map(|item| match item {
                        TurnItem::FileChange { path, additions, deletions } => Some(format!("{} +{} -{}",
                            path.file_name().unwrap_or(path.as_os_str()).to_string_lossy(),
                            additions.unwrap_or(0), deletions.unwrap_or(0))),
                        _ => None,
                    }).collect();
                    let summary = (!changes.is_empty())
                        .then(|| format!("このターンの変更 {} 件\n{}", changes.len(), changes.join("\n")));
                    DiffChoice { label: checkpoint::turn_diff_label(turn), scope: None, summary, turn_index: Some(turn.index) }
                }
            }).collect()
        }
        DiffMode::Branch => {
            let Some(branches) = project_git::branches(project)? else { return Ok(Vec::new()); };
            let upstream = branches.current.as_deref().map(|name| project_git::branch_upstream(project, name))
                .transpose()?.flatten();
            let mut choices: Vec<_> = branches.local.into_iter().filter(|name| Some(name) != branches.current.as_ref()).map(|name| {
                (format!("refs/heads/{name}"), name)
            }).collect();
            if let Some(reference) = &upstream {
                if reference.strip_prefix("refs/heads/") != branches.current.as_deref()
                    && !choices.iter().any(|(base, _)| base == reference) {
                    let label = reference.strip_prefix("refs/remotes/").unwrap_or(reference).to_owned();
                    choices.push((reference.clone(), label));
                }
            }
            choices.sort_by_key(|(base, _)| {
                if base == "refs/heads/main" { 0 }
                else if base == "refs/heads/master" { 1 }
                else if Some(base) == upstream.as_ref() { 2 }
                else { 3 }
            });
            choices.into_iter().map(|(base, label)| DiffChoice {
                scope: Some(DiffScope::Branch { base }), label, summary: None, turn_index: None,
            }).collect()
        }
        DiffMode::Commit => git_flow::log(project, 50)?.into_iter().map(|commit| DiffChoice {
            label: format!("{} {}", &commit.sha[..commit.sha.len().min(8)], commit.subject),
            scope: Some(DiffScope::Commit { sha: commit.sha }), summary: None, turn_index: None,
        }).collect(),
        _ => Vec::new(),
    })
}

fn read_scoped_diff(
    project: &ProjectDirectory, mode: DiffMode, session: Option<&Session>,
    previous_choice: Option<DiffChoice>,
) -> ScopedDiffResult {
    let started = Instant::now();
    let result = (|| {
        let mut choices = load_diff_choices(project, mode, session)?;
        let selected = if let Some(previous) = &previous_choice {
            choices.iter().position(|choice| {
                if mode == DiffMode::Turn { choice.turn_index == previous.turn_index } else { choice.scope == previous.scope }
            }).or_else(|| {
                choices.push(previous.clone());
                Some(choices.len() - 1)
            })
        } else {
            (!choices.is_empty()).then_some(0)
        };
        let choice = selected.and_then(|index| choices.get(index));
        let scope = scoped_selection(mode, choice);
        let mut summary = choice.and_then(|choice| choice.summary.clone());
        if let Some(choice) = choice.filter(|choice| choice.scope.is_none()) {
            match project_git::working_diff_summary(project) {
                Ok(working) => {
                    summary = Some(match &choice.summary {
                        Some(summary) => format!("{summary}\n{working}"),
                        None => working,
                    });
                }
                Err(error) => hisyocode_core::dlog::err("project_git.turn_summary", &error),
            }
        }
        if let Some(DiffScope::Branch { base }) = &scope {
            match project_git::branch_diff_counts(project, base) {
                Ok((behind, ahead)) => summary = Some(format!("遅れ {behind} / 先行 {ahead}")),
                Err(error) => hisyocode_core::dlog::err("project_git.branch_counts", &error),
            }
        }
        let files = scope.as_ref().map_or(Ok(Vec::new()), |scope| project_git::load_scoped_diff(project, scope));
        Ok::<_, String>(ScopedDiffResult { choices, selected, summary, files })
    })().unwrap_or_else(|error| ScopedDiffResult {
        selected: previous_choice.as_ref().map(|_| 0),
        choices: previous_choice.into_iter().collect(), summary: None, files: Err(error),
    });
    if let Err(error) = &result.files {
        hisyocode_core::dlog::err("project_git.scoped_diff", error);
    }
    hisyocode_core::dlog::kv("project_git.scoped_diff", &[
        ("mode", mode.label()), ("cwd", &project.cwd.to_string_lossy()),
        ("selected", &format!("{:?}", result.selected)), ("choices", &result.choices.len().to_string()),
        ("files", &result.files.as_ref().map_or(0, Vec::len).to_string()),
        ("ms", &started.elapsed().as_millis().to_string()),
    ]);
    result
}

#[derive(Default)]
struct DiffSearch {
    open: bool,
    query: String,
    hits: Vec<DiffSearchHit>,
    selected: Option<usize>,
    jump_pending: bool,
    reveal: Rc<Cell<bool>>,
}

fn reveal_diff_row(reveal: Rc<Cell<bool>>) -> impl IntoElement {
    gpui::canvas(move |bounds, window, _| {
        if reveal.replace(false) {
            window.request_autoscroll(bounds);
        }
    }, |_, (), _, _| {}).absolute().inset_0()
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::root) struct DiffCommentTarget {
    pub project: ProjectDirectory,
    pub path: PathBuf,
    pub start_line: u32,
    pub end_line: Option<u32>,
    pub side: Option<CommentSide>,
    pub excerpt: Option<String>,
}

pub(in crate::root) struct DiffLineAnchor {
    pub path: PathBuf,
    pub line: u32,
    pub side: CommentSide,
}

fn side_line(line: &project_git::Line, side: CommentSide) -> Option<u32> {
    match side {
        CommentSide::Old => line.old,
        CommentSide::New => line.new,
    }
}

#[derive(Default)]
pub(in crate::root) struct ProjectGit {
    pub(in crate::root) project: Option<ProjectTarget>,
    pub(in crate::root) revision: usize,
    /// コミットやブランチの変更で増える。blame の読み直しに使う。
    pub(in crate::root) content_revision: usize,
    pub(in crate::root) branches: Option<Branches>,
    fresh_primary: Option<(ProjectDirectory, bool)>,
    fresh_primary_loading: Option<ProjectDirectory>,
    last_read: Option<Instant>,
    pub(in crate::root) reading: bool,
    pub(in crate::root) dirty: bool,
    pub(in crate::root) switching: bool,
    pub(in crate::root) picker: bool,
    pub(in crate::root) files_revision: u64,
    pub(in crate::root) files: Latest<Vec<FileDiff>>,
    /// 差分の画面を離れている間は true。前の差分は残し、開いたらすぐ読み直す。
    away: bool,
    watcher: Option<ProjectWatcher>,
    display: HashMap<(PathBuf, bool), FileDisplay>,
    patches: HashMap<PathBuf, UntrackedPatch>,
    loading: HashSet<PathBuf>,
    list: DiffList,
    comment: Option<DiffCommentTarget>,
    comment_anchor: Option<(ProjectDirectory, DiffLineAnchor)>,
    pub(in crate::root) comments_revision: u64,
    pub(in crate::root) flow: GitFlow,
    mode: DiffMode,
    scoped_diff_generation: u64,
    scoped_pending: bool,
    scoped_reading: bool,
    scoped_files: Latest<Vec<FileDiff>>,
    scoped_display: HashMap<(PathBuf, bool), FileDisplay>,
    scoped_summary: Option<String>,
    choices: Option<Vec<DiffChoice>>,
    selected_choice: Option<usize>,
    choice_open: bool,
    turn_session: Option<(SessionId, usize)>,
    search: DiffSearch,
    change_cursor: Option<(usize, usize)>,
    commit: DiffCommit,
    review: DiffReviewState,
    #[cfg(test)]
    review_completion: Option<ReviewCompletion>,
    repo_actions: HashSet<String>,
    staged_count: Option<usize>,
}

const PATCH_PAGE_LINES: usize = 160;
const TRACKED_UNTRACKED_LIMIT: usize = 50;
const SEARCH_UNTRACKED_LIMIT: usize = 50;
const SIDE_WORKING_DIFF_LIMIT: usize = 16 * 1024;

fn side_diff_excerpt<'a>(files: impl IntoIterator<Item = &'a FileDiff>, limit: usize) -> String {
    let mut text = String::new();
    for file in files {
        let remaining = limit - text.len();
        if remaining < 4 { break; }
        if let Ok(excerpt) = diff_review::render_diff_for_review(std::slice::from_ref(file), remaining) {
            text.push_str(&excerpt);
        }
    }
    text
}

pub(in crate::root) fn load_side_working_diff(project: ProjectTarget) -> Result<String, String> {
    let files = match project {
        ProjectTarget::Local(project) => match project_git::load_scoped_diff(&project, &DiffScope::Working) {
            Ok(files) => files,
            Err(error) if error == "Git リポジトリがありません" => return Ok(String::new()),
            Err(error) => return Err(error),
        },
        ProjectTarget::Remote { directory, agent, .. } => {
            let Some(diff) = agent.project_git(&directory, true, &[])?.and_then(|refresh| refresh.diff) else {
                return Ok(String::new());
            };
            let mut files = diff?.files;
            for file in files.iter_mut().filter(|file| file.untracked).take(TRACKED_UNTRACKED_LIMIT) {
                *file = agent.project_patch(&directory, &file.path)?.result?;
            }
            files
        }
    };
    Ok(side_diff_excerpt(&files, SIDE_WORKING_DIFF_LIMIT))
}

/// 現在のページに出る範囲を、ハンクの番号と行で返す。
fn page_slices(file: &FileDiff, page: usize) -> (usize, Vec<(usize, &[project_git::Line])>) {
    let total: usize = file.hunks.iter().map(|hunk| hunk.lines.len()).sum();
    let page = page.min(total.saturating_sub(1) / PATCH_PAGE_LINES);
    let (first, end) = (page * PATCH_PAGE_LINES, (page + 1) * PATCH_PAGE_LINES);
    let mut start = 0;
    let mut slices = Vec::new();
    for (index, hunk) in file.hunks.iter().enumerate() {
        let hunk_start = start;
        start += hunk.lines.len();
        if start <= first {
            continue;
        }
        if hunk_start >= end {
            break;
        }
        slices.push((index, &hunk.lines[first.saturating_sub(hunk_start)..(end - hunk_start).min(hunk.lines.len())]));
    }
    (page, slices)
}

#[derive(Default)]
struct FileDisplay {
    open: bool,
    page: usize,
}

struct DiffList(ListState);

impl Default for DiffList {
    fn default() -> Self {
        Self(ListState::new(0, ListAlignment::Top, px(160.)))
    }
}

impl ProjectGit {
    fn working(&self) -> bool {
        self.mode == DiffMode::Working
    }

    fn can_comment(&self) -> bool {
        matches!(self.mode, DiffMode::Working | DiffMode::Unstaged)
    }

    fn visible_files(&self) -> &Latest<Vec<FileDiff>> {
        if self.working() { &self.files } else { &self.scoped_files }
    }

    fn patch<'a>(&'a self, file: &'a FileDiff) -> Option<Result<&'a FileDiff, &'a String>> {
        if self.working() && file.untracked {
            self.patches.get(&file.path).map(|patch| patch.result.as_ref())
        } else {
            Some(Ok(file))
        }
    }

    fn visible_display(&self) -> &HashMap<(PathBuf, bool), FileDisplay> {
        if self.working() { &self.display } else { &self.scoped_display }
    }

    fn visible_display_mut(&mut self) -> &mut HashMap<(PathBuf, bool), FileDisplay> {
        if self.working() { &mut self.display } else { &mut self.scoped_display }
    }

    fn reset_scope(&mut self) {
        self.review.clear_results();
        self.scoped_diff_generation += 1;
        self.scoped_pending = !self.working();
        self.scoped_reading = false;
        self.scoped_files = Latest::default();
        self.scoped_display.clear();
        self.scoped_summary = None;
        self.search.hits.clear();
        self.search.selected = None;
        self.search.jump_pending = false;
        self.search.reveal.set(false);
        self.change_cursor = None;
        self.list.0.reset(self.visible_files().data.as_ref().map_or(0, Vec::len));
    }

    fn accept_scoped_diff(
        &mut self, project: &ProjectTarget, mode: DiffMode, generation: u64, result: ScopedDiffResult,
    ) -> bool {
        if self.project.as_ref() != Some(project) || self.mode != mode || self.scoped_diff_generation != generation {
            return false;
        }
        self.scoped_reading = false;
        let files = match result.files {
            Ok(files) => files,
            Err(error) => {
                if self.choices.is_none() {
                    self.choices = Some(result.choices);
                    self.selected_choice = result.selected;
                }
                return self.scoped_files.accept(Err(error));
            }
        };
        self.list.update_files(self.scoped_files.data.as_ref(), &files);
        let choice = result.selected.and_then(|index| result.choices.get(index));
        if self.review.scope.is_some() && self.review.scope != scoped_selection(mode, choice) {
            self.review.clear_results();
        }
        let shown = (Some(result.choices), result.selected, result.summary);
        let changed = (&self.choices, &self.selected_choice, &self.scoped_summary) != (&shown.0, &shown.1, &shown.2);
        (self.choices, self.selected_choice, self.scoped_summary) = shown;
        self.scoped_files.accept(Ok(files)) || changed
    }

    fn open(&self, file: &FileDiff, file_count: usize) -> bool {
        self.visible_display().get(&(file.path.clone(), file.untracked)).map_or_else(
            || (!file.untracked || !self.working()) && file_count <= 40 && file.added + file.removed <= PATCH_PAGE_LINES,
            |display| display.open,
        )
    }

    fn clear_diff(&mut self) {
        self.flow.clear();
        self.mode = DiffMode::Working;
        self.choices = None;
        self.selected_choice = None;
        self.choice_open = false;
        self.turn_session = None;
        self.search = DiffSearch::default();
        self.revision += 1;
        self.files_revision += 1;
        self.files = Latest::default();
        self.away = false;
        self.staged_count = None;
        self.watcher = None;
        self.display.clear();
        self.patches.clear();
        self.loading.clear();
        self.reset_scope();
    }

    fn set_files(&mut self, files: Vec<FileDiff>, reload: &mut Vec<PathBuf>) -> bool {
        let untracked: HashSet<_> = files.iter().filter(|file| file.untracked).map(|file| &file.path).collect();
        self.patches.retain(|path, _| untracked.contains(path));
        self.display.retain(|(path, was_untracked), _| !was_untracked || untracked.contains(path));
        reload.retain(|path| untracked.contains(path));
        if self.working() {
            self.list.update_files(self.files.data.as_ref(), &files);
        }
        let changed = self.files.accept(Ok(files));
        self.files_revision += u64::from(changed);
        changed
    }
}

impl DiffList {
    fn update_files(&self, old: Option<&Vec<FileDiff>>, new: &[FileDiff]) {
        let same_file = |a: &FileDiff, b: &FileDiff| a.path == b.path && a.untracked == b.untracked;
        let same_rows = old.is_some_and(|old| {
            old.len() == new.len() && old.iter().zip(new).all(|(a, b)| same_file(a, b))
        });
        if !same_rows {
            let mut top = self.0.logical_scroll_top();
            if let Some(new_index) = old.and_then(|old| old.get(top.item_ix))
                .and_then(|file| new.iter().position(|candidate| same_file(file, candidate))) {
                top.item_ix = new_index;
            }
            let len = new.len();
            self.0.reset(len);
            if len > 0 {
                top.item_ix = top.item_ix.min(len - 1);
                self.0.scroll_to(top);
            }
        }
    }
}

impl RootView {

    fn working_diff_files(&self) -> Option<&[FileDiff]> {
        let project = self.project_git.project.as_ref()?;
        if self.project_target().ok().as_ref() != Some(project) { return None; }
        self.project_git.files.data.as_deref().filter(|_| !self.project_git.away)
    }

    pub(in crate::root) fn working_diff_count(&self) -> Option<usize> {
        self.working_diff_files().map(<[FileDiff]>::len)
    }

    pub(in crate::root) fn working_diff_excerpt(&self) -> Option<String> {
        let files = self.working_diff_files()?;
        let files = files.iter().map(|file| {
            if !file.untracked || !file.hunks.is_empty() { return Some(file); }
            self.project_git.patches.get(&file.path)?.result.as_ref().ok()
        }).collect::<Option<Vec<_>>>()?;
        Some(side_diff_excerpt(files, SIDE_WORKING_DIFF_LIMIT))
    }

    fn ask_about_diff(&mut self, only: Option<(&Path, bool)>) -> Result<(), String> {
        const LIMIT: usize = 12 * 1024;
        let state = &self.project_git;
        let files = state.visible_files().data.as_ref()
            .filter(|files| !files.is_empty()).ok_or("差分を渡せませんでした")?;
        let mut selected = files.iter().filter(|file| {
            only.is_none_or(|(path, untracked)| file.path == path && file.untracked == untracked)
        }).peekable();
        if selected.peek().is_none() { return Err("差分を渡せませんでした".into()); }
        let title = only.map_or_else(|| state.mode.label().to_owned(), |(path, _)| {
            hisyocode_core::project::project_files::relative_label(path)
        });
        let mut missing = Vec::new();
        let mut excerpt = side_diff_excerpt(selected.filter_map(|file| match state.patch(file) {
            Some(Ok(patch)) => Some(patch),
            _ => { missing.push(file.path.clone()); None }
        }), LIMIT);
        if excerpt.len() >= LIMIT || missing.is_empty() {
            self.pass_diff_to_side_session(title, excerpt);
            return Ok(());
        }
        let project = state.project.clone().ok_or("差分を渡せませんでした")?;
        let repo = state.branches.as_ref().map(|branches| branches.root.clone());
        self.manual_command("side.diff", move || {
            for path in missing {
                let patch = match &project {
                    ProjectTarget::Local(project) => {
                        let cwd = repo.as_deref().unwrap_or(&project.cwd);
                        let repo = ProjectDirectory::new(cwd, project.location.clone())?;
                        project_git::untracked_patch(&repo, &path)
                    }
                    ProjectTarget::Remote { directory, agent, .. } => agent.project_patch(directory, &path)?,
                };
                let file = patch.result.map_err(|error| format!("差分を渡せませんでした: {error}"))?;
                excerpt.push_str(&side_diff_excerpt([&file], LIMIT - excerpt.len()));
                if excerpt.len() >= LIMIT.saturating_sub(3) { break; }
            }
            Ok(excerpt)
        }, move |root, excerpt| {
            root.pass_diff_to_side_session(title, excerpt);
            Ok(())
        })
    }

    fn project_diff_visible(&self) -> bool {
        match self.panel_tab() {
            Some(PanelTab::Diff) => true,
            Some(PanelTab::Artifacts) => !self.terminal_remote(),
            _ => false,
        }
    }

    fn sync_diff_project_target(&mut self) {
        let project = self.project_target().ok();
        let primary = if self.new_thread.open { self.primary_project().ok() } else { None };
        let state = &mut self.project_git;
        if state.project != project {
            if let Some(primary) = primary.filter(|primary| state.project.as_ref() == Some(&ProjectTarget::Local(primary.clone()))) {
                if let Some(branches) = &state.branches {
                    state.fresh_primary = Some((primary, branches.has_head));
                }
            }
            state.project = project;
            state.branches = None;
            state.last_read = None;
            state.reading = false;
            state.picker = false;
            state.clear_diff();
            state.flow.set_root(None);
            state.content_revision += 1;
        }
    }

    pub(in crate::root) fn switch_diff_repo(&mut self) {
        let mode = self.project_git.mode;
        let history = self.project_git.flow.history_open;
        self.sync_diff_project_target();
        self.project_git.mode = mode;
        self.project_git.flow.history_open = history;
        self.project_git.reset_scope();
        self.sync_diff_action_owner();
    }

    pub(in crate::root) fn sync_project_git(&mut self, cx: &mut Context<Self>) {
        self.sync_diff_project_target();
        self.sync_fresh_primary_branches(cx);
        self.load_diff_search_patches(cx);
        let project = self.project_git.project.clone();
        let panel_open = self.project_diff_visible();
        let watch_diff = self.side_watches_diff();
        let diff_open = panel_open || watch_diff;
        let busy = self.project_git.branches.as_ref().is_some_and(|branches| self.repo_busy(&branches.root));
        let busy_cwds = self.busy_cwds().collect::<Vec<_>>();
        let selected = self.project_git.branches.as_ref().map(|branches| branches.root.clone());
        self.project_git.flow.note_away(busy_cwds, selected.as_deref());
        let state = &mut self.project_git;
        let Some(project) = project else { return };
        if state.reading || state.switching {
            return;
        }
        if !diff_open && !state.away && !state.files.unread() {
            state.away = true;
            state.watcher = None;
        }
        // パネルを閉じていても、エージェントの実行中とその直後、初めて開いた作業フォルダでは差分を読んで行の持ち主を記録する。
        let tracking = !diff_open && state.branches.as_ref().is_some_and(|branches| {
            busy || state.flow.agent_ran(&branches.root) || !state.flow.is_baselined(&branches.root)
        });
        let with_diff = diff_open || tracking;
        let interval = if diff_open || state.picker { Duration::from_secs(3) } else { Duration::from_secs(10) };
        let timed = state.last_read.is_none_or(|last| last.elapsed() >= interval);
        let wanted = diff_open && (state.away || state.files.unread()
            && (state.last_read.is_none() || state.branches.is_some()));
        if !timed && !wanted && !state.dirty {
            return;
        }
        if panel_open && !state.working() {
            state.scoped_pending = true;
        }
        state.dirty = false;
        state.reading = true;
        let revision = state.revision;
        let repo_root = state.branches.as_ref().map(|branches| branches.root.clone());
        let by_agent = busy || repo_root.as_deref().is_some_and(|root| state.flow.agent_ran(root));
        if with_diff {
            if let Some(root) = &repo_root {
                state.flow.set_agent_prev(root, busy);
            }
        }
        let cached = state.patches.iter().filter(|_| diff_open).map(|(path, patch)| PatchRequest {
            path: path.clone(),
            version: patch.version.clone(),
            open: state.display.get(&(path.clone(), true)).is_some_and(|display| display.open),
        }).collect::<Vec<_>>();
        let mut watcher = state.watcher.take();
        cx.spawn(async move |view, cx| {
            let (refreshed, updated, watcher, flow, tracked, staged_count, status) = cx.background_executor().spawn(async move {
                let started = Instant::now();
                let mut updated = Vec::new();
                let refresh = match &project {
                    ProjectTarget::Local(project) => project_git::refresh(project, with_diff, &cached),
                    ProjectTarget::Remote { directory, agent, .. } => agent.project_git(directory, with_diff, &cached),
                };
                let mut changes = None;
                let refreshed = refresh.inspect_err(|error| {
                    hisyocode_core::dlog::err(if with_diff { "project_git.diff" } else { "project_git.branches" }, error);
                }).map(|refresh| match refresh {
                    Some(refresh) => {
                        changes = refresh.changes;
                        let files = refresh.diff.map(|diff| diff.map(|diff| {
                            if watcher.is_none() && !diff.watch.is_empty() {
                                watcher = ProjectWatcher::new().map_err(|error| {
                                    hisyocode_core::dlog::err("project_git.watch", &error.to_string());
                                }).ok();
                            }
                            if let Some(watcher) = &mut watcher {
                                watcher.sync(diff.watch);
                            }
                            updated = cached.into_iter().zip(diff.patches)
                                .filter(|(_, update)| !matches!(update, PatchUpdate::Unchanged))
                                .collect();
                            hisyocode_core::dlog::kv("project_git.diff", &[
                                ("files", &diff.files.len().to_string()),
                                ("patches", &updated.len().to_string()),
                                ("ms", &started.elapsed().as_millis().to_string()),
                            ]);
                            diff.files
                        }).inspect_err(|err| hisyocode_core::dlog::err("project_git.diff", err)));
                        (Some(refresh.branches), files)
                    }
                    None => (None, None),
                });
                let (flow, staged_count) = match &project {
                    ProjectTarget::Local(project) if diff_open && matches!(refreshed, Ok((Some(_), _))) => std::thread::scope(|scope| {
                        let staged = scope.spawn(|| project_git::staged_file_count(project)
                            .inspect_err(|error| hisyocode_core::dlog::err("project_git.staged_count", error)).ok());
                        let flow = git_flow::state(project)
                            .inspect_err(|error| hisyocode_core::dlog::err("git_flow.state", error)).ok();
                        (flow, staged.join().unwrap())
                    }),
                    _ => (None, None),
                };
                // 同じ git status の結果を、会話の下の Git の表示にも使う。
                let status = match (&project, &refreshed, changes) {
                    (ProjectTarget::Local(project), Ok((Some(branches), _)), Some(changes)) => Some((project.cwd.clone(), GitStatusView {
                        branch: branches.current.clone().filter(|_| branches.has_head),
                        worktree: Some(branches.root.clone()),
                        changes,
                        ahead_behind: match &flow {
                            Some(flow) => flow.upstream.as_ref().map(|_| (flow.behind.into(), flow.ahead.into())),
                            None => checkpoint::ahead_behind(&project.cwd),
                        },
                    })),
                    _ => None,
                };
                // 閉じているパネルでは新規ファイルの本文を開くまで読まないので、記録のために読む。
                let mut tracked = Vec::new();
                if !diff_open {
                    if let (Ok((_, Some(Ok(files)))), Some(root)) = (&refreshed, &repo_root) {
                        for file in files.iter().filter(|file| file.untracked).take(TRACKED_UNTRACKED_LIMIT) {
                            let patch = match &project {
                                ProjectTarget::Local(project) => ProjectDirectory::new(root, project.location.clone())
                                    .map(|repo| project_git::untracked_patch(&repo, &file.path)),
                                ProjectTarget::Remote { directory, agent, .. } => agent.project_patch(directory, &file.path),
                            };
                            if let Ok(UntrackedPatch { result: Ok(file), .. }) = patch {
                                tracked.push(file);
                            }
                        }
                    }
                }
                (refreshed, updated, watcher, flow, tracked, staged_count, status)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let opened = diff_open;
                let watch_diff = root.side_watches_diff();
                let diff_open = root.project_diff_visible() || watch_diff;
                if root.project_git.revision != revision {
                    return;
                }
                let status_changed = status.is_some_and(|(cwd, status)| root.accept_git_status(cwd, status));
                let state = &mut root.project_git;
                state.reading = false;
                let mut changed = state.last_read.replace(Instant::now()).is_none();
                let mut branches_changed = false;
                match refreshed {
                    Ok((branches, files)) => {
                        branches_changed = state.branches != branches;
                        if state.branches.is_some() && state.branches.as_ref().map(|b| &b.root) != branches.as_ref().map(|b| &b.root)
                            || (branches.is_none() && files.is_none() && !state.files.unread())
                        {
                            state.clear_diff();
                        }
                        if branches_changed {
                            state.flow.reload_history();
                            state.content_revision += 1;
                        }
                        state.branches = branches;
                        state.flow.set_root(state.branches.as_ref().map(|branches| branches.root.clone()));
                        changed |= root.accept_working_diff(files, updated, tracked, by_agent, cx);
                        let state = &mut root.project_git;
                        if diff_open {
                            if flow.is_some() && state.flow.state != flow {
                                state.flow.state = flow;
                                changed = true;
                            }
                            if staged_count.is_some() && state.staged_count != staged_count {
                                state.staged_count = staged_count;
                                changed = true;
                            }
                        }
                    }
                    Err(error) if with_diff && diff_open => changed |= state.files.accept(Err(error)),
                    Err(_) => {}
                }
                let state = &mut root.project_git;
                if with_diff {
                    state.watcher = watcher;
                }
                if diff_open && opened {
                    state.away = false;
                }
                changed |= state.review.queued;
                if diff_open {
                    root.sync_scoped_diff(cx);
                }
                if branches_changed || status_changed || (watch_diff && changed) {
                    cx.notify();
                } else if diff_open && changed {
                    root.notify_right_panel(cx);
                }
            });
        }).detach();
    }

    /// 読めた差分を入れ、表示が変わるときだけ true を返す。
    fn accept_working_diff(
        &mut self, files: Option<Result<Vec<FileDiff>, String>>, updated: Vec<(PatchRequest, PatchUpdate)>,
        tracked: Vec<FileDiff>, by_agent: bool, cx: &mut Context<Self>,
    ) -> bool {
        let watch_diff = self.side_watches_diff();
        let diff_open = self.project_diff_visible() || watch_diff;
        let author = self.project_git.branches.as_ref().map_or(Author::Hand, |branches| {
            self.project_git.flow.author(&branches.root, by_agent || self.repo_busy(&branches.root))
        });
        let state = &mut self.project_git;
        let files = match files {
            Some(Ok(files)) => files,
            Some(Err(error)) if diff_open => return state.files.accept(Err(error)),
            _ => return false,
        };
        if let Some(branches) = &state.branches {
            let root = branches.root.clone();
            state.flow.mark_baselined(&root);
            state.flow.settle_away(&root);
        }
        for file in files.iter().filter(|file| !file.untracked).chain(&tracked) {
            state.flow.record(&file.path, file, author);
        }
        if !diff_open {
            return false;
        }
        let initial = state.files.unread();
        let mut changed = false;
        let mut reload = Vec::new();
        for (request, update) in updated {
            let path = request.path;
            if state.patches.get(&path).is_none_or(|patch| patch.version != request.version) {
                continue;
            }
            match update {
                PatchUpdate::Loaded(patch) => {
                    if let Ok(file) = &patch.result {
                        state.flow.record(&path, file, author);
                    }
                    state.patches.insert(path, patch);
                    changed = true;
                }
                PatchUpdate::Invalidated => {
                    state.patches.remove(&path);
                    if state.display.get(&(path.clone(), true)).is_some_and(|display| display.open) {
                        reload.push(path);
                    }
                    changed = true;
                }
                PatchUpdate::Unchanged => {}
            }
        }
        if watch_diff {
            for file in files.iter().filter(|file| file.untracked).take(TRACKED_UNTRACKED_LIMIT) {
                if !state.patches.contains_key(&file.path) && !reload.contains(&file.path) {
                    reload.push(file.path.clone());
                }
            }
        }
        changed |= state.set_files(files, &mut reload);
        if changed && state.working() {
            self.refresh_diff_search();
            if initial { self.jump_to_first_diff_hit(); }
        }
        for path in reload {
            self.load_untracked_patch(path, cx);
        }
        changed
    }

    fn load_diff_search_patches(&mut self, cx: &mut Context<Self>) {
        let state = &self.project_git;
        if !self.diff_search_open() || !state.working() || state.search.query.trim().is_empty() {
            return;
        }
        let Some(files) = &state.files.data else { return; };
        let paths: Vec<_> = files.iter().filter(|file| file.untracked).take(SEARCH_UNTRACKED_LIMIT)
            .filter(|file| !state.patches.contains_key(&file.path) && !state.loading.contains(&file.path))
            .map(|file| file.path.clone()).collect();
        if paths.is_empty() && state.loading.is_empty() {
            self.project_git.search.jump_pending = false;
        }
        for path in paths {
            self.load_untracked_patch(path, cx);
        }
    }

    fn load_untracked_patch(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let state = &mut self.project_git;
        let Some((project, branches)) = state.project.clone().zip(state.branches.as_ref()) else { return };
        let repo_root = branches.root.clone();
        if !state.loading.insert(path.clone()) {
            return;
        }
        let revision = state.revision;
        cx.spawn(async move |view, cx| {
            let (path, patch) = cx.background_executor().spawn(async move {
                let patch = match project {
                    ProjectTarget::Local(project) => ProjectDirectory::new(&repo_root, project.location)
                        .map(|repo| project_git::untracked_patch(&repo, &path)),
                    ProjectTarget::Remote { directory, agent, .. } => agent.project_patch(&directory, &path),
                }.unwrap_or_else(|error| UntrackedPatch { version: String::new(), result: Err(error) });
                (path, patch)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let author = root.project_git.branches.as_ref().map_or(Author::Hand, |branches| {
                    root.project_git.flow.author(&branches.root, root.repo_busy(&branches.root))
                });
                let state = &mut root.project_git;
                if state.revision != revision || !state.loading.remove(&path) {
                    return;
                }
                if let Ok(file) = &patch.result {
                    state.flow.record(&path, file, author);
                }
                let jump = state.review.pending_jump.as_ref().filter(|(_, pending)| *pending == path).map(|(id, _)| *id);
                state.patches.insert(path, patch);
                if state.working() {
                    root.refresh_diff_search();
                    root.jump_to_first_diff_hit();
                }
                if let Some(id) = jump {
                    root.last_error = root.jump_to_review_finding(id, cx).err();
                }
                cx.notify();
            });
        }).detach();
    }

    pub(in crate::root) fn poll_project_git(&mut self) {
        let state = &mut self.project_git;
        state.dirty |= state.watcher.as_ref().is_some_and(ProjectWatcher::take_changes);
    }

}

#[cfg(test)]
mod tests;

/// 起点の表示名。ローカルブランチは名前、コミットは先頭 8 文字。
fn base_label(base: &str) -> &str {
    let name = base.strip_prefix("refs/heads/").unwrap_or(base);
    if name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit()) { &name[..8] } else { name }
}
