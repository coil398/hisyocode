use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use hisyocode_core::threads::ThreadKey;
use serde::{Deserialize, Serialize};

use super::{Attachment, PromptStash, RootView};

/// 送信欄の下書きの持ち主。新規スレッドの送信欄も一つの持ち主として扱う。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DraftSlot {
    Fresh,
    Thread(ThreadKey),
}

impl DraftSlot {
    fn file_key(&self) -> String {
        match self {
            Self::Fresh => "fresh".into(),
            Self::Thread(key) => format!("thread:{}", key.0),
        }
    }

    fn from_file_key(raw: &str) -> Option<Self> {
        if raw == "fresh" {
            return Some(Self::Fresh);
        }
        raw.strip_prefix("thread:").map(|key| Self::Thread(ThreadKey(key.to_owned())))
    }
}

/// ディスクに置く下書き 1 件。添付はパスだけ持ち、読み戻すときに大きさを取り直す。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SavedDraft {
    #[serde(default)]
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<PathBuf>,
}

type DraftFile = BTreeMap<String, SavedDraft>;
type StashFile = Vec<SavedDraft>;

#[derive(Clone)]
struct DraftSave {
    drafts: DraftFile,
    stashes: StashFile,
}

fn drafts_path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("drafts.json")
}

fn stashes_path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("prompt-stashes.json")
}

fn load_drafts(home: &Path) -> DraftFile {
    std::fs::read_to_string(drafts_path(home))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_drafts(home: &Path, drafts: &DraftFile) -> Result<(), String> {
    let dest = drafts_path(home);
    let dir = dest.parent().ok_or_else(|| "保存先がありません".to_string())?;
    hisyocode_core::events::ensure_dir(dir).map_err(str::to_owned)?;
    let bytes = serde_json::to_vec_pretty(drafts).map_err(|e| e.to_string())?;
    hisyocode_core::events::save_atomic(dir, &dest, &bytes).map_err(str::to_owned)
}

fn load_stashes(home: &Path) -> StashFile {
    std::fs::read_to_string(stashes_path(home))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_stashes(home: &Path, stashes: &StashFile) -> Result<(), String> {
    let dest = stashes_path(home);
    let dir = dest.parent().ok_or_else(|| "保存先がありません".to_string())?;
    hisyocode_core::events::ensure_dir(dir).map_err(str::to_owned)?;
    let bytes = serde_json::to_vec_pretty(stashes).map_err(|e| e.to_string())?;
    hisyocode_core::events::save_atomic(dir, &dest, &bytes).map_err(str::to_owned)
}

fn saved_draft(stash: &PromptStash) -> Option<SavedDraft> {
    if stash.draft.is_empty() && stash.attachments.is_empty() {
        return None;
    }
    Some(SavedDraft {
        text: stash.draft.clone(),
        attachments: stash.attachments.iter().map(|item| item.path.clone()).collect(),
    })
}

fn prompt_stash(saved: SavedDraft) -> PromptStash {
    let attachments = saved
        .attachments
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok()?;
            if meta.is_dir() {
                Some(Attachment { path, bytes: 0, is_dir: true })
            } else if meta.is_file() {
                Some(Attachment { path, bytes: meta.len(), is_dir: false })
            } else {
                None
            }
        })
        .collect();
    PromptStash { draft: saved.text, attachments }
}

/// 下書きを書き出す専用スレッド。打鍵ごとに最新だけを書く。
struct DraftWriter {
    sender: Option<mpsc::Sender<DraftSave>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl DraftWriter {
    fn start(home: PathBuf, mut written: DraftSave) -> Self {
        let (sender, receiver) = mpsc::channel::<DraftSave>();
        let worker = std::thread::Builder::new()
            .name("draft-writer".into())
            .spawn(move || {
                while let Ok(mut save) = receiver.recv() {
                    while let Ok(newer) = receiver.try_recv() {
                        save = newer;
                    }
                    if save.drafts != written.drafts {
                        if let Err(error) = save_drafts(&home, &save.drafts) {
                            hisyocode_core::dlog::err("drafts.save", &error);
                        }
                        written.drafts = save.drafts;
                    }
                    if save.stashes != written.stashes {
                        if let Err(error) = save_stashes(&home, &save.stashes) {
                            hisyocode_core::dlog::err("prompt_stashes.save", &error);
                        }
                        written.stashes = save.stashes;
                    }
                }
            })
            .ok();
        Self { sender: Some(sender), worker }
    }
}

impl Drop for DraftWriter {
    fn drop(&mut self) {
        drop(self.sender.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// スレッドごとの下書き。送信欄に出ていない持ち主の分だけを持つ。
#[derive(Default)]
pub(crate) struct ThreadDrafts {
    owner: Option<DraftSlot>,
    saved: BTreeMap<DraftSlot, PromptStash>,
    restored_replies: BTreeMap<DraftSlot, String>,
    writer: Option<DraftWriter>,
    written: DraftFile,
    written_stashes: StashFile,
}

/// アプリを閉じるときに書き残しを待つための持ち手。
pub(crate) struct DraftFlush(#[allow(dead_code)] Option<DraftWriter>);

impl RootView {
    fn displayed_draft_slot(&self) -> Option<DraftSlot> {
        if self.new_composer() {
            return Some(DraftSlot::Fresh);
        }
        self.displayed_key().map(DraftSlot::Thread)
    }

    fn ordinary_composer_draft(&self) -> PromptStash {
        if let Some(edit) = &self.queue_editing {
            return if edit.previous_was_secret { PromptStash::default() } else { edit.previous.clone() };
        }
        let secret = self.composer_secret() || self.text_input.composer_secret.get();
        if secret {
            PromptStash::default()
        } else {
            PromptStash { draft: self.composer.draft.clone(), attachments: self.composer.attachments.clone() }
        }
    }

    pub(super) fn conversation_draft(&self, key: &ThreadKey) -> PromptStash {
        if self.displayed_key().as_ref() == Some(key) {
            let secret = self.queue_editing.as_ref().map_or_else(
                || self.composer_secret() || self.text_input.composer_secret.get(),
                |edit| edit.previous_was_secret,
            );
            if secret {
                if let Some(saved) = self.thread_drafts.saved.get(&DraftSlot::Thread(key.clone())) {
                    return saved.clone();
                }
            }
            return self.ordinary_composer_draft();
        }
        self.thread_drafts.saved.get(&DraftSlot::Thread(key.clone())).cloned().unwrap_or_default()
    }

    pub(super) fn save_conversation_draft(&mut self, key: &ThreadKey, stash: PromptStash) {
        let slot = DraftSlot::Thread(key.clone());
        if self.displayed_key().as_ref() == Some(key) {
            if let Some(edit) = self.queue_editing.as_mut().filter(|edit| !edit.previous_was_secret) {
                edit.previous = stash;
            } else if self.queue_editing.is_some() || self.composer_secret() || self.text_input.composer_secret.get() {
                // Keep the ordinary draft separate while the composer holds a secret answer.
                self.thread_drafts.saved.insert(slot, stash);
            } else if self.composer.draft != stash.draft || self.composer.attachments != stash.attachments {
                self.composer.swap_draft(stash);
                self.reset_composer_input();
            }
        } else if stash.draft.is_empty() && stash.attachments.is_empty() {
            self.thread_drafts.saved.remove(&slot);
            self.thread_drafts.restored_replies.remove(&slot);
        } else {
            self.thread_drafts.saved.insert(slot, stash);
        }
    }

    pub(super) fn conversation_reply(&self, key: &ThreadKey) -> Option<&String> {
        if self.displayed_key().as_ref() == Some(key) {
            self.composer.reply.as_ref()
        } else {
            self.thread_drafts.restored_replies.get(&DraftSlot::Thread(key.clone()))
        }
    }

    pub(super) fn restore_remote_conversation_draft(&mut self, key: &ThreadKey, draft: PromptStash, reply: Option<String>) {
        if self.conversation_draft(key) != PromptStash::default() || self.conversation_reply(key).is_some() {
            return;
        }
        self.save_conversation_draft(key, draft);
        if let Some(reply) = reply {
            if self.displayed_key().as_ref() == Some(key)
                && self.queue_editing.is_none() && !self.composer_secret() && !self.text_input.composer_secret.get()
            {
                self.composer.reply = Some(reply);
            } else {
                self.thread_drafts.restored_replies.insert(DraftSlot::Thread(key.clone()), reply);
            }
        }
        self.persist_thread_drafts();
    }

    pub(super) fn clear_conversation_draft(&mut self, key: &ThreadKey, draft: &str, attachments: Option<&[super::Attachment]>) {
        let slot = DraftSlot::Thread(key.clone());
        if self.thread_drafts.saved.get(&slot).is_some_and(|saved| {
            saved.draft == draft && attachments.is_none_or(|attachments| saved.attachments == attachments)
        }) {
            self.thread_drafts.saved.remove(&slot);
            self.thread_drafts.restored_replies.remove(&slot);
        }
    }

    /// 前回の下書きを読み戻し、以後は変わるたびにディスクへ書く。
    pub(super) fn start_draft_store(&mut self, home: &Path) {
        let file = load_drafts(home);
        let stashes = load_stashes(home);
        self.composer.set_prompt_stashes(stashes.iter().cloned().map(prompt_stash)
            .filter(|stash| !stash.draft.trim().is_empty() || !stash.attachments.is_empty()).collect());
        for (raw, saved) in file.clone() {
            let Some(slot) = DraftSlot::from_file_key(&raw) else { continue };
            self.thread_drafts.saved.entry(slot).or_insert_with(|| prompt_stash(saved));
        }
        self.thread_drafts.written = file.clone();
        self.thread_drafts.written_stashes = stashes.clone();
        self.thread_drafts.writer = Some(DraftWriter::start(home.to_path_buf(), DraftSave { drafts: file, stashes }));
        if self.thread_drafts.owner.is_none() {
            if let Some(slot) = self.displayed_draft_slot() {
                self.take_first_owner(slot);
            }
        }
    }

    pub(super) fn take_draft_flush(&mut self) -> DraftFlush {
        self.persist_thread_drafts();
        DraftFlush(self.thread_drafts.writer.take())
    }

    pub(super) fn restore_delegation_draft(&mut self, key: &ThreadKey, draft: &str, reply: Option<&str>) -> bool {
        if self.displayed_key().as_ref() == Some(key) {
            if !self.composer.draft.is_empty() || !self.composer.attachments.is_empty()
                || self.queue_editing.is_some() || self.composer.reply.is_some() {
                return false;
            }
            self.composer.set_draft(draft);
            self.composer.reply = reply.map(str::to_owned);
            self.reset_composer_input();
        } else {
            let key = DraftSlot::Thread(key.clone());
            let std::collections::btree_map::Entry::Vacant(slot) = self.thread_drafts.saved.entry(key.clone()) else {
                return false;
            };
            slot.insert(PromptStash { draft: draft.into(), attachments: Vec::new() });
            if let Some(reply) = reply {
                self.thread_drafts.restored_replies.insert(key, reply.to_owned());
            }
        }
        self.persist_thread_drafts();
        true
    }

    /// いまの下書き一式が前回書いたものと違えば書き出しに回す。
    pub(super) fn persist_thread_drafts(&mut self) {
        let Some(writer) = &self.thread_drafts.writer else { return };
        let mut file: DraftFile = self
            .thread_drafts
            .saved
            .iter()
            .filter_map(|(slot, stash)| Some((slot.file_key(), saved_draft(stash)?)))
            .collect();
        let current = self.thread_drafts.owner.clone().or_else(|| self.displayed_draft_slot());
        if let Some(slot) = current {
            let stash = match &slot {
                DraftSlot::Thread(key) if self.displayed_key().as_ref() == Some(key) => self.conversation_draft(key),
                _ => self.ordinary_composer_draft(),
            };
            match saved_draft(&stash) {
                Some(saved) => {
                    file.insert(slot.file_key(), saved);
                }
                None => {
                    file.remove(&slot.file_key());
                }
            }
        }
        let stashes: StashFile = self.composer.prompt_stashes().iter().filter_map(saved_draft).collect();
        if file == self.thread_drafts.written && stashes == self.thread_drafts.written_stashes {
            return;
        }
        if let Some(sender) = &writer.sender {
            let _ = sender.send(DraftSave { drafts: file.clone(), stashes: stashes.clone() });
        }
        self.thread_drafts.written = file;
        self.thread_drafts.written_stashes = stashes;
    }

    /// 持ち主が決まっていない送信欄を初めて持たせる。空なら保存してあった下書きを出す。
    fn take_first_owner(&mut self, slot: DraftSlot) {
        if self.composer.draft.is_empty() && self.composer.attachments.is_empty() {
            if let Some(saved) = self.thread_drafts.saved.remove(&slot) {
                self.composer.swap_draft(saved);
                self.composer.reply = self.thread_drafts.restored_replies.remove(&slot);
                self.reset_composer_input();
            }
        } else {
            self.thread_drafts.saved.remove(&slot);
            self.thread_drafts.restored_replies.remove(&slot);
        }
        self.thread_drafts.owner = Some(slot);
    }

    /// 選択を変える前に、いまの送信欄がどのスレッドのものかを決めておく。
    pub(super) fn claim_thread_draft(&mut self) {
        if self.thread_drafts.owner.is_none() {
            if let Some(slot) = self.displayed_draft_slot() {
                self.take_first_owner(slot);
            }
        }
    }

    /// 表示中のスレッドが変わったら、送信欄の下書きをそのスレッドのものに入れ替える。
    pub(super) fn sync_thread_draft(&mut self) {
        let Some(next) = self.displayed_draft_slot() else { return };
        let Some(owner) = self.thread_drafts.owner.clone() else {
            self.take_first_owner(next);
            return;
        };
        if owner == next {
            return;
        }
        let secret_edit = self.queue_editing.as_ref().is_some_and(|edit| edit.previous_was_secret);
        if self.queue_editing.is_some() {
            self.cancel_queue_edit();
        }
        let incoming = self.thread_drafts.saved.remove(&next).unwrap_or_default();
        let secret = self.text_input.composer_secret.get();
        let mut outgoing = self.composer.swap_draft(incoming);
        self.composer.reply = self.thread_drafts.restored_replies.remove(&next);
        if secret {
            outgoing = PromptStash::default();
        }
        if !secret_edit && (!outgoing.draft.is_empty() || !outgoing.attachments.is_empty()) {
            self.thread_drafts.saved.insert(owner, outgoing);
        }
        self.thread_drafts.owner = Some(next);
        self.reset_composer_input();
    }

    /// いまの送信欄の中身を、そのまま指定のスレッドのものにする。
    pub(super) fn adopt_thread_draft(&mut self, key: ThreadKey) {
        self.thread_drafts.owner = Some(DraftSlot::Thread(key));
    }

    pub(super) fn recover_fresh_draft(&mut self, draft: PromptStash) {
        if self.new_thread.open {
            self.restore_sent_draft(draft);
        } else {
            let saved = self.thread_drafts.saved.entry(DraftSlot::Fresh).or_default();
            *saved = super::pending_prompt::merge_recovered_draft(draft, std::mem::take(saved));
        }
    }

    /// 送った文が新規スレッドの下書きに残っていたら消す。
    pub(super) fn discard_sent_fresh_draft(&mut self, sent: &PromptStash) {
        if self.thread_drafts.saved.get(&DraftSlot::Fresh) == Some(sent) {
            self.thread_drafts.saved.remove(&DraftSlot::Fresh);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_survive_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.start_draft_store(home.path());
        root.composer.set_draft("書きかけ");
        root.thread_drafts.saved.insert(
            DraftSlot::Thread(ThreadKey("claude/abc".into())),
            PromptStash { draft: "別スレッド".into(), attachments: Vec::new() },
        );
        root.persist_thread_drafts();
        drop(root.take_draft_flush());

        let mut restored = RootView::with_sessions(Vec::new());
        restored.start_draft_store(home.path());
        assert_eq!(restored.composer.draft, "書きかけ");
        assert_eq!(
            restored.thread_drafts.saved.get(&DraftSlot::Thread(ThreadKey("claude/abc".into()))).map(|s| s.draft.as_str()),
            Some("別スレッド"),
        );

        restored.composer.set_draft("");
        drop(restored.take_draft_flush());
        assert!(!load_drafts(home.path()).contains_key("fresh"));
    }

    #[test]
    fn prompt_stashes_survive_a_restart_with_attachments() {
        let home = tempfile::tempdir().unwrap();
        let attachment = home.path().join("note.txt");
        std::fs::write(&attachment, "添付").unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.start_draft_store(home.path());
        root.composer.set_draft("一つ目");
        root.composer.attach(&attachment).unwrap();
        root.composer.stash_prompt().unwrap();
        root.composer.set_draft("二つ目");
        root.composer.stash_prompt().unwrap();
        root.persist_thread_drafts();
        drop(root.take_draft_flush());

        let mut restored = RootView::with_sessions(Vec::new());
        restored.start_draft_store(home.path());
        assert_eq!(restored.composer.prompt_stashes().len(), 2);
        assert_eq!(restored.composer.prompt_stashes()[0].draft, "二つ目");
        assert_eq!(restored.composer.prompt_stashes()[1].draft, "一つ目");
        assert_eq!(restored.composer.prompt_stashes()[1].attachments[0].path, attachment);
        drop(restored.take_draft_flush());
    }

    #[test]
    fn prompt_stashes_restore_folder_attachments() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("folder.png");
        std::fs::create_dir(&folder).unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.start_draft_store(home.path());
        root.composer.attach(&folder).unwrap();
        root.composer.stash_prompt().unwrap();
        root.persist_thread_drafts();
        drop(root.take_draft_flush());

        let mut restored = RootView::with_sessions(Vec::new());
        restored.start_draft_store(home.path());
        let attachment = &restored.composer.prompt_stashes()[0].attachments[0];
        assert_eq!(attachment.path, folder);
        assert!(attachment.is_dir);
        assert!(!attachment.is_image());
        drop(restored.take_draft_flush());
    }

    #[test]
    fn missing_attachment_only_stash_is_removed_when_loading() {
        let home = tempfile::tempdir().unwrap();
        let path = stashes_path(home.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"[{"text":"","attachments":["/missing/attachment.txt"]}]"#).unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.start_draft_store(home.path());
        assert!(root.composer.prompt_stashes().is_empty());
        root.persist_thread_drafts();
        drop(root.take_draft_flush());
        assert_eq!(load_stashes(home.path()), Vec::new());
    }

    #[test]
    fn a_secret_draft_does_not_follow_a_thread_switch_to_disk() {
        use hisyocode_core::session::TurnStatus;
        let home = tempfile::tempdir().unwrap();
        let rows = ["a", "b"].map(|id| crate::root::tests::session(id, id, TurnStatus::Completed)).to_vec();
        let mut root = RootView::with_sessions(rows);
        root.start_draft_store(home.path());
        root.list.select(0);
        root.sync_thread_draft();
        root.composer.set_draft("sk-secret-value");
        root.text_input.composer_secret.set(true);
        root.list.select(1);
        root.sync_thread_draft();
        root.persist_thread_drafts();
        drop(root.take_draft_flush());
        assert!(root.thread_drafts.saved.values().all(|stash| stash.draft.is_empty()));
        assert!(!serde_json::to_string(&load_drafts(home.path())).unwrap().contains("sk-secret-value"));
    }
}
