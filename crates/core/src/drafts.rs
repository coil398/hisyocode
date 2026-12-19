//! 送信欄の下書きの保存。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// ディスクに置く下書き 1 件。添付はパスだけ持ち、読み戻すときに大きさを取り直す。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDraft {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<PathBuf>,
}

pub type DraftFile = BTreeMap<String, SavedDraft>;

fn drafts_path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("drafts.json")
}

pub fn load_drafts(home: &Path) -> DraftFile {
    std::fs::read_to_string(drafts_path(home))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_drafts(home: &Path, drafts: &DraftFile) -> Result<(), String> {
    let dest = drafts_path(home);
    let dir = dest
        .parent()
        .ok_or_else(|| "保存先がありません".to_string())?;
    crate::events::ensure_dir(dir).map_err(str::to_owned)?;
    let bytes = serde_json::to_vec_pretty(drafts).map_err(|e| e.to_string())?;
    crate::events::save_atomic(dir, &dest, &bytes).map_err(str::to_owned)
}
