use super::*;

impl DiffCommentBatch {
    pub(super) fn log_result(&self, result: &str) {
        hisyocode_core::dlog::kv("diff.comment.send", &[
            ("cwd", &self.cwd.to_string_lossy()),
            ("count", &self.comments.len().to_string()),
            ("result", result),
            ("ms", &self.started.elapsed().as_millis().to_string()),
        ]);
    }
}

pub(super) enum DiffPromptBatch {
    Comments(DiffCommentBatch),
    Review(project_git::DiffReviewBatch),
    GithubFix(github_panel::FixSend),
}

impl DiffPromptBatch {
    pub(super) fn log_result(&self, result: &str) {
        match self {
            Self::Comments(batch) => batch.log_result(result),
            Self::Review(batch) => batch.log_result(result),
            Self::GithubFix(batch) => batch.log_result(result),
        }
    }
}

pub(super) struct ComposerSend {
    pub(super) job: refresh::ThreadJob<(AcceptedPrompt, Option<String>)>,
    pub(super) draft: Option<PromptStash>,
    pub(super) pending: Option<usize>,
    pub(super) open_new: bool,
    pub(super) diff_prompt: Option<DiffPromptBatch>,
}
