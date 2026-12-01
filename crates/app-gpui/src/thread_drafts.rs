use std::collections::BTreeMap;

use hisyocode_core::threads::ThreadKey;

use super::{PromptStash, RootView};

/// 送信欄の下書きの持ち主。新規スレッドの送信欄も一つの持ち主として扱う。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DraftSlot {
    Fresh,
    Thread(ThreadKey),
}

/// スレッドごとの下書き。送信欄に出ていない持ち主の分だけを持つ。
#[derive(Default)]
pub(crate) struct ThreadDrafts {
    owner: Option<DraftSlot>,
    saved: BTreeMap<DraftSlot, PromptStash>,
}

impl RootView {
    fn displayed_draft_slot(&self) -> Option<DraftSlot> {
        if self.new_composer() {
            return Some(DraftSlot::Fresh);
        }
        self.displayed_key().map(DraftSlot::Thread)
    }

    /// 選択を変える前に、いまの送信欄がどのスレッドのものかを決めておく。
    pub(super) fn claim_thread_draft(&mut self) {
        if self.thread_drafts.owner.is_none() {
            self.thread_drafts.owner = self.displayed_draft_slot();
        }
    }

    /// 表示中のスレッドが変わったら、送信欄の下書きをそのスレッドのものに入れ替える。
    pub(super) fn sync_thread_draft(&mut self) {
        let Some(next) = self.displayed_draft_slot() else { return };
        let Some(owner) = self.thread_drafts.owner.clone() else {
            self.thread_drafts.owner = Some(next);
            return;
        };
        if owner == next {
            return;
        }
        if self.queue_editing.is_some() {
            self.cancel_queue_edit();
        }
        let incoming = self.thread_drafts.saved.remove(&next).unwrap_or_default();
        let outgoing = self.composer.swap_draft(incoming);
        if !outgoing.draft.is_empty() || !outgoing.attachments.is_empty() {
            self.thread_drafts.saved.insert(owner, outgoing);
        }
        self.thread_drafts.owner = Some(next);
        self.reset_composer_input();
    }

    /// いまの送信欄の中身を、そのまま指定のスレッドのものにする。
    pub(super) fn adopt_thread_draft(&mut self, key: ThreadKey) {
        self.thread_drafts.owner = Some(DraftSlot::Thread(key));
    }

    /// 送った文が新規スレッドの下書きに残っていたら消す。
    pub(super) fn discard_sent_fresh_draft(&mut self, sent: &PromptStash) {
        if self.thread_drafts.saved.get(&DraftSlot::Fresh) == Some(sent) {
            self.thread_drafts.saved.remove(&DraftSlot::Fresh);
        }
    }
}
