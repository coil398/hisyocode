//! Composer branch controls and the working-tree diff panel.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use crate::{theme, ui::{self, ButtonVariant, Icon}};
use gpui::{AnyElement, ClickEvent, Context, ListAlignment, ListState, StyledText, div, list, px, rgb};
use hisyocode_core::checkpoint;
use hisyocode_core::session::{AgentKind, Session, SessionId, TurnItem};
use hisyocode_core::diff_comments::{self, CommentSide, DiffComment};
use hisyocode_core::diff_review::{self, FindingSeverity, FindingSide, ReviewDepth, ReviewFinding};
use hisyocode_core::git_flow;
use hisyocode_core::project_git::{self, Branches, DiffScope, DiffSearchHit, FileDiff, PatchRequest, PatchUpdate, UntrackedPatch};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::threads::ThreadKey;
use hisyocode_core::watch::ProjectWatcher;

use crate::latest::Latest;
use super::{Focus, GitStatusView, RootView, Theme, text_input::{InputField, input_field}, file_preview::Syntax, git_flow_view::{Author, GitFlow}, project_terminal::ProjectTarget, right_panel::PanelTab, toolbar_button};

pub(super) const DISCARD_CONFIRM: &str = "diff.discard";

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

pub(super) struct DiffReviewBatch {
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
    hisyocode_core::titles::TitleCli.complete_with_fast_model(home, agent, location, account, prompt, seconds, limit, fast_model)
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
pub(super) enum DiffMode {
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
pub(super) struct DiffCommentTarget {
    pub project: ProjectDirectory,
    pub path: PathBuf,
    pub start_line: u32,
    pub end_line: Option<u32>,
    pub side: Option<CommentSide>,
    pub excerpt: Option<String>,
}

pub(super) struct DiffLineAnchor {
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
pub(super) struct ProjectGit {
    pub(super) project: Option<ProjectTarget>,
    pub(super) revision: usize,
    /// コミットやブランチの変更で増える。blame の読み直しに使う。
    pub(super) content_revision: usize,
    pub(super) branches: Option<Branches>,
    fresh_primary: Option<(ProjectDirectory, bool)>,
    fresh_primary_loading: Option<ProjectDirectory>,
    last_read: Option<Instant>,
    pub(super) reading: bool,
    pub(super) dirty: bool,
    pub(super) switching: bool,
    pub(super) picker: bool,
    pub(super) files_revision: u64,
    pub(super) files: Latest<Vec<FileDiff>>,
    /// 差分の画面を離れている間は true。前の差分は残し、開いたらすぐ読み直す。
    away: bool,
    watcher: Option<ProjectWatcher>,
    display: HashMap<(PathBuf, bool), FileDisplay>,
    patches: HashMap<PathBuf, UntrackedPatch>,
    loading: HashSet<PathBuf>,
    list: DiffList,
    comment: Option<DiffCommentTarget>,
    comment_anchor: Option<(ProjectDirectory, DiffLineAnchor)>,
    pub(super) comments_revision: u64,
    pub(super) flow: GitFlow,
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

pub(super) fn load_side_working_diff(project: ProjectTarget) -> Result<String, String> {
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
    fn sync_diff_review_owner(&mut self) {
        let owner = self.diff_action_owner();
        let reviewer = if !self.project_git.review.reviewer_chosen {
            let agent = if self.new_thread.open {
                self.composer_provider().map(|id| match id.as_str() {
                    "claude" => AgentKind::Claude,
                    "codex" => AgentKind::Codex,
                    _ => AgentKind::Other(id.0),
                })
            } else {
                self.list.selected_session().map(|session| session.agent.clone())
            };
            Some(diff_review::default_reviewer(agent.as_ref()))
        } else { None };
        let review = &mut self.project_git.review;
        if review.owner != owner {
            review.clear_results();
            review.owner = owner;
        }
        if let Some(reviewer) = reviewer {
            review.reviewer = reviewer;
        }
    }

    pub(super) fn open_diff_review(&mut self, run: bool, depth: Option<ReviewDepth>) -> Result<(), String> {
        self.terminal_project()?;
        self.sync_diff_project_target();
        self.sync_diff_review_owner();
        self.show_panel_tab(PanelTab::Diff);
        self.project_git.flow.history_open = false;
        self.palette.close();
        let review = &mut self.project_git.review;
        review.open = true;
        if !review.running {
            if let Some(depth) = depth { review.depth = depth; }
            review.queued |= run;
        }
        Ok(())
    }

    fn review_available(&self) -> bool {
        self.project_git.branches.is_some() && matches!(self.project_git.project, Some(ProjectTarget::Local(_)))
    }

    fn review_choice(&self) -> Option<&DiffChoice> {
        let state = &self.project_git;
        state.selected_choice.and_then(|index| state.choices.as_ref()?.get(index))
    }

    fn review_scope_label(&self) -> String {
        let mode = self.project_git.mode.label();
        self.review_choice().map_or_else(|| mode.to_owned(), |choice| format!("{mode} {}", choice.label))
    }

    pub(super) fn sync_diff_review(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        let complete = self.project_git.review_completion.unwrap_or(complete_review);
        #[cfg(not(test))]
        let complete = complete_review;
        if !self.project_git.review.open && self.project_git.review.owner.is_none() {
            return;
        }
        self.sync_diff_review_owner();
        let state = &self.project_git;
        if !state.review.queued || state.review.running {
            return;
        }
        if state.reading && state.branches.is_none()
            || state.mode.has_choices() && (state.scoped_pending || state.scoped_reading)
            || state.branches.is_none() && state.last_read.is_none()
        {
            return;
        }
        let Some(owner) = state.review.owner.clone() else { return; };
        let mode = state.mode;
        let scope = scoped_selection(mode, self.review_choice());
        let scope_label = self.review_scope_label();
        let repo = state.branches.as_ref()
            .ok_or_else(|| "Git リポジトリがありません".to_owned())
            .and_then(|branches| ProjectDirectory::new(&branches.root, owner.project.location.clone()));
        let prepared = repo.and_then(|repo| scope.map(|scope| (repo, scope))
            .ok_or_else(|| "レビュー対象の差分がありません".to_owned()));
        let (repo, scope) = match prepared {
            Ok(pair) => pair,
            Err(error) => {
                self.project_git.review.queued = false;
                self.last_error = Some(error);
                cx.notify();
                return;
            }
        };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let session = self.list.selected_session().filter(|session| owner.thread.as_ref() == Some(&ThreadKey::of(session)));
        let conversation = session.map(hisyocode_core::generate::conversation_excerpt);
        let review = &mut self.project_git.review;
        let reviewer = review.reviewer.clone();
        let session_id = session.filter(|session| session.agent == reviewer).map(|session| session.id.0.clone());
        let fresh_account = self.new_thread.open && self.new_thread.provider.as_ref()
            .is_some_and(|provider| provider.as_str() == reviewer.runtime_name());
        let account = fresh_account.then(|| self.new_thread.account_profile.clone()).flatten();
        let depth = review.depth;
        let seconds = match depth { ReviewDepth::Standard => 120, ReviewDepth::Deep => 180 };
        review.clear_results();
        review.running = true;
        review.scope_label = scope_label.clone();
        review.scope = Some(scope.clone());
        let generation = review.generation;
        self.last_error = None;
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move {
                let started = Instant::now();
                hisyocode_core::dlog::kv("diff.review.started", &[
                    ("generation", &generation.to_string()), ("cwd", &repo.cwd.to_string_lossy()),
                    ("mode", mode.label()), ("reviewer", reviewer.runtime_name()), ("depth", depth.label()),
                ]);
                let result = (|| {
                    let files = project_git::load_scoped_diff(&repo, &scope)?;
                    let diff = diff_review::render_diff_for_review(&files, diff_review::DIFF_LIMIT)?;
                    hisyocode_core::dlog::kv("diff.review.input", &[
                        ("generation", &generation.to_string()), ("files", &files.len().to_string()),
                        ("bytes", &diff.len().to_string()),
                    ]);
                    let account = session_id.and_then(|id| hisyocode_core::event_replay::load_meta(&home, &id))
                        .and_then(|meta| meta.account_profile).or(account);
                    let prompt = diff_review::review_prompt(&scope_label, depth, &diff, conversation.as_deref());
                    let output = complete(&home, &reviewer, &repo.location, account.as_deref(), &prompt, seconds, 32 * 1024, depth == ReviewDepth::Standard)
                        .map_err(|reason| {
                            hisyocode_core::dlog::err("diff.review.cli", reason);
                            "AI レビューを実行できませんでした".to_owned()
                        })?;
                    diff_review::parse_findings(&output)
                })();
                hisyocode_core::dlog::kv("diff.review.finished", &[
                    ("generation", &generation.to_string()), ("ms", &started.elapsed().as_millis().to_string()),
                    ("result", result.as_ref().map_or_else(|error| error.as_str(), |_| "ok")),
                    ("findings", &result.as_ref().map_or(0, Vec::len).to_string()),
                ]);
                result
            }).await;
            let _ = view.update(cx, |root, cx| {
                root.finish_diff_review(&owner, generation, result);
                cx.notify();
            });
        }).detach();
    }

    fn finish_diff_review(&mut self, owner: &DiffActionOwner, generation: u64, result: Result<Vec<ReviewFinding>, String>) {
        if self.diff_action_owner().as_ref() != Some(owner) || !self.project_git.review.matches(generation, Some(owner)) {
            return;
        }
        let review = &mut self.project_git.review;
        review.running = false;
        match result {
            Ok(items) => review.apply_findings(items),
            Err(error) => self.last_error = Some(error),
        }
    }

    fn review_fix_request(&mut self) -> Result<(DiffReviewBatch, String), String> {
        self.sync_diff_review_owner();
        let review = &self.project_git.review;
        let owner = review.owner.clone().ok_or("レビュー指摘を選んでください")?;
        let ids = review.selected_ids.clone();
        let items = review.findings.iter().filter(|item| ids.contains(&item.id)).collect::<Vec<_>>();
        let text = diff_review::format_fix_request(&items, &review.scope_label).ok_or("レビュー指摘を選んでください")?;
        Ok((DiffReviewBatch { owner, generation: review.generation, ids }, text))
    }

    fn insert_diff_review(&mut self) -> Result<(), String> {
        let (_, text) = self.review_fix_request()?;
        self.insert_diff_prompt(text, "レビュー指摘を入力欄へ入れました");
        Ok(())
    }

    fn send_diff_review(&mut self) -> Result<(), String> {
        let (batch, text) = self.review_fix_request()?;
        self.send_diff_prompt(super::DiffPromptBatch::Review(batch), text)
    }

    pub(super) fn carry_diff_review_to_started_thread(&mut self, batch: &mut DiffReviewBatch) {
        let Some(owner) = self.diff_action_owner().filter(|owner| owner.project == batch.owner.project) else { return; };
        let review = &mut self.project_git.review;
        if review.matches(batch.generation, Some(&batch.owner)) {
            review.owner = Some(owner.clone());
            batch.owner = owner;
        }
    }

    pub(super) fn complete_diff_review_send(&mut self, batch: DiffReviewBatch) {
        batch.log_result("sent");
        if self.diff_action_owner().as_ref() != Some(&batch.owner)
            || !self.project_git.review.matches(batch.generation, Some(&batch.owner)) {
            return;
        }
        let review = &mut self.project_git.review;
        review.selected_ids.retain(|id| !batch.ids.contains(id));
        self.fill.note(format!("レビュー指摘 {} 件を送信しました", batch.ids.len()));
        review.sent_ids.extend(batch.ids);
    }

    fn jump_to_review_finding(&mut self, id: usize, cx: &mut Context<Self>) -> Result<(), String> {
        self.sync_diff_review_owner();
        let state = &mut self.project_git;
        let Some(item) = state.review.findings.iter().find(|item| item.id == id).cloned() else { return Ok(()); };
        state.review.active_finding = Some(id);
        state.review.pending_jump = None;
        state.review.reveal.set(false);
        if item.file.is_empty() { return Ok(()); }
        let state = &self.project_git;
        let files = state.visible_files().data.as_ref();
        let matched = files.and_then(|files| review_file_index(&item, files).map(|index| (index, &files[index])));
        let path = matched.map_or_else(|| PathBuf::from(&item.file), |(_, file)| file.path.clone());
        if let Some((file_index, file)) = matched.filter(|_| item.line.is_some()) {
            if state.working() && file.untracked && state.patch(file).is_none() {
                self.project_git.review.pending_jump = Some((id, path.clone()));
                self.load_untracked_patch(path, cx);
                return Ok(());
            }
            if let Some(Ok(patch)) = state.patch(file) {
                let filtered = self.fill.prefs.diff_ignore_whitespace.then(|| project_git::ignore_whitespace(patch));
                let patch = filtered.as_ref().unwrap_or(patch);
                let location = patch.hunks.iter().enumerate().find_map(|(hunk, value)| {
                    value.lines.iter().position(|line| review_location_matches(&item, line.old, line.new))
                        .map(|line| (hunk, line))
                });
                if let Some((hunk, line)) = location {
                    if let Some((key, page, offset)) = self.diff_row_position(file_index, hunk, line) {
                        let state = &mut self.project_git;
                        state.review.reveal.set(true);
                        state.visible_display_mut().insert(key, FileDisplay { open: true, page });
                        state.list.0.scroll_to(gpui::ListOffset { item_ix: file_index, offset_in_item: offset });
                        return Ok(());
                    }
                }
            }
        }
        let path = if item.side == FindingSide::Old {
            matched.and_then(|(_, file)| review_previous_path(file)).map(Path::to_path_buf).unwrap_or(path)
        } else { path };
        if path.as_os_str().is_empty() || path.components().any(|part| !matches!(part, std::path::Component::Normal(_)))
            || path.to_string_lossy().contains(':') {
            return Err("指摘のファイルを開けませんでした".into());
        }
        let owner = state.review.owner.as_ref().ok_or("作業フォルダがありません")?;
        let root = &state.branches.as_ref().ok_or("Git リポジトリがありません")?.root;
        let repo = ProjectDirectory::new(root, owner.project.location.clone())?;
        let scope = state.review.scope.clone().ok_or("差分がありません")?;
        self.load_diff_review_file_view(repo, scope, path, item.side, item.line.map(|line| line as usize));
        Ok(())
    }
}

impl DiffReviewBatch {
    pub(super) fn log_result(&self, result: &str) {
        hisyocode_core::dlog::kv("diff.review.send", &[
            ("generation", &self.generation.to_string()), ("cwd", &self.owner.project.cwd.to_string_lossy()),
            ("count", &self.ids.len().to_string()), ("result", result),
        ]);
    }
}

impl RootView {

    fn diff_action_owner(&self) -> Option<DiffActionOwner> {
        let project = self.terminal_project().ok()?;
        Some(DiffActionOwner { project, thread: self.displayed_key(), selection: self.selection_revision })
    }

    fn sync_diff_action_owner(&mut self) {
        let owner = self.diff_action_owner();
        if self.project_git.commit.owner != owner {
            self.close_diff_discard();
            if self.focus == Focus::CommitMessage { self.focus_composer(); }
            self.reset_commit_input();
            let generation = self.project_git.commit.generation + 1;
            self.project_git.commit = DiffCommit { owner, generation, ..DiffCommit::default() };
        }
    }

    pub(super) fn close_diff_discard(&mut self) {
        if self.pending_confirm.as_ref().is_some_and(|pending| pending.command == DISCARD_CONFIRM) {
            self.pending_confirm = None;
        }
        self.project_git.commit.discard = None;
    }

    fn editable_diff_repo(&self) -> bool {
        self.project_git.branches.is_some() && matches!(self.project_git.project, Some(ProjectTarget::Local(_)))
            && !self.terminal_remote() && !self.archived_worktree_in_panel()
    }

    fn diff_action_available(&self) -> bool {
        let busy = self.diff_action_owner().is_some_and(|owner| self.project_git.repo_actions.contains(&owner.project.key()));
        self.editable_diff_repo() && !busy && !self.project_git.commit.running && self.project_git.commit.queued.is_none()
            && !self.project_git.switching
    }

    pub(super) fn commit_message_open(&self) -> bool {
        self.panel_tab() == Some(PanelTab::Diff) && self.editable_diff_repo() && self.project_git.commit.open
    }

    pub(super) fn commit_message(&self) -> &str {
        &self.project_git.commit.message
    }

    pub(super) fn set_commit_message(&mut self, text: String) {
        self.project_git.commit.message = text;
    }

    pub(super) fn open_diff_commit(&mut self, draft: bool) -> Result<(), String> {
        self.sync_diff_project_target();
        self.sync_diff_action_owner();
        if self.terminal_remote() || self.archived_worktree_in_panel() || self.project_git.commit.owner.is_none()
            || (self.project_git.last_read.is_some() && self.project_git.branches.is_none())
        {
            return Err("Git リポジトリがありません".into());
        }
        self.show_panel_tab(PanelTab::Diff);
        self.project_git.commit.open = true;
        self.focus = Focus::CommitMessage;
        if draft && !self.project_git.commit.running && !self.project_git.switching && self.project_git.commit.queued.is_none() {
            self.project_git.commit.queued = Some(DiffAction::Draft);
        }
        Ok(())
    }

    fn diff_edits(&self, hunk: bool) -> &'static [DiffEdit] {
        if !self.editable_diff_repo() || self.project_git.flow.history_open {
            return &[];
        }
        match self.project_git.mode {
            DiffMode::Staged if !hunk || !self.fill.prefs.diff_ignore_whitespace => &[DiffEdit::Unstage],
            DiffMode::Unstaged if !hunk || !self.fill.prefs.diff_ignore_whitespace => &[DiffEdit::Stage, DiffEdit::Discard],
            DiffMode::Working if !hunk => &[DiffEdit::Stage, DiffEdit::Discard],
            _ => &[],
        }
    }

    fn queue_diff_edit(&mut self, edit: DiffEdit, index: usize, path: &Path, hunk: Option<usize>) {
        self.sync_diff_project_target();
        self.sync_diff_action_owner();
        if !self.diff_action_available() || !self.diff_edits(hunk.is_some()).contains(&edit) {
            return;
        }
        let Some(file) = self.project_git.visible_files().data.as_ref()
            .and_then(|files| files.get(index)).filter(|file| file.path == path) else { return; };
        let target = if let Some(index) = hunk {
            if !project_git::can_apply_hunk(file, index) { return; }
            EditTarget::Hunk(file.clone(), index)
        } else {
            EditTarget::File(file.path.clone(), file.untracked)
        };
        if edit == DiffEdit::Discard {
            let mut detail = hisyocode_core::project_files::relative_label(path);
            if let EditTarget::Hunk(file, index) = &target {
                detail.push('\n');
                detail.push_str(&file.hunks[*index].header);
            }
            detail.push_str(if matches!(&target, EditTarget::File(_, true)) {
                "\n\n未追跡ファイルを削除します。元に戻せません。"
            } else {
                "\n\n未ステージの変更を破棄します。元に戻せません。"
            });
            self.project_git.commit.discard = Some(target);
            self.pending_confirm = Some(super::PendingConfirm {
                command: DISCARD_CONFIRM.into(),
                title: "変更の破棄".into(),
                detail,
                thread_keys: Vec::new(),
            });
        } else {
            self.project_git.commit.queued = Some(DiffAction::Edit(edit, target));
        }
    }

    pub(super) fn confirm_diff_discard(&mut self) -> Result<(), String> {
        self.sync_diff_action_owner();
        let target = self.project_git.commit.discard.take().ok_or("取り消す変更がありません")?;
        self.project_git.commit.queued = Some(DiffAction::Edit(DiffEdit::Discard, target));
        Ok(())
    }

    pub(super) fn sync_diff_actions(&mut self, cx: &mut Context<Self>) {
        self.sync_diff_action_owner();
        if self.focus == Focus::CommitMessage && !self.commit_message_open() && self.panel_tab() != Some(PanelTab::Diff) {
            self.focus_composer();
        }
        let state = &mut self.project_git.commit;
        let Some(owner) = state.owner.clone() else { return; };
        let Some(action) = state.queued.take() else { return; };
        let draft = matches!(action, DiffAction::Draft);
        let commit = matches!(action, DiffAction::Commit { .. });
        state.running = true;
        state.drafting = draft;
        let generation = state.generation;
        let original = state.message.clone();
        let message = original.clone();
        let project = owner.project.clone();
        let home = self.term_base.clone();
        let session = draft.then(|| self.displayed_key().and_then(|key| {
            let index = self.list.index_of(&key)?;
            if self.list.selected == Some(index) { self.list.selected_session().cloned() }
            else { self.list.sessions.get(index).cloned() }
        })).flatten();
        let selected_provider = self.live.selected_provider_id().map(|provider| provider.0);
        let draft_agent = session.as_ref().map(|session| session.agent.clone()).filter(hisyocode_core::titles::supported)
            .unwrap_or_else(|| match selected_provider.as_deref() {
                Some("codex") => hisyocode_core::session::AgentKind::Codex,
                Some("claude") => hisyocode_core::session::AgentKind::Claude,
                Some("cursor") => hisyocode_core::session::AgentKind::Cursor,
                Some("grok") => hisyocode_core::session::AgentKind::Grok,
                Some("opencode") => hisyocode_core::session::AgentKind::OpenCode,
                Some("devin") => hisyocode_core::session::AgentKind::Devin,
                Some("deepseek") => hisyocode_core::session::AgentKind::DeepSeek,
                Some("sakana") => hisyocode_core::session::AgentKind::Sakana,
                Some(provider) => hisyocode_core::session::AgentKind::Other(provider.to_owned()),
                None => hisyocode_core::session::AgentKind::Claude,
            });
        let active_project = owner.project.key();
        if !draft { self.project_git.repo_actions.insert(active_project.clone()); }
        self.last_error = None;
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move {
                let _span = hisyocode_core::dlog::slow(match &action {
                    DiffAction::Edit(DiffEdit::Stage, _) => "project_git.stage",
                    DiffAction::Edit(DiffEdit::Unstage, _) => "project_git.unstage",
                    DiffAction::Edit(DiffEdit::Discard, _) => "project_git.discard",
                    DiffAction::Draft => "project_git.commit_draft",
                    DiffAction::Commit { push: false } => "project_git.commit",
                    DiffAction::Commit { push: true } => "project_git.commit_and_push",
                    DiffAction::Push => "project_git.push",
                });
                match action {
                    DiffAction::Edit(edit, target) => target.apply(&project, edit)
                        .map(|()| match edit {
                            DiffEdit::Stage => "ステージしました",
                            DiffEdit::Unstage => "ステージを解除しました",
                            DiffEdit::Discard => "変更を取り消しました",
                        }.into())
                        .map_err(|err| {
                            let message = match edit {
                                DiffEdit::Stage => "ステージできませんでした",
                                DiffEdit::Unstage => "ステージを解除できませんでした",
                                DiffEdit::Discard => "変更を取り消せませんでした",
                            };
                            format!("{message}: {err}")
                        }),
                    DiffAction::Draft => {
                        let context = project_git::staged_commit_context(&project)?;
                        let home = home.ok_or("文案を作成できませんでした")?;
                        let session = session.as_ref();
                        let agent = &draft_agent;
                        let account = session.and_then(|session| hisyocode_core::event_replay::load_meta(&home, &session.id.0))
                            .and_then(|meta| meta.account_profile);
                        let conversation = session.map(hisyocode_core::generate::conversation_excerpt).unwrap_or_default();
                        let prompt = hisyocode_core::generate::commit_draft_prompt(&context.stat, &context.diff, &conversation);
                        let output = hisyocode_core::titles::TitleCli
                            .complete(&home, &agent, &project.location, account.as_deref(), &prompt, 90, 16 * 1024)
                            .map_err(|_| "文案を作成できませんでした".to_owned())?;
                        hisyocode_core::generate::parse_commit_draft(&output).ok_or_else(|| "文案を作成できませんでした".into())
                    }
                    DiffAction::Commit { push: false } => project_git::commit_staged(&project, &message),
                    DiffAction::Commit { push: true } => project_git::commit_and_push(&project, &message),
                    DiffAction::Push => git_flow::push_current(&project).map(|()| "push しました".into())
                        .map_err(|err| format!("push できませんでした: {err}")),
                }
            }).await;
            let _ = view.update(cx, |root, cx| {
                root.finish_diff_action(&owner, generation, &original, draft, commit, result);
                cx.notify();
            });
        }).detach();
    }

    fn finish_diff_action(
        &mut self, owner: &DiffActionOwner, generation: u64, original: &str, draft: bool, commit: bool, result: Result<String, String>,
    ) {
        let current = self.diff_action_owner();
        let committed = commit && (result.is_ok() || result.as_ref().is_err_and(|err| err.starts_with(project_git::COMMITTED_PUSH_FAILED)));
        self.project_git.repo_actions.remove(&owner.project.key());
        if !draft && current.as_ref().is_some_and(|current| current.project == owner.project) {
            let state = &mut self.project_git;
            state.revision += 1;
            state.reading = false;
            state.dirty = true;
            state.scoped_diff_generation += 1;
            state.scoped_reading = false;
            state.scoped_pending = !state.working();
            state.flow.reload_history();
            if committed { state.content_revision += 1; }
        }
        if draft && (current.as_ref() != Some(owner) || self.project_git.commit.generation != generation) {
            return;
        }
        if current.as_ref() == Some(owner) && self.project_git.commit.generation == generation {
            self.project_git.commit.running = false;
            self.project_git.commit.drafting = false;
        }
        let unchanged = self.commit_message() == original
            && !(self.input_target() == Some(InputField::CommitMessage) && self.is_composing());
        if committed && current.as_ref() == Some(owner) && self.project_git.commit.generation == generation {
            self.reset_commit_input();
            self.set_commit_message(String::new());
        }
        match result {
            Ok(text) if draft => {
                if unchanged {
                    let caret = text.len();
                    self.commit_input(InputField::CommitMessage, text, caret);
                    self.fill.note("文案を作成しました");
                }
            }
            Ok(text) => self.fill.note(text),
            Err(error) => self.last_error = Some(error),
        }
    }

    fn working_diff_files(&self) -> Option<&[FileDiff]> {
        let project = self.project_git.project.as_ref()?;
        if self.project_target().ok().as_ref() != Some(project) { return None; }
        self.project_git.files.data.as_deref().filter(|_| !self.project_git.away)
    }

    pub(super) fn working_diff_count(&self) -> Option<usize> {
        self.working_diff_files().map(<[FileDiff]>::len)
    }

    pub(super) fn working_diff_excerpt(&self) -> Option<String> {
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
            hisyocode_core::project_files::relative_label(path)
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

    pub(super) fn switch_diff_repo(&mut self) {
        let mode = self.project_git.mode;
        let history = self.project_git.flow.history_open;
        self.sync_diff_project_target();
        self.project_git.mode = mode;
        self.project_git.flow.history_open = history;
        self.project_git.reset_scope();
        self.sync_diff_action_owner();
    }

    pub(super) fn sync_project_git(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn poll_project_git(&mut self) {
        let state = &mut self.project_git;
        state.dirty |= state.watcher.as_ref().is_some_and(ProjectWatcher::take_changes);
    }

    fn sync_fresh_primary_branches(&mut self, cx: &mut Context<Self>) {
        if !self.new_thread.open { return; }
        let Ok(primary) = self.primary_project() else { return; };
        let state = &mut self.project_git;
        if state.project.as_ref() == Some(&ProjectTarget::Local(primary.clone()))
            || state.fresh_primary.as_ref().is_some_and(|(project, _)| project == &primary)
            || state.fresh_primary_loading.as_ref() == Some(&primary)
        {
            return;
        }
        state.fresh_primary_loading = Some(primary.clone());
        cx.spawn(async move |view, cx| {
            let project = primary.clone();
            let branches = cx.background_executor().spawn(async move {
                project_git::branches(&project).inspect_err(|error| {
                    hisyocode_core::dlog::err("project_git.primary_branches", error);
                }).ok().flatten()
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.project_git;
                if state.fresh_primary_loading.as_ref() == Some(&primary) {
                    state.fresh_primary_loading = None;
                    state.fresh_primary = Some((primary, branches.is_some_and(|branches| branches.has_head)));
                    cx.notify();
                }
            });
        }).detach();
    }

    pub(super) fn fresh_worktree(&self) -> bool {
        if !self.new_thread.worktree.unwrap_or_else(|| self.resolved_features().auto_worktree) {
            return false;
        }
        let Ok(primary) = self.primary_project() else { return false; };
        let state = &self.project_git;
        if state.project.as_ref() == Some(&ProjectTarget::Local(primary.clone())) {
            state.branches.as_ref().map(|branches| branches.has_head)
        } else {
            None
        }.or_else(|| state.fresh_primary.as_ref().filter(|(project, _)| project == &primary).map(|(_, has_head)| *has_head))
            .unwrap_or(false)
    }

    fn choosing_worktree_branch(&self) -> bool {
        self.new_thread.open && self.primary_project() == self.terminal_project() && self.fresh_worktree()
    }

    fn change_branch(&mut self, name: String, create: bool) -> Result<(), String> {
        self.project_git.picker = false;
        if self.choosing_worktree_branch() {
            if create {
                // git validates the new name when starting the worktree.
                self.new_thread.worktree_branch = Some(name);
            } else {
                self.new_thread.worktree_base = Some(format!("refs/heads/{name}"));
            }
            return Ok(());
        }
        let project = self.project_target()?;
        if self.project_git.project.as_ref() != Some(&project) {
            return Err("作業場所が変わった".into());
        }
        let repo = self.project_git.branches.as_ref().ok_or("Git リポジトリがない")?;
        let root = repo.root.clone();
        match project {
            ProjectTarget::Local(project) => {
                let target = project.clone();
                self.queue_branch_switch(&project, &root, move || project_git::switch(&target, &name, create))
            }
            ProjectTarget::Remote { directory, agent, .. } => {
                self.submit_branch_switch(move || agent.switch_branch(&directory, &name, create))
            }
        }
    }

    pub(super) fn queue_branch_switch(
        &mut self,
        project: &ProjectDirectory,
        repo_root: &Path,
        switch: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.list.sessions.iter().any(|session| {
            let status = self.live.thread_info(&session.id.0).map(|info| info.status);
            let busy = if let Some(status) = status {
                matches!(status, hisyocode_core::agent::SessionStatus::Running | hisyocode_core::agent::SessionStatus::WaitingApproval)
            } else {
                session.turns.last().is_some_and(|turn| matches!(turn.status,
                    hisyocode_core::session::TurnStatus::Running | hisyocode_core::session::TurnStatus::WaitingApproval))
            };
            busy && ProjectDirectory::new(session.cwd.as_deref().unwrap_or(Path::new("")),
                self.live.session_location(session)).is_ok_and(|dir| {
                    dir.cwd.starts_with(repo_root)
                        && (dir.location == project.location || cfg!(unix))
                })
        }) {
            return Err("この作業場所でスレッドが実行中".into());
        }
        self.submit_branch_switch(switch)
    }

    fn submit_branch_switch(
        &mut self,
        switch: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        self.queue_remote(move || {
            let result = switch();
            Ok(Box::new(move |root| {
                root.project_git.switching = false;
                root.project_git.dirty = true;
                result
            }))
        })?;
        self.project_git.switching = true;
        Ok(())
    }

    /// 入力したリモートブランチかコミットを worktree の起点にする。
    pub(super) fn set_worktree_base(&mut self) -> Result<(), String> {
        let project = self.primary_project()?;
        let base = hisyocode_core::github::resolve_start(&project, &self.palette_query())?;
        self.new_thread.worktree_base = Some(base);
        self.palette.close();
        Ok(())
    }

    pub(super) fn create_branch(&mut self) -> Result<(), String> {
        let name = self.palette_query();
        if name.is_empty() {
            return Err("ブランチ名を入力してください".into());
        }
        self.change_branch(name, true)
    }

    pub(super) fn render_fresh_git_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(branches) = &self.project_git.branches else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let worktree = self.choosing_worktree_branch();
        let current = branches.current.as_deref().unwrap_or("detached HEAD");
        let branch = if worktree {
            self.new_thread.worktree_base.as_deref().map_or(current, base_label)
        } else {
            current
        };
        let label = if self.project_git.switching { "切り替え中…" } else { branch };
        div().id("fresh-git-controls").flex().items_center().gap_1()
            .min_w_0().text_size(crate::theme::TEXT_XS)
            .child(div().relative().min_w_0()
                .child(toolbar_button("composer-branch", label, "ブランチを選ぶ", theme)
                    .debug_selector(|| "composer-branch".into())
                    .child(crate::ui::icon(crate::ui::Icon::ChevronDown, px(12.), theme.fg[1]))
                    .max_w(px(220.)).on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.focus_composer();
                        root.project_git.picker = !root.project_git.picker;
                        cx.notify();
                    })))
                .when(self.project_git.picker, |row| {
                    row.child(
                        div().absolute().top_0().left_0().child(
                            gpui::deferred(
                                gpui::anchored()
                                    .anchor(gpui::Corner::BottomLeft)
                                    .offset(gpui::point(px(0.), px(-6.)))
                                    .snap_to_window_with_margin(px(8.))
                                    .child(self.render_branch_picker(branches, branch, cx)),
                            )
                            .with_priority(crate::theme::Z_POPOVER),
                        ),
                    )
                }))
            .when(branches.changed > 0, |row| row.child(div().id("branch-change-count").flex_shrink_0()
                .text_color(rgb(theme.fg[1])).child(format!("変更 {} 件", branches.changed))))
            .when(self.new_thread.open && !self.terminal_remote() && self.primary_project() == self.terminal_project() && branches.has_head, |row| row
                .child({
                    let modes = crate::ui::segment_control("workspace-mode", theme);
                    modes.row([("この場所で", false), ("新しい worktree", true)].map(|(label, mode)| {
                        modes.item(("workspace-mode", usize::from(mode)), label, mode == worktree, true)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.new_thread.worktree = Some(mode);
                                root.project_git.picker = false;
                                cx.notify();
                            }))
                    }))
                }))
            .when_some(self.new_thread.worktree_branch.as_ref().filter(|_| worktree), |row, name| {
                row.child(crate::theme::single_line(name.clone()).text_color(rgb(theme.fg[1])))
            })
            .into_any_element()
    }

    pub(super) fn render_branch_picker(
        &self,
        branches: &Branches,
        current: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        crate::ui::popover_surface(theme)
            .id("branch-picker")
            .debug_selector(|| "branch-picker".into())
            .w(theme::MENU_W_MIN)
            .p(theme::SP_1)
            .child(div().id("branch-options").max_h(px(210.)).overflow_y_scroll()
                .children(branches.local.iter().enumerate().map(|(i, name)| {
                    let name = name.clone();
                    ui::menu_row(("local-branch", i), None, name.clone(), name == current, true, theme)
                        .tooltip(theme::tooltip(name.clone()))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.change_branch(name.clone(), false).err();
                            cx.notify();
                        }))
                })))
            .when(self.choosing_worktree_branch(), |picker| picker.child(
                ui::menu_row("worktree-base", Some(Icon::GitBranch), "起点を指定", false, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.project_git.picker = false;
                        root.edit_settings_key("git.worktreeBase");
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))))
            .child(ui::menu_row("create-branch", Some(Icon::Plus), "新しいブランチ", false, true, theme)
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.project_git.picker = false;
                    root.close_thread_info();
                    root.edit_settings_key("git.createBranch");
                    root.ensure_focus(cx).focus(window);
                    if let Some(name) = root.new_thread.worktree_branch.clone().filter(|_| root.choosing_worktree_branch()) {
                        root.type_text(&name);
                    }
                    cx.notify();
                })))
    }

    pub(super) fn select_diff_mode(&mut self, mode: DiffMode) -> Result<(), String> {
        if self.terminal_remote() && mode != DiffMode::Working {
            return Err("つないだ PC では作業中の差分を表示します".into());
        }
        self.sync_diff_project_target();
        if self.panel_tab() != Some(PanelTab::Diff) { self.show_panel_tab(PanelTab::Diff); }
        let state = &mut self.project_git;
        let history = std::mem::take(&mut state.flow.history_open);
        if state.mode != mode || (mode != DiffMode::Working && !history) {
            state.mode = mode;
            state.choices = None;
            state.selected_choice = None;
            state.choice_open = false;
            state.turn_session = None;
            state.reset_scope();
        }
        if mode == DiffMode::Working || history {
            self.refresh_diff_search();
        }
        Ok(())
    }

    pub(super) fn open_fanout_diff(&mut self, base: Option<String>) -> Result<(), String> {
        let Some(base) = base else { return self.select_diff_mode(DiffMode::Working); };
        self.select_diff_mode(DiffMode::Turn)?;
        let state = &mut self.project_git;
        state.turn_session = self.list.selected_session().map(|session| (session.id.clone(), session.turns.len()));
        state.choices = Some(vec![DiffChoice {
            label: "送信前からの差分".into(),
            scope: Some(DiffScope::Turn { turn: 0, from_commit: base, to_commit: None }),
            summary: None,
            turn_index: None,
        }]);
        state.selected_choice = Some(0);
        state.reset_scope();
        Ok(())
    }

    pub(super) fn sync_scoped_diff(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Diff) || self.project_git.flow.history_open {
            if self.focus == Focus::DiffSearch { self.focus_composer(); }
            return;
        }
        if self.focus == Focus::DiffSearch && !self.diff_search_open() {
            self.focus_composer();
        }
        let Some(project @ ProjectTarget::Local(_)) = self.project_git.project.clone() else { return; };
        let mode = self.project_git.mode;
        let session = (mode == DiffMode::Turn).then(|| self.list.selected_session()).flatten();
        let turn_session = session.map(|session| (session.id.clone(), session.turns.len()));
        let state = &mut self.project_git;
        if state.turn_session != turn_session {
            let same_session = state.turn_session.as_ref().zip(turn_session.as_ref())
                .is_some_and(|(old, new)| old.0 == new.0);
            state.turn_session = turn_session.clone();
            if same_session {
                state.scoped_diff_generation += 1;
                state.scoped_pending = true;
                state.scoped_reading = false;
            } else {
                let initial_turn_load = state.choices.is_none() && state.scoped_pending;
                let queued = state.review.queued;
                state.choices = None;
                state.selected_choice = None;
                state.reset_scope();
                state.review.queued = initial_turn_load && queued;
            }
        }
        if state.scoped_reading || !std::mem::take(&mut state.scoped_pending) {
            return;
        }
        state.scoped_reading = true;
        let generation = state.scoped_diff_generation;
        let previous_choice = state.selected_choice.and_then(|index| state.choices.as_ref()?.get(index)).cloned();
        let session = session.cloned();
        cx.spawn(async move |view, cx| {
            let ProjectTarget::Local(directory) = project.clone() else { return; };
            let result = cx.background_executor().spawn(async move {
                read_scoped_diff(&directory, mode, session.as_ref(), previous_choice)
            }).await;
            let _ = view.update(cx, |root, cx| {
                if root.project_target().ok().as_ref() != Some(&project)
                    || (mode == DiffMode::Turn && root.list.selected_session()
                        .map(|session| (session.id.clone(), session.turns.len())) != turn_session)
                {
                    return;
                }
                let initial = root.project_git.scoped_files.unread();
                if root.project_git.accept_scoped_diff(&project, mode, generation, result) {
                    root.refresh_diff_search();
                    if initial { root.jump_to_first_diff_hit(); }
                    root.notify_right_panel(cx);
                } else if root.project_git.review.queued {
                    root.notify_right_panel(cx);
                }
            });
        }).detach();
    }

    fn select_diff_choice(&mut self, index: usize) {
        let state = &mut self.project_git;
        state.choice_open = false;
        state.selected_choice = Some(index);
        state.reset_scope();
    }

    fn render_diff_choices(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = &self.project_git;
        if !state.mode.has_choices() { return None; }
        let choices = state.choices.as_deref().unwrap_or_default();
        let label = state.selected_choice.and_then(|index| choices.get(index)).map(|choice| choice.label.as_str())
            .unwrap_or(match state.mode {
                DiffMode::Turn => "ターンがありません",
                DiffMode::Branch => "比較するブランチがありません",
                _ => "コミットがありません",
            });
        let label = if state.scoped_files.unread() && choices.is_empty() { "読み込み中…" } else { label };
        let theme = Theme::current();
        Some(div().px(theme::SP_3).pb(theme::SP_2).child(div().relative().child(
            ui::button_shell("diff-choice", ButtonVariant::Ghost, state.choice_open, !choices.is_empty(), theme)
                .max_w_full().justify_start()
                .child(theme::single_line(label.to_owned()).min_w_0())
                .child(ui::animated_disclosure_icon(state.choice_open, theme::SP_3, theme.fg[1]))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.project_git.choice_open = !root.project_git.choice_open;
                    cx.notify();
                }))
                .when(state.choice_open, |button| button.child(
                    div().absolute().inset_0().child(ui::trigger_popover(gpui::Corner::TopLeft,
                        ui::popover_surface(theme).id("diff-choice-menu").min_w_0().w(theme::SP_12 * 6.)
                            .overflow_y_scroll().on_mouse_down_out(cx.listener(|root, _, _, cx| {
                                root.project_git.choice_open = false;
                                cx.notify();
                            }))
                            .children(choices.iter().enumerate().map(|(index, choice)| {
                                ui::menu_row(("diff-choice-option", index), None, choice.label.clone(),
                                    state.selected_choice == Some(index), true, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        root.select_diff_choice(index);
                                        cx.notify();
                                    }))
                            })),
                        Some(px(250.)),
                    )),
                )),
        )).into_any_element())
    }

    pub(super) fn diff_search_open(&self) -> bool {
        self.project_git.search.open && !self.project_git.flow.history_open && self.panel_tab() == Some(PanelTab::Diff)
    }

    pub(super) fn toggle_diff_search(&mut self) {
        self.sync_diff_project_target();
        let was_open = self.diff_search_open();
        self.show_panel_tab(PanelTab::Diff);
        self.project_git.flow.history_open = false;
        if was_open {
            self.project_git.search = DiffSearch::default();
            if self.focus == Focus::DiffSearch { self.focus_composer(); }
        } else {
            self.palette.close();
            self.project_git.search.open = true;
            self.focus = Focus::DiffSearch;
            self.refresh_diff_search();
        }
    }

    pub(super) fn diff_search_query(&self) -> &str {
        &self.project_git.search.query
    }

    pub(super) fn set_diff_search_query(&mut self, text: String) {
        let search = &mut self.project_git.search;
        if search.query == text { return; }
        search.jump_pending = !text.trim().is_empty();
        search.query = text;
        search.hits.clear();
        search.selected = None;
        search.reveal.set(false);
        self.refresh_diff_search();
        self.jump_to_first_diff_hit();
    }

    pub(super) fn refresh_diff_search(&mut self) {
        let state = &self.project_git;
        if !self.diff_search_open() || state.search.query.trim().is_empty() {
            return;
        }
        let query = &state.search.query;
        let ignore = self.fill.prefs.diff_ignore_whitespace;
        let hits: Vec<_> = state.visible_files().data.as_ref()
            .into_iter().flatten().enumerate().flat_map(|(file_index, file)| {
                let Some(Ok(patch)) = state.patch(file) else { return Vec::new(); };
                let filtered = ignore.then(|| project_git::ignore_whitespace(patch));
                let mut hits = project_git::search_diff_files(std::slice::from_ref(filtered.as_ref().unwrap_or(patch)), query);
                for hit in &mut hits { hit.file_index = file_index; }
                hits
            }).collect();
        if hits == state.search.hits { return; }
        let previous = state.search.selected.and_then(|index| state.search.hits.get(index));
        let selected = previous.and_then(|hit| hits.iter().position(|candidate| {
            candidate.path == hit.path && candidate.hunk_index == hit.hunk_index && candidate.line_index == hit.line_index
                && candidate.line_number == hit.line_number && candidate.preview == hit.preview
        }));
        self.project_git.search.hits = hits;
        self.project_git.search.selected = selected;
    }

    fn jump_to_first_diff_hit(&mut self) {
        let search = &self.project_git.search;
        if self.diff_search_open() && search.jump_pending && !search.hits.is_empty() {
            self.jump_to_diff_hit(0);
        }
    }

    pub(super) fn step_diff_search(&mut self, forward: bool) {
        if !self.diff_search_open() { return; }
        let search = &self.project_git.search;
        let count = search.hits.len();
        if count == 0 { return; }
        let index = match search.selected {
            Some(index) if forward => (index + 1) % count,
            Some(index) => index.checked_sub(1).unwrap_or(count - 1),
            None if forward => 0,
            None => count - 1,
        };
        self.jump_to_diff_hit(index);
    }

    fn jump_to_diff_hit(&mut self, index: usize) {
        let Some(hit) = self.project_git.search.hits.get(index) else { return; };
        let item_ix = hit.file_index;
        let Some((key, page, offset)) = self.diff_row_position(item_ix, hit.hunk_index, hit.line_index) else { return; };
        let state = &mut self.project_git;
        state.search.selected = Some(index);
        state.search.jump_pending = false;
        state.search.reveal.set(true);
        state.visible_display_mut().insert(key, FileDisplay { open: true, page });
        state.list.0.scroll_to(gpui::ListOffset { item_ix, offset_in_item: offset });
    }

    fn diff_row_position(&self, file_index: usize, hunk_index: usize, line_index: usize)
        -> Option<((PathBuf, bool), usize, gpui::Pixels)> {
        let state = &self.project_git;
        let file = state.visible_files().data.as_ref()?.get(file_index)?;
        let patch = state.patch(file)?.ok()?;
        let filtered = self.fill.prefs.diff_ignore_whitespace.then(|| project_git::ignore_whitespace(patch));
        let patch = filtered.as_ref().unwrap_or(patch);
        let preceding: usize = patch.hunks.iter().take(hunk_index).map(|hunk| hunk.lines.len()).sum();
        let page = (preceding + line_index) / PATCH_PAGE_LINES;
        let line = patch.hunks.get(hunk_index)?.lines.get(line_index)?;
        let rem = theme::text_rem_size(self.fill.prefs.text_size);
        let row_height = theme::DIFF_LINE_H.to_pixels(rem);
        let hunk_height = theme::DIFF_HUNK_H.to_pixels(rem);
        let mut offset = theme::DIFF_FILE_H.to_pixels(rem) + row_height * patch.summary.len() as f32;
        for (hunk, lines) in page_slices(patch, page).1 {
            offset += hunk_height;
            let (rows, row) = if self.fill.prefs.diff_split {
                let rows = project_git::split_rows(lines);
                let row = rows.iter().position(|(left, right)| left.iter().chain(right).any(|item| std::ptr::eq(*item, line)));
                (rows.len(), row.or_else(|| (hunk == hunk_index && line.mark == '\\').then_some(rows.len())))
            } else {
                (lines.len(), lines.iter().position(|item| std::ptr::eq(item, line)))
            };
            if let Some(row) = row {
                offset += row_height * row as f32;
                break;
            }
            offset += row_height * rows as f32;
        }
        Some(((file.path.clone(), file.untracked), page, offset))
    }

    fn render_diff_search(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let search = &self.project_git.search;
        let hit = search.selected.and_then(|index| search.hits.get(index));
        div().px(theme::SP_3).pb(theme::SP_2)
            .child(div().flex().items_center().gap(theme::SP_1)
                .child(ui::input_shell("diff-search-input", self.focus == Focus::DiffSearch, false, theme)
                    .h(theme::CONTROL_H).px(theme::SP_2).flex_1().min_w_0().flex().items_center()
                    .child(input_field(&self.text_input, InputField::DiffSearch, &search.query, "差分の中を検索", cx).w_full().min_w_0()))
                .child(div().text_size(theme::TEXT_XS).flex_shrink_0()
                    .child(format!("{} / {}", search.selected.map_or(0, |index| index + 1), search.hits.len())))
                .children([("diff-search-prev", "前へ", false), ("diff-search-next", "次へ", true)].map(|(id, label, forward)| {
                    ui::button_shell(id, ButtonVariant::Ghost, false, !search.hits.is_empty(), theme).h(theme::CONTROL_SM_H)
                        .child(label).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.step_diff_search(forward);
                            cx.notify();
                        }))
                }))
                .child(ui::icon_close_button("diff-search-close", "検索を閉じる", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| { root.toggle_diff_search(); cx.notify(); }))))
            .when_some(hit.zip(search.selected), |row, (hit, index)| {
                let path = hisyocode_core::project_files::relative_label(&hit.path);
                let location = hit.line_number.map_or(path.clone(), |line| format!("{path}:{line}"));
                row.child(ui::menu_row("diff-search-result", None, format!("{location}  {}", hit.preview.trim()),
                    false, true, theme).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.jump_to_diff_hit(index);
                        cx.notify();
                    })))
            })
            .into_any_element()
    }

    pub(super) fn render_diff_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let files = self.project_git.visible_files();
        let unavailable = files.error.as_ref().and_then(|_| self.folder_unavailable());
        let error = files.error.as_ref().filter(|_| unavailable.is_none()).map(|error| {
            div().p(theme::SP_3).flex_shrink_0().child(ui::error_banner_shell(theme)
                .id("diff-error").debug_selector(|| "diff-error".into()).tooltip(theme::tooltip(error.clone()))
                .child("差分を読み込めませんでした"))
        });
        let body = match &files.data {
            _ if unavailable.is_some() => crate::ui::empty_message(unavailable.map(Into::into), theme).into_any_element(),
            None if error.is_some() => div().into_any_element(),
            None => {
                let label = if self.project_git.project.is_none() {
                    self.folder_unavailable().map(Into::into)
                } else if self.project_git.last_read.is_some() && self.project_git.branches.is_none() {
                    Some("Git リポジトリがありません".into())
                } else if self.project_git.reading || !self.project_git.working() {
                    Some("読み込み中…".into())
                } else {
                    None
                };
                crate::ui::empty_message(label, theme).into_any_element()
            }
            Some(files) if files.is_empty() => crate::ui::empty_message(None, theme).into_any_element(),
            Some(_) => list(self.project_git.list.0.clone(), cx.processor(|root, index, _, cx| {
                let file = root.project_git.visible_files().data.as_ref()
                    .and_then(|files| files.get(index).map(|file| (file, files.len())));
                file.map_or_else(|| div().into_any_element(), |(file, count)| root.render_file_diff(index, file, count, cx))
            })).flex_1().min_h_0().into_any_element(),
        };
        let tabs = crate::ui::tabs("diff-tabs", theme);
        let state = &self.project_git;
        let history = state.flow.history_open && !self.terminal_remote();
        let (split, ignore) = (self.fill.prefs.diff_split, self.fill.prefs.diff_ignore_whitespace);
        let layout = ui::segment_control("diff-layout", theme);
        div().id("diff-panel").flex().flex_col().flex_1().min_h_0().min_w_0()
            .children(self.render_repo_switch("diff-repo-switch", cx)
                .map(|switch| div().px(theme::SP_3).py(theme::SP_1).child(switch)))
            .children(self.render_flow_bar(cx))
            .when(self.editable_diff_repo(), |panel| panel.child(self.render_diff_commit(cx)))
            .when(!self.terminal_remote(), |panel| panel.child(
                div().px(theme::SP_3).overflow_x_hidden().child(
                    tabs.row(DiffMode::ALL.into_iter().map(|mode| {
                        let label = mode.label();
                        let selector = match mode {
                            DiffMode::Turn => "ターンの差分",
                            DiffMode::Branch => "ブランチを比較",
                            _ => label,
                        };
                        tabs.item(label, label, !history && state.mode == mode, true)
                            .debug_selector(move || format!("diff-tab-{selector}"))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.select_diff_mode(mode).err();
                                cx.notify();
                            }))
                    }).chain(std::iter::once(
                        tabs.item("履歴", "履歴", history, true).debug_selector(|| "diff-tab-履歴".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.project_git.flow.history_open = true;
                                root.project_git.choice_open = false;
                                if root.focus == Focus::DiffSearch { root.focus_composer(); }
                                cx.notify();
                            })),
                    ))).flex_wrap(),
                ),
            ))
            .children((!history && !self.terminal_remote()).then(|| self.render_diff_choices(cx)).flatten())
            .child(div().flex().flex_wrap().items_center().gap(theme::SP_1)
                .px(theme::SP_3).py(theme::SP_2).flex_shrink_0()
                .child(layout.row([(false, "一列"), (true, "左右並べ")].map(|(value, label)| {
                    layout.item(label, label, split == value, true)
                        .debug_selector(move || format!("diff-layout-{label}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.fill.prefs.diff_split = value;
                            root.save_right_panel();
                            cx.notify();
                        }))
                })))
                .child(ui::button_shell("diff-ignore-whitespace", ButtonVariant::Ghost, ignore, true, theme)
                    .h(theme::CONTROL_SM_H).px_2()
                    .child(theme::single_line("空白を無視").text_size(theme::TEXT_XS))
                    .debug_selector(|| "diff-ignore-whitespace".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.fill.prefs.diff_ignore_whitespace = !root.fill.prefs.diff_ignore_whitespace;
                        root.save_right_panel();
                        root.refresh_diff_search();
                        cx.notify();
                    })))
                .when(!history, |row| row.child(
                    ui::icon_button("diff-search", Icon::Search, "差分の中を検索", ButtonVariant::Ghost, self.diff_search_open(), true, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.toggle_diff_search();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })),
                ))
                .when(!history && self.review_available(), |row| row.child(ui::compact_button(
                    "diff-review-toggle", "AI レビュー", ButtonVariant::Ghost, state.review.open, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.project_git.review.open = !root.project_git.review.open;
                        cx.notify();
                    }))))
                .when(!history, |row| row.child(ui::compact_button(
                    "diff-ask-side", "横で質問", ButtonVariant::Ghost, false,
                    state.visible_files().data.as_ref().is_some_and(|files| !files.is_empty()), theme)
                    .debug_selector(|| "diff-ask-side".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.last_error = root.ask_about_diff(None).err();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))))
                .when(!self.terminal_remote(), |row| row
                    .child(super::command_button(cx, "review.guide", "レビュー", theme))))
            .when_some(state.scoped_summary.as_ref().filter(|_| !history), |panel, text| panel.child(
                div().id("diff-summary").max_h(theme::SP_12 * 3.).overflow_y_scroll()
                    .px(theme::SP_3).py(theme::SP_2).text_size(theme::TEXT_SM).child(text.clone()),
            ))
            .when(!history && self.review_available() && state.review.open, |panel| panel.child(self.render_diff_review(cx)))
            .when(self.diff_search_open(), |panel| panel.child(self.render_diff_search(cx)))
            .when(state.can_comment() && !self.cached_diff_comments().is_empty(), |panel| panel.child(self.render_diff_comments(cx)))
            .children(error.filter(|_| !history))
            .child(if history { self.render_history(cx) } else { body })
            .into_any_element()
    }

    fn render_diff_review(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let review = &self.project_git.review;
        let reviewer_choices = ui::segment_control("diff-review-reviewer", theme);
        let depth_choices = ui::segment_control("diff-review-depth", theme);
        let busy = review.running || review.queued;
        let toggle_all = |id, label, select: bool, cx: &mut Context<Self>| {
            ui::compact_button(id, label, ButtonVariant::Ghost, false, true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let review = &mut root.project_git.review;
                    review.selected_ids = if select {
                        review.findings.iter().map(|item| item.id).collect()
                    } else {
                        BTreeSet::new()
                    };
                    cx.notify();
                }))
        };
        div().id("diff-review").flex().flex_col().flex_shrink_0().min_w_0().gap(theme::SP_2)
            .px(theme::SP_3).py(theme::SP_2)
            .child(theme::single_line(format!("対象: {}", self.review_scope_label())).text_size(theme::TEXT_SM))
            .child(div().flex().flex_wrap().items_center().gap(theme::SP_2)
                .child(reviewer_choices.row([(AgentKind::Claude, "Claude"), (AgentKind::Codex, "Codex")].map(|(agent, label)| {
                    reviewer_choices.item(label, label, review.reviewer == agent, !busy)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            let review = &mut root.project_git.review;
                            if !review.running && !review.queued {
                                review.reviewer = agent.clone();
                                review.reviewer_chosen = true;
                            }
                            cx.notify();
                        }))
                })))
                .child(depth_choices.row([ReviewDepth::Standard, ReviewDepth::Deep].map(|depth| {
                    let label = depth.label();
                    depth_choices.item(label, label, review.depth == depth, !busy)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            let review = &mut root.project_git.review;
                            if !review.running && !review.queued { review.depth = depth; }
                            cx.notify();
                        }))
                })))
                .child(ui::compact_button("diff-review-run", if busy { "レビュー中…" } else { "レビューを頼む" },
                    ButtonVariant::Primary, false, !busy, theme)
                    .debug_selector(|| "diff-review-run".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.open_diff_review(true, None).err();
                        cx.notify();
                    }))))
            .when(review.ran && review.findings.is_empty(), |panel| {
                panel.child(div().text_size(theme::TEXT_SM).text_color(rgb(theme.fg[1])).child("指摘はありませんでした"))
            })
            .when(!review.findings.is_empty(), |panel| panel
                .child(div().flex().flex_wrap().items_center().gap(theme::SP_1).text_size(theme::TEXT_SM)
                    .child(format!("指摘 {} 件", review.findings.len()))
                    .child(toggle_all("diff-review-select-all", "すべて選ぶ", true, cx))
                    .child(toggle_all("diff-review-select-none", "選択を外す", false, cx)))
                .child(div().id("diff-review-results").max_h(theme::SP_12 * 3.).overflow_y_scroll()
                    .children(review.findings.iter().map(|item| {
                        let id = item.id;
                        let location = item.location();
                        div().id(("diff-review-finding", id)).flex().flex_col().gap(theme::SP_1)
                            .border_b_1().border_color(rgb(theme.line)).p(theme::SP_1).text_size(theme::TEXT_SM)
                            .when(review.active_finding == Some(id), |row| row.bg(rgb(theme.bg[2])))
                            .child(div().flex().items_center().gap(theme::SP_1).min_w_0()
                                .child(self.review_finding_check(id, false, cx))
                                .child(Self::review_severity(item, theme))
                                .when(!item.file.is_empty(), |row| row.child(ui::compact_button(
                                    "diff-review-location", location.clone(), ButtonVariant::Ghost, false, true, theme)
                                    .flex_shrink().min_w_0().tooltip(theme::tooltip(location))
                                    .debug_selector(move || format!("diff-review-location-{id}"))
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.jump_to_review_finding(id, cx).err();
                                        cx.notify();
                                    }))))
                                .when(review.sent_ids.contains(&id), |row| row.child(
                                    div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child("送信しました"))))
                            .when(!item.title.is_empty(), |row| row.child(div().font_weight(gpui::FontWeight::MEDIUM).child(item.title.clone())))
                            .when(!item.body.is_empty(), |row| row.child(div().whitespace_normal().child(item.body.clone())))
                    })))
                .when(!review.selected_ids.is_empty(), |panel| panel.child(
                    div().flex().flex_wrap().items_center().gap(theme::SP_1)
                        .child(ui::compact_button("diff-review-insert", "入力欄へ入れる", ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "diff-review-insert".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.last_error = root.insert_diff_review().err();
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))
                        .child(ui::compact_button("diff-review-send", "修正を頼む", ButtonVariant::Primary, false, true, theme)
                            .debug_selector(|| "diff-review-send".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.send_diff_review().err();
                                cx.notify();
                            }))))))
            .into_any_element()
    }

    fn review_finding_check(&self, id: usize, inline: bool, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let selected = self.project_git.review.selected_ids.contains(&id);
        let label = if selected { "選択を外す" } else { "指摘を選ぶ" };
        ui::compact_button(("diff-review-check", id), if selected { "☑" } else { "☐" },
            ButtonVariant::Ghost, selected, true, Theme::current())
            .tooltip(theme::tooltip(label))
            .debug_selector(move || if inline { format!("diff-review-inline-check-{id}") } else { format!("diff-review-card-check-{id}") })
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.project_git.review.toggle_selection(id);
                cx.notify();
            }))
    }

    fn review_severity(item: &ReviewFinding, theme: Theme) -> impl IntoElement {
        let color = match item.severity {
            FindingSeverity::High => theme.danger,
            FindingSeverity::Medium => theme.warn,
            FindingSeverity::Low => theme.fg[1],
        };
        div().text_size(theme::TEXT_XS).text_color(rgb(color)).child(item.severity.label())
    }

    fn inline_review_findings(
        &self, items: &[&ReviewFinding], old: Option<u32>, new: Option<u32>, cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::current();
        items.iter().filter(|item| review_location_matches(item, old, new)).map(|item| {
            let id = item.id;
            div().id(("diff-inline-review", id)).px_2().flex().items_center().gap(theme::SP_1)
                .debug_selector(move || format!("diff-inline-review-{id}"))
                .text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .child(self.review_finding_check(id, true, cx))
                .child(Self::review_severity(item, theme))
                .child(theme::single_line(if item.title.is_empty() { item.body.clone() } else { item.title.clone() }).min_w_0())
                .into_any_element()
        }).collect()
    }

    fn render_diff_commit(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let state = &self.project_git.commit;
        let available = self.diff_action_available();
        let staged = self.project_git.staged_count.unwrap_or(0);
        let can_commit = available && staged > 0 && !state.message.trim().is_empty();
        let can_push = available && self.project_git.branches.as_ref().is_some_and(|branches| branches.has_head);
        div().flex().flex_col().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_2).flex_shrink_0()
            .child(div().flex().items_center().gap(theme::SP_2)
                .child(ui::compact_button("diff-commit-toggle", "コミット欄", ButtonVariant::Ghost, state.open, true, theme)
                    .debug_selector(|| "diff-commit-toggle".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        if root.project_git.commit.open {
                            root.project_git.commit.open = false;
                            if root.focus == Focus::CommitMessage { root.focus_composer(); }
                        } else {
                            root.last_error = root.open_diff_commit(false).err();
                        }
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                .when(staged > 0, |row| row.child(div().text_size(theme::TEXT_MICRO).font_family(theme::font_mono())
                    .text_color(rgb(theme.fg[1])).child(format!("ステージ {staged} 件")))))
            .when(state.open, |section| section
                .child(ui::input_shell("diff-commit-field", self.focus == Focus::CommitMessage, false, theme)
                    .w_full().min_w_0().px(theme::SP_2).py(theme::SP_1)
                    .debug_selector(|| "diff-commit-field".into())
                    .child(input_field(&self.text_input, InputField::CommitMessage, &state.message, "コミットメッセージ", cx)))
                .child(div().flex().flex_wrap().items_center().gap(theme::SP_1)
                    .child(ui::compact_button("diff-commit-draft", if state.drafting { "作成中…" } else { "AI 文案" },
                        ButtonVariant::Secondary, false, available && staged > 0, theme)
                        .when(available && staged > 0, |button| button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.project_git.commit.queued = Some(DiffAction::Draft);
                            cx.notify();
                        }))))
                    .children([("diff-commit-submit", "コミット", false), ("diff-commit-push", "コミットして push", true)]
                        .map(|(id, label, push)| {
                            ui::compact_button(id, label, if push { ButtonVariant::Secondary } else { ButtonVariant::Primary },
                                false, can_commit, theme)
                                .debug_selector(move || id.into())
                                .when(can_commit, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.project_git.commit.queued = Some(DiffAction::Commit { push });
                                    cx.notify();
                                })))
                        }))
                    .child(ui::compact_button("diff-push", "push", ButtonVariant::Secondary, false, can_push, theme)
                        .when(can_push, |button| button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.project_git.commit.queued = Some(DiffAction::Push);
                            cx.notify();
                        }))))))
            .into_any_element()
    }

    fn diff_edit_button(
        &self, edit: DiffEdit, index: usize, path: &Path, hunk: Option<usize>, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let enabled = self.diff_action_available();
        let label = edit.label();
        let path = path.to_path_buf();
        ui::compact_button(label, label, ButtonVariant::Ghost, false, enabled, Theme::current())
            .flex_shrink_0()
            .debug_selector(move || format!("diff-{}-{label}", if hunk.is_some() { "hunk" } else { "file" }))
            .when(enabled, |button| button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.queue_diff_edit(edit, index, &path, hunk);
                cx.notify();
            })))
    }

    fn render_diff_comments(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let comments = self.cached_diff_comments();
        div().id("diff-comments").px_2().py_1().border_b_1().border_color(rgb(theme.line))
            .text_size(theme::TEXT_XS)
            .child(div().flex().flex_wrap().items_center().gap_1()
                .child(format!("コメント {} 件", comments.len()))
                .children([
                    ("diff.insertComments", "入力欄へ入れる"),
                    ("diff.sendComments", "AI にまとめて送る"),
                    ("diff.clearComments", "すべて消す"),
                ].map(|(command, label)| super::command_button(cx, command, label, theme))))
            .child(div().id("diff-comments-list").max_h(theme::SP_12 * 3.).overflow_y_scroll()
                .children(comments.iter().map(|item| {
                    let path = PathBuf::from(&item.file);
                    let line = item.line as usize;
                    let old = item.side == Some(CommentSide::Old);
                    let label = diff_comments::location_label(item);
                    div().id(gpui::SharedString::from(item.id.clone())).flex().items_start().gap_1()
                        .child(ui::compact_button("diff-comment-location", label.clone(), ButtonVariant::Ghost, false, true, theme)
                            .tooltip(theme::tooltip(label))
                            .debug_selector({
                                let id = item.id.clone();
                                move || format!("diff-comment-location-{id}")
                            })
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                let result = if old {
                                    root.terminal_project().map(|project| root.load_head_file_view(project, path.clone(), line))
                                } else {
                                    root.diff_comment_cwd().and_then(|cwd| root.load_file_view_at(&cwd.join(&path), Some(line)))
                                };
                                root.last_error = result.err();
                                cx.notify();
                            })))
                        .child(div().flex_1().min_w_0().child(item.body.clone()))
                        .child(Self::diff_comment_delete_button(item, cx))
                })))
            .into_any_element()
    }

    fn diff_comment_delete_button(item: &DiffComment, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let id = item.id.clone();
        ui::icon_close_button("diff-comment-delete", "コメントを削除", Theme::current())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.command_with_value("diff.deleteComment", &id).err();
                cx.notify();
            }))
    }

    fn diff_line_number(
        path: &Path, side: CommentSide, line: Option<u32>, enabled: bool, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let side_label = match side { CommentSide::Old => "old", CommentSide::New => "new" };
        div().id((side_label, line.unwrap_or_default() as usize))
            .w(px(36.)).pr_1().flex_shrink_0().text_right().text_color(rgb(theme.fg[1]))
            .child(line.map(|n| n.to_string()).unwrap_or_default())
            .when_some(line.filter(|_| enabled), |cell, line| {
                let path = path.to_path_buf();
                let selector = format!("diff-comment-{side_label}-{line}");
                cell.cursor_pointer().debug_selector(move || selector.clone())
                    .on_click(cx.listener(move |root, event: &ClickEvent, window, cx| {
                        root.last_error = root.comment_at_diff_line(&path, line, side, event.modifiers().shift).err();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
            })
    }

    fn inline_diff_comments(
        comments: &[&DiffComment], old: Option<u32>, new: Option<u32>, cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::current();
        comments.iter().filter(|item| {
            let terminal = match item.side {
                Some(CommentSide::Old) => old,
                _ => new,
            };
            terminal == Some(item.end_line.unwrap_or(item.line))
        }).map(|item| {
            div().id(gpui::SharedString::from(item.id.clone())).px_2().flex().items_start().gap_1()
                .text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[1]))
                .child(div().flex_1().min_w_0().child(item.body.clone()))
                .child(Self::diff_comment_delete_button(item, cx))
                .into_any_element()
        }).collect()
    }

    fn render_file_diff(&self, index: usize, file: &FileDiff, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let state = &self.project_git;
        let path = file.path.clone();
        let open_path = path.clone();
        let open = state.open(file, count);
        let untracked = file.untracked;
        let name = hisyocode_core::project_files::relative_label(&path);
        let patch = state.patch(file);
        let filtered = self.fill.prefs.diff_ignore_whitespace
            .then(|| patch.and_then(Result::ok).map(project_git::ignore_whitespace)).flatten();
        let patch = filtered.as_ref().map_or(patch, |filtered| Some(Ok(filtered)));
        let page = state.visible_display().get(&(path.clone(), untracked)).map_or(0, |display| display.page);
        div().id(("diff-file", index)).border_b_1().border_color(rgb(theme.line))
            .child(div().flex().items_center().gap_1().px_1().h(theme::DIFF_FILE_H).bg(rgb(theme.bg[1]))
                .child(ui::button_shell(("diff-collapse", index), ButtonVariant::Ghost, false, true, theme)
                    .tooltip(theme::tooltip(name.clone()))
                    .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                    .child(ui::icon(Icon::FileDiff, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                    .child(crate::theme::single_line(name.clone()))
                    .justify_start().flex_1().flex_shrink().min_w_0()
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let state = &mut root.project_git;
                        state.visible_display_mut().entry((path.clone(), untracked)).or_default().open = !open;
                        if state.working() && untracked && !open {
                            if state.patches.get(&path).is_some_and(|patch| patch.result.is_err()) {
                                state.patches.remove(&path);
                            }
                            if !state.patches.contains_key(&path) {
                                root.load_untracked_patch(path.clone(), cx);
                            }
                        }
                        cx.notify();
                    })))
                .when(untracked, |header| header.child(
                    div().text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[1])).child("新規")))
                .when_some(patch.and_then(Result::ok), |header, patch| header
                    .when(patch.added > 0, |header| header.child(
                        div().text_color(rgb(theme.success)).text_size(theme::TEXT_MICRO)
                            .font_family(theme::font_mono()).child(format!("+{}", patch.added))))
                    .when(patch.removed > 0, |header| header.child(
                        div().text_color(rgb(theme.danger)).text_size(theme::TEXT_MICRO)
                            .font_family(theme::font_mono()).child(format!("−{}", patch.removed)))))
                .when(self.panel_tab() == Some(PanelTab::Diff), |header| {
                    let path = file.path.clone();
                    header.child(ui::icon_button(("diff-file-ask-side", index), Icon::MessageCircle,
                        "この差分を横で質問", ButtonVariant::Ghost, false, true, theme)
                        .debug_selector(move || format!("diff-file-ask-side-{index}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.last_error = root.ask_about_diff(Some((&path, untracked))).err();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })))
                })
                .when(self.panel_tab() == Some(PanelTab::Diff), |header| header
                    .children(self.diff_edits(false).iter().map(|&edit| self.diff_edit_button(edit, index, &file.path, None, cx))))
                .when(!file.deleted && !self.terminal_remote(), |header| header.child(
                    toolbar_button(("diff-view-file", index), "ファイルを開く", "ファイルを開く", theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_diff_file(&open_path).err();
                            cx.notify();
                        })))))
            .when(open, |section| section.child(match patch {
                Some(Ok(patch)) => self.render_patch(index, patch, page, None, cx),
                Some(Err(error)) => div().px_2().py_1().text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.danger)).child(error.clone()).into_any_element(),
                None => div().px_2().py_1().text_size(crate::theme::TEXT_XS)
                    .child("読み込み中…").into_any_element(),
            }))
            .into_any_element()
    }

    pub(super) fn render_patch(&self, index: usize, file: &FileDiff, page: usize, commit: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let syntax = Syntax::for_path(&file.path);
        let total: usize = file.hunks.iter().map(|hunk| hunk.lines.len()).sum();
        let (page, hunks) = page_slices(file, page);
        let end = (page + 1) * PATCH_PAGE_LINES;
        let split = self.fill.prefs.diff_split;
        let key = (file.path.clone(), file.untracked);
        let flow = &self.project_git.flow;
        let show_owner = commit.is_none() && self.project_git.can_comment() && flow.tracks(&file.path);
        let prepare = |line: &project_git::Line| {
            let limit = line.text.floor_char_boundary(2048);
            let mut text = line.text[..limit].replace('\t', "    ").trim_end_matches('\r').to_owned();
            if limit < line.text.len() {
                text.push('…');
            }
            let colors = syntax.map_or_else(Vec::new, |syntax| syntax.highlights(&text, theme));
            StyledText::new(text).with_highlights(colors)
        };
        let comment_project = if commit.is_none() && self.project_git.can_comment() { self.terminal_project().ok() } else { None };
        let comment_path = comment_project.as_ref().map(|project| self.diff_comment_path(project, &file.path));
        let comments = comment_path.as_ref().map_or_else(Vec::new, |path| {
            let label = hisyocode_core::project_files::relative_label(path);
            self.cached_diff_comments().iter().filter(|item| item.file == label).collect()
        });
        let can_comment = comment_project.is_some();
        let review = &self.project_git.review;
        let review_items = if commit.is_none() && self.panel_tab() == Some(PanelTab::Diff) {
            self.project_git.visible_files().data.as_ref()
                .map_or_else(Vec::new, |files| review.findings.iter()
                    .filter(|item| review_file_index(item, files) == Some(index)).collect())
        } else { Vec::new() };
        let review_active = review_items.iter().copied().find(|item| review.active_finding == Some(item.id));
        let review_hit = |old, new| review_active.is_some_and(|item| review_location_matches(item, old, new));
        let selected = (commit.is_none() && self.diff_search_open()).then(||
            self.project_git.search.selected.and_then(|selected| self.project_git.search.hits.get(selected))
        ).flatten().filter(|hit| hit.file_index == index && hit.path == file.path);
        let highlight = Theme::mix(theme.accent, theme.card, 20);
        let tint = |mark: char| match mark {
            '+' => Some(Theme::mix(theme.success, theme.card, 13)),
            '-' => Some(Theme::mix(theme.danger, theme.card, 13)),
            _ => None,
        };
        let mono = || div().flex().flex_col().font_family(crate::theme::font_mono()).text_size(crate::theme::TEXT_XS);
        let notes = |old, new, cx: &mut Context<Self>| -> Vec<AnyElement> {
            let mut notes = Self::inline_diff_comments(&comments, old, new, cx);
            notes.extend(self.inline_review_findings(&review_items, old, new, cx));
            notes
        };
        let mut scroll = ui::HorizontalScroll::new(if split { "diff-split-lines" } else { "diff-lines" }, theme);
        for (hunk_index, lines) in hunks {
            let hunk = &file.hunks[hunk_index];
            let selected = selected.filter(|hit| hit.hunk_index == hunk_index)
                .and_then(|hit| hunk.lines.get(hit.line_index));
            let is_selected = |line: &project_git::Line| selected.is_some_and(|target| std::ptr::eq(target, line));
            let path = file.path.clone();
            let target = lines.iter().find(|line| line.mark == '+').and_then(|line| line.new)
                .or_else(|| lines.iter().find_map(|line| line.new))
                .map(|line| (line, CommentSide::New))
                .or_else(|| lines.iter().find_map(|line| line.old).map(|line| (line, CommentSide::Old)));
            scroll = scroll.pinned(div().id(("diff-hunk", hunk_index))
                .child(div().flex().items_center().gap_1().px_2().h(theme::DIFF_HUNK_H).bg(rgb(theme.bg[2]))
                    .text_color(rgb(theme.fg[1])).text_size(crate::theme::TEXT_XS)
                    .child(crate::theme::single_line(hunk.header.clone()).flex_1().min_w_0())
                    .when(commit.is_none() && self.panel_tab() == Some(PanelTab::Diff)
                        && !self.diff_edits(true).is_empty() && project_git::can_apply_hunk(file, hunk_index), |header| {
                            header.children(self.diff_edits(true).iter().map(|&edit| {
                                self.diff_edit_button(edit, index, &file.path, Some(hunk_index), cx)
                            }))
                        })
                    .when_some(target.filter(|_| can_comment), |header, (line, side)| header.child(
                        toolbar_button("diff-comment-hunk", "コメント", "差分にコメント", theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.last_error = root.comment_at_diff_line(&path, line, side, false).err();
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }))))));
            if split {
                let (mut old_rows, mut new_rows) = (Vec::new(), Vec::new());
                for (left, right) in project_git::split_rows(lines) {
                    let mut cell = |line: Option<&project_git::Line>, side: CommentSide| {
                        let old = side == CommentSide::Old;
                        div().flex().h(theme::DIFF_LINE_H).whitespace_nowrap()
                            .when_some(line.and_then(|line| tint(line.mark)), |cell, color| cell.bg(color))
                            .when(line.is_some_and(|line| review_hit(
                                old.then_some(line.old).flatten(), (!old).then_some(line.new).flatten())),
                                |cell| cell.bg(rgb(theme.bg[2])))
                            .when(line.is_some_and(is_selected), |cell| cell.bg(highlight))
                            .when_some(line, |cell, line| cell
                                .child(Self::diff_line_number(&file.path, side, side_line(line, side), can_comment, cx))
                                .when(show_owner && !old, |cell| {
                                    let owner = (line.mark == '+').then(|| flow.is_ai(&file.path, &line.text)).flatten();
                                    cell.child(div().w(px(22.)).flex_shrink_0()
                                        .text_size(crate::theme::TEXT_MICRO)
                                        .text_color(rgb(if owner == Some(true) { theme.accent } else { theme.fg[1] }))
                                        .children(owner.map(|ai| if ai { "AI" } else { "手" })))
                                })
                                .child(prepare(line)))
                    };
                    let old = left.and_then(|line| line.old);
                    let new = right.and_then(|line| line.new);
                    let review_hit = review_hit(old, new);
                    let hit = left.is_some_and(is_selected) || right.is_some_and(is_selected);
                    old_rows.push(cell(left, CommentSide::Old)
                        .when(hit, |row| row.relative().debug_selector(|| "diff-search-highlight".into())
                            .child(reveal_diff_row(self.project_git.search.reveal.clone())))
                        .when(review_hit, |row| row.relative().debug_selector(|| "diff-review-highlight".into())
                            .child(reveal_diff_row(review.reveal.clone()))));
                    new_rows.push(cell(right, CommentSide::New));
                    let notes = notes(old, new, cx);
                    if !notes.is_empty() {
                        scroll = scroll.cells([mono().children(old_rows.drain(..)).into_any_element(), mono().children(new_rows.drain(..)).into_any_element()])
                            .pinned(mono().children(notes));
                    }
                }
                if !old_rows.is_empty() {
                    scroll = scroll.cells([mono().children(old_rows).into_any_element(), mono().children(new_rows).into_any_element()]);
                }
                if let Some(line) = selected.filter(|line| line.mark == '\\' && lines.iter().any(|item| is_selected(item))) {
                    scroll = scroll.pinned(mono().child(div().relative().h(theme::DIFF_LINE_H).bg(highlight)
                        .debug_selector(|| "diff-search-highlight".into()).child(prepare(line))
                        .child(reveal_diff_row(self.project_git.search.reveal.clone()))));
                }
            } else {
                let mut rows = Vec::new();
                for line in lines {
                    let owner = (line.mark == '+').then(|| flow.is_ai(&file.path, &line.text)).flatten();
                    let review_hit = review_hit(line.old, line.new);
                    rows.push(div().flex().items_center().h(theme::DIFF_LINE_H).whitespace_nowrap()
                        .when_some(if is_selected(line) { Some(highlight) } else { tint(line.mark) }, |row, color| row.bg(color))
                        .when(review_hit, |row| row.bg(rgb(theme.bg[2])).relative()
                            .debug_selector(|| "diff-review-highlight".into())
                            .child(reveal_diff_row(review.reveal.clone())))
                        .when(is_selected(line), |row| row.relative()
                            .debug_selector(|| "diff-search-highlight".into())
                            .child(reveal_diff_row(self.project_git.search.reveal.clone())))
                        .child(Self::diff_line_number(&file.path, CommentSide::Old, line.old, can_comment, cx))
                        .child(Self::diff_line_number(&file.path, CommentSide::New, line.new, can_comment, cx))
                        .when(show_owner, |row| row.child(div().w(px(22.)).flex_shrink_0()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(if owner == Some(true) { theme.accent } else { theme.fg[1] }))
                            .children(owner.map(|ai| if ai { "AI" } else { "手" }))))
                        .child(div().w(px(18.)).flex_shrink_0().child(line.mark.to_string()))
                        .child(prepare(line)));
                    let notes = notes(line.old, line.new, cx);
                    if !notes.is_empty() {
                        scroll = scroll.content(mono().children(rows.drain(..))).pinned(mono().children(notes));
                    }
                }
                if !rows.is_empty() {
                    scroll = scroll.content(mono().children(rows));
                }
            }
        }
        div()
            .children(file.summary.iter().map(|line| div().h(theme::DIFF_LINE_H).flex().items_center().px_2()
                .text_size(crate::theme::TEXT_XS).child(line.clone())))
            .child(scroll)
            .when(total > PATCH_PAGE_LINES, |body| body.child(
                div().flex().items_center().gap_1().p_1()
                    .children([
                        ("diff-prev", "前の行", page.checked_sub(1)),
                        ("diff-next", "次の行", (end < total).then_some(page + 1)),
                    ].into_iter().filter_map(|(id, label, target)| {
                        let target = target?;
                        let key = key.clone();
                        let sha = commit.map(str::to_owned);
                        Some(toolbar_button(id, label, label, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                let state = &mut root.project_git;
                                if let Some(sha) = &sha {
                                    state.flow.set_commit_page(sha, &key.0, target);
                                    cx.notify();
                                    return;
                                }
                                state.visible_display_mut().insert(key.clone(), FileDisplay { open: true, page: target });
                                state.list.0.scroll_to(gpui::ListOffset {
                                    item_ix: index,
                                    offset_in_item: px(0.),
                                });
                                cx.notify();
                            })))
                    }))))
            .into_any_element()
    }

    /// 開いているファイルの変更箇所へ順に移る。
    pub(super) fn step_diff_change(&mut self, forward: bool) {
        if self.panel_tab() != Some(PanelTab::Diff) || self.project_git.flow.history_open {
            return;
        }
        let state = &self.project_git;
        let Some(files) = &state.visible_files().data else { return };
        let rem = theme::text_rem_size(self.fill.prefs.text_size);
        let (line, hunk, file_head) = (
            theme::DIFF_LINE_H.to_pixels(rem), theme::DIFF_HUNK_H.to_pixels(rem), theme::DIFF_FILE_H.to_pixels(rem),
        );
        let mut targets = Vec::new();
        for (file_index, file) in files.iter().enumerate() {
            if !state.open(file, files.len()) {
                continue;
            }
            let Some(Ok(patch)) = state.patch(file) else { continue; };
            let filtered = self.fill.prefs.diff_ignore_whitespace.then(|| project_git::ignore_whitespace(patch));
            let patch = filtered.as_ref().unwrap_or(patch);
            let page = state.visible_display().get(&(file.path.clone(), file.untracked)).map_or(0, |display| display.page);
            let mut offset = file_head + line * patch.summary.len() as f32;
            for (hunk_index, lines) in page_slices(patch, page).1 {
                targets.push((file_index, hunk_index, offset));
                let rows = if self.fill.prefs.diff_split { project_git::split_rows(lines).len() } else { lines.len() };
                offset += hunk + line * rows as f32;
            }
        }
        let current = state.change_cursor;
        let target = if forward {
            targets.iter().find(|(file, hunk, _)| current.is_none_or(|cursor| (*file, *hunk) > cursor)).or(targets.first())
        } else {
            targets.iter().rev().find(|(file, hunk, _)| current.is_some_and(|cursor| (*file, *hunk) < cursor)).or(targets.last())
        };
        let Some(&(file, hunk, offset)) = target else { return };
        let state = &mut self.project_git;
        state.change_cursor = Some((file, hunk));
        state.list.0.scroll_to(gpui::ListOffset { item_ix: file, offset_in_item: offset });
    }

    pub(super) fn open_diff_file(&mut self, path: &Path) -> Result<(), String> {
        let project = self.terminal_project()?;
        let repo = &self.project_git.branches.as_ref().ok_or("Git リポジトリがありません")?.root;
        let repo = ProjectDirectory::new(repo, project.location.clone())?;
        let root = hisyocode_core::project_files::filesystem_root(&repo)?;
        self.load_file_view(&root.join(path))
    }

    fn diff_comment_path(&self, project: &ProjectDirectory, path: &Path) -> PathBuf {
        let Some(branches) = &self.project_git.branches else { return path.to_path_buf() };
        let repo = &branches.root;
        if let Ok(prefix) = repo.strip_prefix(&project.cwd) {
            return prefix.join(path);
        }
        if let Ok(suffix) = project.cwd.strip_prefix(repo) {
            if let Ok(relative) = path.strip_prefix(suffix) {
                return relative.to_path_buf();
            }
            return suffix.components().map(|_| "..").collect::<PathBuf>().join(path);
        }
        path.to_path_buf()
    }

    fn comment_at_diff_line(&mut self, path: &Path, line: u32, side: CommentSide, shift: bool) -> Result<(), String> {
        let project = self.terminal_project()?;
        let relative = self.diff_comment_path(&project, path);
        self.comment_at_line(project, relative, line, side, shift, |root, start, end| {
            let state = &root.project_git;
            let files = state.visible_files().data.as_ref()?;
            let patch = files.iter().rev().filter(|file| file.path == path)
                .find_map(|file| state.patch(file).and_then(Result::ok))?;
            let excerpt = patch.hunks.iter().flat_map(|hunk| &hunk.lines)
                .filter(|line| side_line(line, side).is_some_and(|line| (start..=end).contains(&line)))
                .take(6).map(|line| &line.text[..line.text.floor_char_boundary(400)])
                .collect::<Vec<_>>().join("\n");
            Some(excerpt)
        });
        Ok(())
    }

    pub(super) fn comment_at_line(
        &mut self, project: ProjectDirectory, path: PathBuf, line: u32, side: CommentSide, shift: bool,
        excerpt: impl FnOnce(&Self, u32, u32) -> Option<String>,
    ) {
        let anchor = self.project_git.comment_anchor.as_ref().filter(|(owner, anchor)| {
            shift && owner == &project && anchor.path == path && anchor.side == side
        });
        let first = anchor.map_or(line, |(_, anchor)| anchor.line);
        if anchor.is_none() {
            self.project_git.comment_anchor = Some((project.clone(), DiffLineAnchor { path: path.clone(), line, side }));
        }
        let (start_line, end) = (first.min(line), first.max(line));
        let end_line = (start_line != end).then_some(end);
        let excerpt = excerpt(self, start_line, end);
        let file = hisyocode_core::project_files::relative_label(&path);
        let position = end_line.map_or_else(|| format!("{file}:{start_line}"), |end| format!("{file}:{start_line}-{end}"));
        self.edit_settings_key("diff.comment");
        self.palette.argument_hint = Some(format!("{position} へコメント"));
        self.project_git.comment = Some(DiffCommentTarget { project, path, start_line, end_line, side: Some(side), excerpt });
    }

    pub(super) fn clear_diff_comment_target(&mut self) {
        self.project_git.comment = None;
    }

    pub(super) fn diff_comment_target(&self) -> Option<&DiffCommentTarget> {
        self.project_git.comment.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::InputHandler;
    use hisyocode_core::session::TurnStatus;

    fn git_fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
        fixture_git(&cwd, &["init", "-qb", "main"]);
        fixture_git(&cwd, &["config", "core.autocrlf", "false"]);
        fixture_git(&cwd, &["config", "user.name", "Test"]);
        fixture_git(&cwd, &["config", "user.email", "test@example.invalid"]);
        (dir, cwd)
    }

    fn fixture_git(cwd: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }

    fn fixture_session(cwd: &Path, id: &str) -> Session {
        let mut session = super::super::tests::session(id, "差分", TurnStatus::Completed);
        session.cwd = Some(cwd.to_owned());
        session
    }

    #[gpui::test]
    fn project_launch_preserves_membership_after_preparing_the_worktree(cx: &mut gpui::TestAppContext) {
        use crate::live::LivePanel;
        use hisyocode_core::{agent::{FakeScript, location::Location}, agent_projects, event_replay};

        let (_repo, cwd) = git_fixture();
        fixture_git(&cwd, &["commit", "--allow-empty", "-qm", "initial"]);
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(home.path(), "Release".into(), String::new(), "Review".into(), vec![
            agent_projects::ProjectFolder { location: Location::Native, remote: None, path: cwd.to_string_lossy().into_owned() },
        ]).unwrap();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.path().to_owned());
            root.term_base = Some(home.path().to_owned());
            let mut script = FakeScript::new("project-worktree-native");
            script.provider_id = Some("codex".into());
            root.live = LivePanel::fake(script);
            event_replay::persist_supervised(home.path().to_owned(), &root.live.supervisor_handle().unwrap());
            root.apply_agent_projects(super::super::projects::Projects::load(home.path()));
            root.open_project_thread(project.id.clone()).unwrap();
            root.project_git.fresh_primary = Some((root.primary_project().unwrap(), true));
            root.new_thread.worktree = Some(true);
            root
        });
        view.update(cx, |root, _| {
            assert!(root.fresh_worktree());
            root.type_text("Launch in worktree");
            root.dispatch("composer.send").unwrap();
            let threads = root.live.supervisor_handle().unwrap().list();
            assert_eq!(threads.len(), 1);
            let actual = PathBuf::from(&root.live.cwd);
            assert_ne!(actual, cwd);
            assert_eq!(fixture_git(&actual, &["rev-parse", "HEAD"]), fixture_git(&cwd, &["rev-parse", "HEAD"]));
            assert_eq!(agent_projects::project_of(home.path(), &ThreadKey::of_agent(&threads[0])).unwrap(), Some(project.id));
        });
    }

    #[gpui::test]
    fn project_git_tracking_uses_closed_interval_and_honors_dirty(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "poll-interval")]);
            root.list.select(0);
            root.sync_diff_project_target();
            let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
            let branches = project_git::branches(&project).unwrap().unwrap();
            root.project_git.flow.mark_baselined(&branches.root);
            root.project_git.flow.set_agent_prev(&branches.root, true);
            root.project_git.branches = Some(branches);
            root
        });
        for (open, picker, dirty, elapsed, expected) in [
            (false, false, false, 4, false),
            (false, false, false, 10, true),
            (false, false, true, 0, true),
            (false, true, false, 2, false),
            (false, true, false, 3, true),
            (true, false, false, 2, false),
            (true, false, false, 3, true),
        ] {
            view.update(cx, |root, cx| {
                if open {
                    root.show_panel_tab(PanelTab::Diff);
                    root.project_git.files.data = Some(Vec::new());
                }
                let state = &mut root.project_git;
                let branch = &state.branches.as_ref().unwrap().root;
                state.flow.set_agent_prev(branch, true);
                state.picker = picker;
                state.dirty = dirty;
                state.last_read = Some(Instant::now() - Duration::from_secs(elapsed));
                root.sync_project_git(cx);
                assert_eq!(root.project_git.reading, expected, "open={open} picker={picker} dirty={dirty} elapsed={elapsed}");
            });
            cx.run_until_parked();
        }
    }

    fn click_diff(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn project_git_ask_side_buttons_pass_panel_and_file_diffs(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
        let (_dir, cwd) = git_fixture();
        std::fs::write(cwd.join("a.txt"), "base\n").unwrap();
        fixture_git(&cwd, &["add", "--", "a.txt"]);
        fixture_git(&cwd, &["commit", "-qm", "initial"]);
        std::fs::write(cwd.join("a.txt"), "one change\n").unwrap();
        std::fs::write(cwd.join("b.txt"), "another change\n").unwrap();
        let session = fixture_session(&cwd, "diff-owner");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session]);
            root.live = super::super::LivePanel::fake(FakeScript::new("side-diff"));
            root.list.select(0);
            root.show_panel_tab(PanelTab::Diff);
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1000.)));
        view.update(cx, |root, cx| root.sync_project_git(cx));
        cx.run_until_parked();

        for (selector, question, all) in [
            ("diff-ask-side", "全体への質問", Some(true)),
            ("diff-file-ask-side-0", "ファイルへの質問", Some(false)),
            ("diff-file-ask-side-0", "添付を外した質問", None),
        ] {
            click_diff(cx, selector);
            if all.is_none() {
                click_diff(cx, "side-pending-diff-clear");
            }
            view.update(cx, |root, _| {
                assert!(root.side_session_shown());
                assert_eq!(root.focus, Focus::Side);
                assert!(root.side.draft.is_empty());
                root.side.draft = question.into();
                root.send_side_session().unwrap();
                let thread = root.side.thread.as_ref().unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                let prompt = loop {
                    let events = root.live.events_since(thread, 0).unwrap().events;
                    if let Some(text) = events.into_iter().find_map(|entry| match entry.event {
                        AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text.contains(question) => Some(text),
                        _ => None,
                    }) { break text; }
                    assert!(Instant::now() < deadline, "side prompt did not arrive");
                    std::thread::sleep(Duration::from_millis(20));
                };
                if let Some(all) = all {
                    assert!(prompt.contains("<hisyocode-diff-context") && prompt.contains("+one change"), "{prompt}");
                    assert_eq!(prompt.contains("+another change"), all, "{prompt}");
                } else {
                    assert_eq!(prompt, question);
                }
                root.discard_side_session().unwrap();
            });
            cx.run_until_parked();
        }
    }

    const REVIEW_FINDINGS: &str = r#"[
        {"severity":"high","file":"new.txt","line":175,"side":"new","title":"高の指摘","body":"後ろのページ"},
        {"severity":"medium","file":"new.txt","line":2,"side":"new","title":"送る指摘","body":"ここだけ直す"},
        {"severity":"low","file":"new.txt","line":1,"side":"new","title":"任意の指摘","body":"送らない"}
    ]"#;

    #[gpui::test]
    fn project_git_diff_review_runs_jumps_inserts_sends_and_rejects_stale_results(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
        let (_dir, cwd) = git_fixture();
        let home = tempfile::tempdir().unwrap();
        let contents: String = (1..=180).map(|n| format!("行 {n}\n")).collect();
        std::fs::write(cwd.join("new.txt"), contents).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.term_base = Some(home.path().to_owned());
            root.live = super::super::LivePanel::fake(FakeScript::new("diff-review-existing"));
            root.live.cwd = cwd.display().to_string();
            let id = root.live.start().unwrap();
            let mut session = fixture_session(&cwd, &id.0);
            session.agent = AgentKind::Other("fake".into());
            root.list = super::super::SessionList::new(vec![session, fixture_session(&cwd, "another-thread")]);
            root.list.select(0);
            root.project_git.review_completion = Some(|_, agent, _, _, prompt, secs, limit, _| {
                assert_eq!((agent, secs, limit), (&AgentKind::Claude, 120, 32 * 1024));
                assert!(prompt.contains("作業中") && prompt.contains("new.txt") && prompt.contains("new:175 +行 175"));
                Ok(REVIEW_FINDINGS.into())
            });
            root.dispatch("diff.openReview").unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(1000.)));
        view.update(cx, |root, cx| root.sync_project_git(cx));
        cx.run_until_parked();
        view.update(cx, |root, _| {
            let state = &root.project_git;
            let files = state.files.data.as_ref().unwrap();
            assert!(!state.open(&files[0], files.len()));
            assert!(state.patch(&files[0]).is_none());
        });
        click_diff(cx, "diff-review-run");
        view.update(cx, |root, cx| root.sync_diff_review(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(root.project_git.review.ran, "{:?}", root.last_error);
            assert_eq!(root.project_git.review.selected_ids, BTreeSet::from([0, 1]));
        });

        click_diff(cx, "diff-review-location-0");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            let state = &root.project_git;
            let display = &state.display[&(PathBuf::from("new.txt"), true)];
            assert!(display.open);
            assert_eq!(display.page, 1);
            assert_eq!(state.review.active_finding, Some(0));
        });
        let highlight = cx.debug_bounds("diff-review-highlight").unwrap();
        let viewport = view.read_with(cx, |root, _| root.project_git.list.0.viewport_bounds());
        assert!(highlight.top() < viewport.bottom() && highlight.bottom() > viewport.top(),
            "レビュー行 {highlight:?} が差分の表示範囲 {viewport:?} の外にあります");
        assert!(cx.debug_bounds("diff-inline-review-0").is_some());

        click_diff(cx, "diff-review-card-check-0");
        let (sent, received) = std::sync::mpsc::channel();
        let (supervisor, subscription, expected, owner, generation, thread) = view.update(cx, |root, _| {
            root.composer.set_draft("別の下書き");
            let (batch, expected) = root.review_fix_request().unwrap();
            assert_eq!(batch.ids, BTreeSet::from([1]));
            assert!(expected.contains("送る指摘") && !expected.contains("高の指摘") && !expected.contains("任意の指摘"));
            let supervisor = root.live.supervisor_handle().unwrap();
            let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
                if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                    sent.send((event.thread_id.clone(), text.clone())).unwrap();
                }
            }));
            let thread = root.list.selected_session().unwrap().id.0.clone();
            (supervisor, subscription, expected, batch.owner, batch.generation, thread)
        });

        click_diff(cx, "diff-review-insert");
        view.read_with(cx, |root, _| assert_eq!(root.composer.draft, format!("別の下書き\n\n{expected}")));
        view.update(cx, |root, _| {
            let key = root.selected_key().unwrap();
            root.turn_options.insert(key.clone(), hisyocode_core::agent::TurnOptions {
                model: Some("unsupported".into()), ..Default::default()
            });
            assert!(root.send_diff_review().is_err());
            assert_eq!(root.project_git.review.selected_ids, BTreeSet::from([1]));
            assert!(root.project_git.review.sent_ids.is_empty());
            assert!(received.try_recv().is_err());
            root.turn_options.remove(&key);
        });
        click_diff(cx, "diff-review-send");
        let (recipient, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
        assert_eq!((recipient.0, text), (thread, expected.clone()));
        supervisor.unsubscribe(subscription);
        view.update(cx, |root, cx| {
            assert_eq!(root.composer.draft, format!("別の下書き\n\n{expected}"));
            assert!(root.project_git.review.selected_ids.is_empty());
            assert_eq!(root.project_git.review.sent_ids, BTreeSet::from([1]));
            let other = root.list.sessions.iter().find(|row| row.id.0 == "another-thread").unwrap();
            root.select_key(&ThreadKey::of(other));
            root.finish_diff_review(&owner, generation, Err("古いエラー".into()));
            assert_ne!(root.last_error.as_deref(), Some("古いエラー"));
            root.sync_diff_review(cx);
            root.finish_diff_review(&owner, generation, diff_review::parse_findings(REVIEW_FINDINGS));
            assert!(root.project_git.review.findings.is_empty());
            assert!(!root.project_git.review.ran);
        });
    }

    #[gpui::test]
    fn project_git_diff_review_sends_to_the_selected_new_thread_provider(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, ProviderId};
        let (_dir, cwd) = git_fixture();
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.term_base = Some(home.path().to_owned());
            let mut script = FakeScript::new("diff-review-fresh");
            script.provider_id = Some("codex".into());
            root.live = super::super::LivePanel::fake(script);
            root.open_folder_path(&cwd).unwrap();
            root.new_thread.provider = Some(ProviderId("codex".into()));
            root.new_thread.worktree = Some(false);
            root.composer.set_draft("新規スレッドの下書き");
            root.open_diff_review(false, None).unwrap();
            let review = &mut root.project_git.review;
            let owner = review.owner.clone().unwrap();
            let generation = review.generation;
            review.scope = Some(DiffScope::Working);
            review.scope_label = "作業中".into();
            root.finish_diff_review(&owner, generation, diff_review::parse_findings(REVIEW_FINDINGS));
            root.project_git.review.selected_ids = BTreeSet::from([1]);
            root
        });
        let (sent, received) = std::sync::mpsc::channel();
        let (supervisor, subscription, expected, recipient) = view.update(cx, |root, _| {
            let (_, expected) = root.review_fix_request().unwrap();
            let supervisor = root.live.supervisor_handle().unwrap();
            let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
                if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                    sent.send((event.thread_id.clone(), text.clone())).unwrap();
                }
            }));
            root.send_diff_review().unwrap();
            let selected = root.list.selected_session().unwrap();
            assert_eq!(selected.agent, AgentKind::Codex);
            let recipient = selected.id.0.clone();
            assert!(root.project_git.review.selected_ids.is_empty());
            assert_eq!(root.project_git.review.sent_ids, BTreeSet::from([1]));
            root.open_new_thread().unwrap();
            assert_eq!(root.composer.draft, "新規スレッドの下書き");
            (supervisor, subscription, expected, recipient)
        });
        let (thread, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
        assert_eq!((thread.0, text), (recipient, expected));
        supervisor.unsubscribe(subscription);
    }

    #[gpui::test]
    fn project_git_diff_review_slash_palette_deep_commit_and_preview(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        let original: String = (1..=35).map(|n| format!("元の行 {n}\n")).collect();
        std::fs::write(cwd.join("tracked.txt"), &original).unwrap();
        fixture_git(&cwd, &["add", "tracked.txt"]);
        fixture_git(&cwd, &["commit", "-qm", "initial"]);
        let committed = original.replace("元の行 2\n", "コミットした行\n");
        std::fs::write(cwd.join("tracked.txt"), &committed).unwrap();
        fixture_git(&cwd, &["commit", "-qam", "review snapshot"]);
        std::fs::write(cwd.join("tracked.txt"), "現在の作業ツリー\n").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut row = fixture_session(&cwd, "review-commands");
            row.agent = AgentKind::Claude;
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.focus_composer();
            root.project_git.review_completion = Some(|_, agent, _, _, prompt, secs, _, _| {
                assert_eq!((agent, secs), (&AgentKind::Codex, 180));
                assert!(prompt.contains("コミット") && prompt.contains("+コミットした行"));
                assert!(!prompt.contains("現在の作業ツリー"));
                Ok(r#"[{"severity":"low","file":"tracked.txt","line":30,"side":"new","title":"コミット時の行","body":"確認"}]"#.into())
            });
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        view.update(cx, |root, cx| {
            assert!(crate::palette::commands().iter().any(|(id, _)| *id == "diff.openReview"));
            assert!(crate::palette::commands().iter().any(|(id, _)| *id == "diff.runReview"));
            for command in ["/code-review", "/agent-review"] {
                root.project_git.review.open = false;
                root.composer.set_draft(command);
                root.handle_key("enter").unwrap();
                assert!(root.composer.draft.is_empty());
                assert!(root.project_git.review.open);
                assert!(!root.project_git.review.queued);
            }
            root.dispatch("diff.openReview").unwrap();
            assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
            root.dispatch("diff.runReview").unwrap();
            assert!(root.project_git.review.queued);
            root.dispatch("diff.modeCommit").unwrap();
            root.composer.set_draft("/agent-review 念入り");
            root.handle_key("enter").unwrap();
            assert!(root.project_git.review.queued);
            assert_eq!(root.project_git.review.depth, ReviewDepth::Deep);
            root.sync_project_git(cx);
            root.sync_scoped_diff(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| root.sync_diff_review(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.project_git.review.selected_ids, BTreeSet::from([0]));
            assert!(root.project_git.review.scope_label.contains("review snapshot"));
        });
        click_diff(cx, "diff-review-location-0");
        view.update(cx, |root, cx| root.sync_file_preview(cx));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.file_view().unwrap().text, committed);
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("file-preview-target").is_some());
    }

    #[gpui::test]
    fn project_git_workspace_repo_switch_updates_diff_and_branches(cx: &mut gpui::TestAppContext) {
        let (_main_dir, main) = git_fixture();
        let (_extra_dir, extra) = git_fixture();
        for (cwd, file, branch) in [(&main, "main.txt", "main-branch"), (&extra, "extra.txt", "extra-branch")] {
            fixture_git(cwd, &["switch", "-qc", branch]);
            std::fs::write(cwd.join(file), "before\n").unwrap();
            fixture_git(cwd, &["add", file]);
            fixture_git(cwd, &["commit", "-qm", "initial"]);
            std::fs::write(cwd.join(file), "after\n").unwrap();
        }
        let session = fixture_session(&main, "workspace-diff");
        let key = ThreadKey::of(&session);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session]);
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "workspace".into(), folder: main.display().to_string(),
                additional_folders: vec![extra.display().to_string()], ..Default::default()
            });
            root.workspaces.threads.insert(key.clone(), 1);
            root.select_key(&key);
            root.show_panel_tab(PanelTab::Diff);
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.run_until_parked();
        let check = |root: &RootView, cwd: &Path, file: &str, branch: &str| {
            assert_eq!(root.primary_project().unwrap().cwd, main);
            assert_eq!(root.terminal_project().unwrap().cwd, cwd);
            assert!(root.project_git.project == root.project_target().ok());
            assert_eq!(root.project_git.branches.as_ref().unwrap().current.as_deref(), Some(branch));
            let files = root.project_git.files.data.as_ref().unwrap();
            assert_eq!(files.iter().map(|file| file.path.as_path()).collect::<Vec<_>>(), [Path::new(file)]);
            assert_eq!(root.project_git.commit.owner.as_ref().unwrap().project.cwd, cwd);
        };
        view.read_with(cx, |root, _| check(root, &main, "main.txt", "main-branch"));
        click_diff(cx, "diff-repo-switch");
        view.read_with(cx, |root, _| check(root, &extra, "extra.txt", "extra-branch"));
        view.update(cx, |root, cx| {
            root.dispatch("repos.switch").unwrap();
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| check(root, &main, "main.txt", "main-branch"));
    }

    #[gpui::test]
    fn project_git_whitespace_hides_hunk_actions_then_stages_original_patch(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        let path = cwd.join("file.txt");
        std::fs::write(&path, "before\n  indent\nlast\n").unwrap();
        fixture_git(&cwd, &["add", "--", "file.txt"]);
        fixture_git(&cwd, &["commit", "-qm", "initial"]);
        let changed = "after\n    indent\nlast\n";
        std::fs::write(&path, changed).unwrap();
        let (_view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "diff-whitespace")]);
            root.list.select(0);
            root.fill.prefs.diff_ignore_whitespace = true;
            root.select_diff_mode(DiffMode::Unstaged).unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("diff-file-ステージ").is_some());
        assert!(cx.debug_bounds("diff-hunk-ステージ").is_none());
        click_diff(cx, "diff-ignore-whitespace");
        click_diff(cx, "diff-hunk-ステージ");
        assert_eq!(fixture_git(&cwd, &["show", ":file.txt"]), changed);
        assert!(fixture_git(&cwd, &["diff", "--", "file.txt"]).is_empty());
    }

    #[gpui::test]
    fn project_git_discard_dialog_cancels_ignores_enter_and_applies_on_confirmation(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        let path = cwd.join("file.txt");
        std::fs::write(&path, "before\n").unwrap();
        fixture_git(&cwd, &["add", "--", "file.txt"]);
        fixture_git(&cwd, &["commit", "-qm", "initial"]);
        std::fs::write(&path, "after\n").unwrap();
        let first = fixture_session(&cwd, "diff-discard");
        let other = fixture_session(&cwd, "diff-discard-other");
        let first_key = ThreadKey::of(&first);
        let other_key = ThreadKey::of(&other);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![first, other]);
            root.select_key(&first_key);
            root.fill.prefs.diff_ignore_whitespace = false;
            root.select_diff_mode(DiffMode::Unstaged).unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.run_until_parked();
        click_diff(cx, "diff-hunk-破棄");
        cx.simulate_keystrokes("enter");
        view.read_with(cx, |root, _| {
            let pending = root.pending_confirm.as_ref().unwrap();
            assert_eq!(pending.command, DISCARD_CONFIRM);
            assert!(pending.detail.contains("file.txt\n@@"));
            assert!(pending.detail.contains("元に戻せません"));
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        click_diff(cx, "confirm-no");
        view.read_with(cx, |root, _| assert!(root.pending_confirm.is_none()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        click_diff(cx, "diff-hunk-破棄");
        view.update(cx, |root, cx| {
            root.select_key(&other_key);
            assert!(root.pending_confirm.is_none());
            root.select_key(&first_key);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        click_diff(cx, "diff-file-破棄");
        click_diff(cx, "confirm-yes");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            cx.run_until_parked();
            if !view.read_with(cx, |root, _| root.project_git.commit.running || root.project_git.commit.queued.is_some()) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "discard action did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before\n");
    }

    #[gpui::test]
    fn project_git_commit_editor_runs_commit_and_ignores_stale_thread_results(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        std::fs::write(cwd.join("file.txt"), "staged\n").unwrap();
        fixture_git(&cwd, &["add", "--", "file.txt"]);
        std::fs::write(cwd.join("file.txt"), "working\n").unwrap();
        let first = fixture_session(&cwd, "diff-commit");
        let other = fixture_session(&cwd, "diff-commit-other");
        let first_key = ThreadKey::of(&first);
        let other_key = ThreadKey::of(&other);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![first, other]);
            root.select_key(&first_key);
            root.show_panel_tab(PanelTab::Diff);
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.run_until_parked();
        click_diff(cx, "diff-commit-toggle");
        cx.simulate_input("変更を保存");
        cx.simulate_keystrokes("enter enter");
        let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "- さぶんをかくにん", None, window, cx);
            assert!(input.marked_text_range(window, cx).is_some());
            input.replace_text_in_range(None, "- 差分を確認", window, cx);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("\n- 別の行\n- 本文の続き".into()));
        });
        #[cfg(target_os = "macos")]
        cx.simulate_keystrokes("cmd-v");
        #[cfg(not(target_os = "macos"))]
        cx.simulate_keystrokes("ctrl-v");
        let message = "変更を保存\n\n- 差分を確認\n- 別の行\n- 本文の続き";
        view.read_with(cx, |root, _| assert_eq!(root.commit_message(), message));
        click_diff(cx, "diff-commit-submit");
        assert_eq!(fixture_git(&cwd, &["log", "-1", "--format=%B"]).trim_end(), message);
        assert_eq!(fixture_git(&cwd, &["show", "HEAD:file.txt"]), "staged\n");
        assert_eq!(std::fs::read_to_string(cwd.join("file.txt")).unwrap(), "working\n");
        view.update(cx, |root, _| {
            assert!(root.commit_message().is_empty());
            assert_eq!(root.project_git.staged_count, Some(0));
            let owner = root.project_git.commit.owner.clone().unwrap();
            let generation = root.project_git.commit.generation;
            root.project_git.repo_actions.insert(owner.project.key());
            root.select_key(&other_key);
            root.dispatch("diff.openCommit").unwrap();
            assert!(!root.diff_action_available());
            root.set_commit_message("別のスレッドの文案".into());
            root.finish_diff_action(&owner, generation, "別のスレッドの文案", true, false, Ok("前の文案".into()));
            assert_eq!(root.commit_message(), "別のスレッドの文案");
            root.project_git.repo_actions.insert(owner.project.key());
            root.finish_diff_action(&owner, generation, "別のスレッドの文案", false, true,
                Err(format!("{}: rejected", hisyocode_core::project_git::COMMITTED_PUSH_FAILED)));
            assert!(root.last_error.as_deref().is_some_and(|error| error.starts_with(hisyocode_core::project_git::COMMITTED_PUSH_FAILED)));
            assert!(root.diff_action_available());
            root.finish_diff_action(&owner, generation, "別のスレッドの文案", false, true, Ok("コミットしました".into()));
            assert_eq!(root.commit_message(), "別のスレッドの文案");
        });
    }

    #[gpui::test]
    fn project_git_scoped_modes_load_and_reject_stale_results(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
            assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-qb", "main"]);
        let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
        assert!(git_flow::log(&project, 50).unwrap().is_empty());
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        std::fs::write(cwd.join("tracked.txt"), "base\n").unwrap();
        git(&["add", "--", "tracked.txt"]);
        git(&["commit", "-qm", "initial"]);
        git(&["switch", "-qc", "topic"]);
        std::fs::write(cwd.join("committed.txt"), "committed change\n").unwrap();
        git(&["add", "--", "committed.txt"]);
        git(&["commit", "-qm", "topic change"]);

        let mut session = super::super::tests::session("scoped", "差分", TurnStatus::Completed);
        session.cwd = Some(cwd.clone());
        checkpoint::save(&cwd, &session.id, 0).unwrap();
        let mut no_checkpoint = session.turns[0].clone();
        no_checkpoint.index = 1;
        no_checkpoint.items.push(TurnItem::FileChange {
            path: "recorded.txt".into(), additions: Some(2), deletions: Some(1),
        });
        session.turns.push(no_checkpoint);
        std::fs::write(cwd.join("staged.txt"), "index change\n").unwrap();
        git(&["add", "--", "staged.txt"]);
        std::fs::write(cwd.join("tracked.txt"), "disk change\n").unwrap();
        std::fs::write(cwd.join("untracked.txt"), "untracked change\n").unwrap();

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root
        });
        for (command, mode, expected) in [
            ("diff.modeWorking", DiffMode::Working, vec!["staged.txt", "tracked.txt", "untracked.txt"]),
            ("diff.modeStaged", DiffMode::Staged, vec!["staged.txt"]),
            ("diff.modeUnstaged", DiffMode::Unstaged, vec!["tracked.txt", "untracked.txt"]),
            ("diff.modeTurn", DiffMode::Turn, vec![]),
            ("diff.modeBranch", DiffMode::Branch, vec!["committed.txt"]),
            ("diff.modeCommit", DiffMode::Commit, vec!["committed.txt"]),
        ] {
            view.update(cx, |root, cx| {
                root.dispatch(command).unwrap();
                root.sync_project_git(cx);
                root.sync_scoped_diff(cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |root, _| {
                assert_eq!(root.project_git.mode, mode);
                let files = root.project_git.visible_files().data.as_ref().unwrap();
                assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(), expected);
                if mode == DiffMode::Turn {
                    assert!(root.project_git.scoped_summary.as_ref().unwrap().contains("recorded.txt +2 -1"));
                }
                if mode == DiffMode::Branch {
                    assert_eq!(root.project_git.scoped_summary.as_deref(), Some("遅れ 0 / 先行 1"));
                }
            });
            if mode == DiffMode::Turn {
                view.update(cx, |root, cx| {
                    root.select_diff_choice(1);
                    root.sync_scoped_diff(cx);
                });
                cx.run_until_parked();
                view.read_with(cx, |root, _| {
                    let files = root.project_git.scoped_files.data.as_ref().unwrap();
                    assert_eq!(files.iter().map(|file| file.path.to_str().unwrap()).collect::<Vec<_>>(),
                        ["staged.txt", "tracked.txt", "untracked.txt"]);
                });
            }
        }

        view.update(cx, |root, cx| {
            let project = root.project_git.project.clone().unwrap();
            root.dispatch("diff.modeStaged").unwrap();
            let stale_generation = root.project_git.scoped_diff_generation;
            root.sync_scoped_diff(cx);
            root.dispatch("diff.modeUnstaged").unwrap();
            root.sync_scoped_diff(cx);
            assert!(!root.project_git.accept_scoped_diff(&project, DiffMode::Unstaged, stale_generation,
                ScopedDiffResult { choices: Vec::new(), selected: None, summary: None, files: Ok(Vec::new()) }));
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.project_git.scoped_files.data.as_ref().unwrap().len(), 2);
        });
    }

    #[gpui::test]
    fn a_failed_read_keeps_the_diff_and_the_way_it_is_shown(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(cwd.join(name), "before\n".repeat(60)).unwrap();
        }
        fixture_git(&cwd, &["add", "--", "a.txt", "b.txt", "c.txt"]);
        fixture_git(&cwd, &["commit", "-qm", "initial"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(cwd.join(name), "after\n".repeat(60)).unwrap();
        }
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "failed-read")]);
            root.list.select(0);
            root.select_diff_mode(DiffMode::Unstaged).unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        let read = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |root, cx| {
                root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
                root.sync_project_git(cx);
                root.sync_scoped_diff(cx);
            });
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        read(cx);
        read(cx);
        view.update(cx, |root, _| {
            root.toggle_diff_search();
            root.set_diff_search_query("after".into());
            root.project_git.list.0.scroll_to(gpui::ListOffset { item_ix: 1, offset_in_item: px(5.) });
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let check = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |root, _| {
            let state = &root.project_git;
            assert_eq!(state.mode, DiffMode::Unstaged);
            assert_eq!(state.search.query, "after");
            assert_eq!(state.search.hits.len(), 180);
            assert_eq!(state.branches.as_ref().map(|branches| branches.changed), Some(3));
            assert_eq!(root.working_diff_count(), Some(3));
            assert!(state.flow.state.is_some());
            assert_eq!(state.staged_count, Some(0));
            assert_eq!(state.list.0.logical_scroll_top().item_ix, 1);
        });
        check(cx);
        assert!(cx.debug_bounds("diff-error").is_none());

        let index = std::fs::read(cwd.join(".git/index")).unwrap();
        std::fs::write(cwd.join(".git/index"), "broken").unwrap();
        read(cx);
        check(cx);
        assert!(cx.debug_bounds("diff-error").is_some());
        std::fs::write(cwd.join(".git/index"), index).unwrap();
        read(cx);
        check(cx);
        view.read_with(cx, |root, _| assert!(root.project_git.scoped_files.error.is_none()));

        // タブを離れて戻っても、読み直しを待たずに前の差分を出す。
        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Files);
            root.sync_project_git(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            root.show_panel_tab(PanelTab::Diff);
            let state = &root.project_git;
            assert_eq!(state.mode, DiffMode::Unstaged);
            assert_eq!(state.search.query, "after");
            assert_eq!(state.list.0.item_count(), 3);
        });
        read(cx);
        check(cx);
    }

    #[gpui::test]
    fn reading_an_unchanged_repository_does_not_redraw_or_repeat_the_status(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        std::fs::write(cwd.join("a.txt"), "before\n").unwrap();
        fixture_git(&cwd, &["add", "--", "a.txt"]);
        fixture_git(&cwd, &["commit", "-qm", "initial"]);
        std::fs::write(cwd.join("a.txt"), "after\n").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "unchanged")]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Diff);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        let read = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |root, cx| {
                root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
                root.sync_project_git(cx);
            });
            cx.run_until_parked();
        };
        read(cx);
        view.update(cx, |root, cx| {
            // 差分と同じ git status の結果を使い、もう一度実行しない。
            root.refresh_git_background(cx);
            assert!(!root.refresh.git_busy);
            let status = root.git_status.as_ref().unwrap();
            assert_eq!(status.branch.as_deref(), Some("main"));
            assert_eq!(status.changes.iter().map(|change| change.path.as_str()).collect::<Vec<_>>(), ["a.txt"]);
        });
        read(cx);
        let count = super::super::root_regions::NotifyCount::watch(&view, cx);
        read(cx);
        assert_eq!(count.take(), (0, 0));
        std::fs::write(cwd.join("a.txt"), "after again\n").unwrap();
        read(cx);
        assert_eq!(count.take(), (0, 1));
        view.read_with(cx, |root, _| assert_eq!(root.working_diff_count(), Some(1)));
        read(cx);
        assert_eq!(count.take(), (0, 0));
    }

    #[gpui::test]
    fn the_staged_diff_follows_the_index_while_the_working_diff_is_unchanged(cx: &mut gpui::TestAppContext) {
        let (_dir, cwd) = git_fixture();
        let write = |text: &str, stage: bool| {
            std::fs::write(cwd.join("a.txt"), text).unwrap();
            if stage { fixture_git(&cwd, &["add", "--", "a.txt"]); }
        };
        write("before\n", true);
        fixture_git(&cwd, &["commit", "-qm", "initial"]);
        write("first\n", true);
        write("working\n", false);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![fixture_session(&cwd, "staged")]);
            root.list.select(0);
            root.select_diff_mode(DiffMode::Staged).unwrap();
            root
        });
        let staged = |cx: &mut gpui::VisualTestContext| {
            view.update(cx, |root, cx| {
                root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
                root.sync_project_git(cx);
            });
            cx.run_until_parked();
            view.read_with(cx, |root, _| root.project_git.scoped_files.data.as_ref().unwrap()[0].hunks[0].lines
                .iter().find(|line| line.mark == '+').unwrap().text.clone())
        };
        staged(cx);
        assert_eq!(staged(cx), "first");
        write("second\n", true);
        write("working\n", false);
        assert_eq!(staged(cx), "second");
    }

    #[gpui::test]
    fn project_git_scoped_refresh_keeps_branch_choice_and_search_position(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
            assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-qb", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        std::fs::write(cwd.join("base.txt"), "base\n").unwrap();
        git(&["add", "--", "base.txt"]);
        git(&["commit", "-qm", "initial"]);
        let project = ProjectDirectory::new(&cwd, Default::default()).unwrap();
        assert!(load_diff_choices(&project, DiffMode::Branch, None).unwrap().is_empty());
        git(&["branch", "aaa-release"]);
        git(&["switch", "-qc", "topic"]);
        std::fs::write(cwd.join("b.txt"), "find old\n").unwrap();
        std::fs::write(cwd.join("c.txt"), "keep here\n".repeat(100)).unwrap();
        git(&["add", "--", "b.txt", "c.txt"]);
        git(&["commit", "-qm", "topic change"]);

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = super::super::tests::session("refresh-scope", "差分", TurnStatus::Completed);
            session.cwd = Some(cwd.clone());
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.select_diff_mode(DiffMode::Branch).unwrap();
            root
        });
        view.update(cx, |root, cx| {
            root.sync_project_git(cx);
            root.sync_scoped_diff(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            let state = &root.project_git;
            let choices = state.choices.as_ref().unwrap();
            assert_eq!(choices[state.selected_choice.unwrap()].label, "main");
            let index = choices.iter().position(|choice| choice.label == "aaa-release").unwrap();
            root.select_diff_choice(index);
            root.sync_scoped_diff(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            root.toggle_diff_search();
            root.set_diff_search_query("find".into());
            let state = &mut root.project_git;
            assert_eq!(state.search.hits[0].preview, "find old");
            assert_eq!(state.search.selected, Some(0));
            state.scoped_display.get_mut(&(PathBuf::from("b.txt"), false)).unwrap().open = false;
            state.list.0.scroll_to(gpui::ListOffset { item_ix: 1, offset_in_item: px(5.) });
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| assert_eq!(root.project_git.list.0.logical_scroll_top().item_ix, 1));

        std::fs::write(cwd.join("a.txt"), "new file\n").unwrap();
        std::fs::write(cwd.join("b.txt"), "find new\n").unwrap();
        git(&["add", "--", "a.txt", "b.txt"]);
        git(&["commit", "-qm", "next change"]);
        git(&["branch", "new-base"]);
        view.update(cx, |root, cx| {
            root.project_git.last_read = Some(Instant::now() - Duration::from_secs(4));
            root.sync_project_git(cx);
            root.sync_scoped_diff(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let state = &root.project_git;
            assert_eq!(state.mode, DiffMode::Branch);
            assert_eq!(state.choices.as_ref().unwrap()[state.selected_choice.unwrap()].label, "aaa-release");
            assert!(state.choices.as_ref().unwrap().iter().any(|choice| choice.label == "new-base"));
            assert_eq!(state.search.query, "find");
            assert_eq!(state.search.hits.len(), 1);
            assert_eq!(state.search.hits[0].preview, "find new");
            assert!(!state.scoped_display[&(PathBuf::from("b.txt"), false)].open);
            let top = state.list.0.logical_scroll_top();
            assert_eq!(top.item_ix, 2);
            assert_eq!(top.offset_in_item, px(5.));
        });
    }

    #[gpui::test]
    fn project_git_diff_search_jumps_across_collapsed_files_and_pages(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = checkpoint::strip_verbatim(dir.path().canonicalize().unwrap());
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
            assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-qb", "main"]);
        let contents: String = (0..PATCH_PAGE_LINES + 10).map(|row| {
            if [5, PATCH_PAGE_LINES + 4].contains(&row) { "変更 Match\n".to_owned() } else { format!("{row}\n") }
        }).collect();
        std::fs::write(cwd.join("a.txt"), contents).unwrap();
        git(&["add", "--", "a.txt"]);
        std::fs::write(cwd.join("b.txt"), "変更 match\n新規だけ\n").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = super::super::tests::session("search-diff", "差分", TurnStatus::Completed);
            session.cwd = Some(cwd.clone());
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.dispatch("diff.search").unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        view.update(cx, |root, cx| root.sync_project_git(cx));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            let state = &root.project_git;
            let files = state.files.data.as_ref().unwrap();
            assert_eq!(files.len(), 2);
            assert!(files[1].untracked);
            assert!(!state.open(&files[1], files.len()) && state.patch(&files[1]).is_none());
            assert_eq!(root.input_target(), Some(InputField::DiffSearch));
            root.type_text("新規だけ");
            assert!(root.project_git.search.hits.is_empty());
            root.sync_project_git(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            let state = &root.project_git;
            assert_eq!(state.search.selected, Some(0));
            assert_eq!(state.search.hits[0].path, Path::new("b.txt"));
            assert!(state.display[&(PathBuf::from("b.txt"), true)].open);
            root.set_diff_search_query("変更 MATCH".into());
        });
        for (command, selected, file_index, page) in [
            (None, 0, 0, 0),
            (Some("diff.searchNext"), 1, 0, 1),
            (Some("diff.searchNext"), 2, 1, 0),
            (Some("diff.searchPrev"), 1, 0, 1),
        ] {
            view.update(cx, |root, cx| {
                if let Some(command) = command {
                    root.fill.prefs.diff_split = true;
                    root.dispatch(command).unwrap();
                }
                let state = &root.project_git;
                assert_eq!(state.search.hits.len(), 3);
                assert_eq!(state.search.selected, Some(selected));
                let hit = &state.search.hits[selected];
                assert_eq!(hit.file_index, file_index);
                let display = &state.display[&(hit.path.clone(), file_index == 1)];
                assert!(display.open);
                assert_eq!(display.page, page);
                assert_eq!(state.list.0.logical_scroll_top().item_ix, file_index);
                cx.notify();
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            assert!(cx.debug_bounds("diff-search-highlight").is_some());
        }
    }

    #[gpui::test]
    fn project_git_long_diff_lines_scroll_sideways_in_both_layouts(cx: &mut gpui::TestAppContext) {
        use crate::ui::scroll_tests::assert_scrolls_sideways;
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().canonicalize().unwrap();
        diff_comments::add_range(&cwd, &cwd, "src/a.rs", 9, None, Some(CommentSide::New), None, &"長いコメント".repeat(60)).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = super::super::tests::session("wide-diff", "差分", TurnStatus::Completed);
            session.cwd = Some(cwd.clone());
            let mut root = RootView::with_sessions(vec![session]);
            root.term_base = Some(cwd.clone());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Diff);
            root.refresh.frame.comment_cwd = Some(cwd.clone());
            root.refresh.frame.comments = diff_comments::list(&cwd, &cwd);
            root.project_git.project = root.project_target().ok();
            root.project_git.last_read = Some(Instant::now());
            root.project_git.set_files(vec![FileDiff {
                path: "src/a.rs".into(), deleted: false, untracked: false, added: 3, removed: 3,
                summary: Vec::new(),
                hunks: [8, 40].map(|start| project_git::Hunk {
                    header: format!("@@ -{start},3 +{start},3 @@"),
                    lines: (start..start + 3).map(|n| project_git::Line {
                        old: Some(n), new: None, mark: '-', text: format!("old {n} {}", "a".repeat(300)),
                    }).chain((start..start + 3).map(|n| project_git::Line {
                        old: None, new: Some(n), mark: '+', text: format!("new {n} {}", "b".repeat(n as usize * 10)),
                    })).collect(),
                }).into(),
            }], &mut Vec::new());
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        assert_scrolls_sideways(cx, "diff-lines", 0);
        view.update(cx, |root, cx| {
            root.fill.prefs.diff_split = true;
            cx.notify();
        });
        for column in [0, 1] {
            assert_scrolls_sideways(cx, "diff-split-lines", column);
        }
    }

    #[gpui::test]
    fn project_git_diff_comment_click_and_shift_save_range(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().canonicalize().unwrap();
        let path = PathBuf::from("src/a.rs");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = super::super::tests::session("diff", "差分", TurnStatus::Completed);
            session.cwd = Some(cwd.clone());
            let mut root = RootView::with_sessions(vec![session]);
            root.term_base = Some(cwd.clone());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Diff);
            root.project_git.project = root.project_target().ok();
            root.project_git.reading = true; // 用意した差分を読み直さない。
            root.project_git.set_files(vec![FileDiff {
                path: path.clone(), deleted: false, untracked: false, added: 3, removed: 3,
                summary: Vec::new(),
                hunks: vec![project_git::Hunk {
                    header: "@@ -8,3 +8,3 @@".into(),
                    lines: (8..=10).map(|n| project_git::Line {
                        old: Some(n), new: None, mark: '-', text: format!("old {n}"),
                    }).chain((8..=10).map(|n| project_git::Line {
                        old: None, new: Some(n), mark: '+', text: format!("new {n}"),
                    })).collect(),
                }],
            }], &mut Vec::new());
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        for (split, side, first, first_selector, last_selector) in [
            (false, "new", 10, "diff-comment-new-10", "diff-comment-new-8"),
            (true, "old", 8, "diff-comment-old-8", "diff-comment-old-10"),
        ] {
            view.update(cx, |root, cx| {
                root.fill.prefs.diff_split = split;
                cx.notify();
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let click = |cx: &mut gpui::VisualTestContext, selector, shift| {
                let row = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
                cx.simulate_click(row.center(), gpui::Modifiers { shift, ..Default::default() });
                cx.update(crate::ui_diagnostics::draw_for_bounds);
            };
            click(cx, first_selector, false);
            view.read_with(cx, |root, _| {
                let target = root.diff_comment_target().unwrap();
                assert_eq!((target.start_line, target.end_line), (first, None));
            });
            click(cx, last_selector, true);
            view.update(cx, |root, _| {
                let target = root.diff_comment_target().unwrap();
                assert_eq!((target.start_line, target.end_line), (8, Some(10)));
                assert_eq!(target.excerpt.as_deref(), Some(format!("{side} 8\n{side} 9\n{side} 10").as_str()));
                assert_eq!(root.palette.argument_hint.as_deref(), Some("src/a.rs:8-10 へコメント"));
                root.palette.query = format!("{side} のコメント");
                root.dispatch("diff.comment").unwrap();
            });
        }
        let comments = diff_comments::list(&cwd, &cwd);
        assert_eq!(comments.len(), 2);
        assert_eq!((comments[0].side, comments[1].side), (Some(CommentSide::New), Some(CommentSide::Old)));
        assert_eq!(comments[1].end_line, Some(10));
        assert_eq!(comments[1].excerpt.as_deref(), Some("old 8\nold 9\nold 10"));
    }

    #[gpui::test]
    fn project_git_diff_comment_location_previews_deleted_and_renamed_files(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let cwd = hisyocode_core::checkpoint::strip_verbatim(home.path().canonicalize().unwrap());
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").args(args).current_dir(&cwd).output().unwrap();
            assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        let original = "first\nsecond\nthird\n";
        git(&["init", "-q"]);
        std::fs::write(cwd.join("deleted.txt"), original).unwrap();
        std::fs::write(cwd.join("old.txt"), "original name\ndifferent text\n").unwrap();
        git(&["add", "--", "deleted.txt", "old.txt"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-qm", "fixture"]);
        std::fs::remove_file(cwd.join("deleted.txt")).unwrap();
        git(&["mv", "--", "old.txt", "renamed.txt"]);

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.term_base = Some(cwd.clone());
            root.open_folder_path(&cwd).unwrap();
            for file in ["deleted.txt", "renamed.txt"] {
                diff_comments::add_range(&cwd, &cwd, file, 2, None, Some(CommentSide::Old), None, "確認").unwrap();
            }
            root.refresh.frame.comment_cwd = Some(cwd.clone());
            root.refresh.frame.comments = diff_comments::list(&cwd, &cwd);
            root.show_panel_tab(PanelTab::Diff);
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        for (selector, path, text) in [
            ("diff-comment-location-c1", "deleted.txt", original),
            ("diff-comment-location-c2", "renamed.txt", "original name\ndifferent text\n"),
        ] {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let bounds = cx.debug_bounds(selector).unwrap();
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            view.update(cx, |root, cx| root.sync_file_preview(cx));
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            view.read_with(cx, |root, _| {
                let file = root.file_view().unwrap_or_else(|| panic!("{:?}", root.last_error));
                assert_eq!(file.path, cwd.join(path));
                assert_eq!(file.text, text);
            });
            assert!(cx.debug_bounds("file-preview-target").is_some());
        }
    }

    #[test]
    fn returning_untracked_file_starts_closed() {
        let path = PathBuf::from("new.txt");
        let file = || FileDiff {
            path: path.clone(), deleted: false, untracked: true, added: 1, removed: 0,
            hunks: Vec::new(), summary: Vec::new(),
        };
        let mut state = ProjectGit::default();
        let mut reload = Vec::new();
        state.set_files(vec![file()], &mut reload);
        state.display.insert((path.clone(), true), FileDisplay { open: true, page: 1 });
        state.set_files(vec![file()], &mut reload);
        assert!(state.open(&file(), 1));
        state.set_files(Vec::new(), &mut reload);
        state.set_files(vec![file()], &mut reload);
        assert!(!state.open(&file(), 1));
    }

    #[test]
    fn diff_visibility_is_shared_between_projects() {
        let session = |id: &str, cwd: &str| {
            let mut session = super::super::tests::session(id, id, TurnStatus::Completed);
            session.cwd = Some(cwd.into());
            session
        };
        let sessions = vec![session("one", "/project/one"), session("same", "/project/one"), session("two", "/project/two")];
        let mut root = RootView::with_sessions(sessions.clone());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Diff);
        root.list.select(1);
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        root.list.select(2);
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        root.list.select(0);
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        root.toggle_right_panel();
        assert_eq!(root.panel_tab(), None);
        root.toggle_right_panel();
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        assert_eq!(RootView::with_sessions(sessions).panel_tab(), None);
    }
}

/// 起点の表示名。ローカルブランチは名前、コミットは先頭 8 文字。
fn base_label(base: &str) -> &str {
    let name = base.strip_prefix("refs/heads/").unwrap_or(base);
    if name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit()) { &name[..8] } else { name }
}
