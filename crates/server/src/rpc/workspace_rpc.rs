//! worktree / scratch の手動作成と削除。自動削除はしない。

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

use crate::backend::Backend;
use crate::{fail, json_ok, RpcResponse};

#[derive(Debug, Deserialize)]
struct WorktreeBody {
    repo: String,
    branch: String,
}

#[derive(Debug, Deserialize)]
struct ScratchBody {
    id: String,
}

#[derive(Debug, Deserialize)]
struct RemoveBody {
    path: String,
}

fn hisyocode_base() -> PathBuf {
    hisyocode_core::sys::home_dir().join(".hisyocode")
}

pub fn dispatch<B: Backend>(_backend: &B, id: String, method: &str, body: Value) -> RpcResponse {
    match method {
        "workspace.worktree" => {
            let incoming = match serde_json::from_value::<WorktreeBody>(body) {
                Ok(incoming) if !incoming.repo.is_empty() && !incoming.branch.is_empty() => incoming,
                _ => return fail(id, "invalid request"),
            };
            match hisyocode_core::git::worktrees::create_worktree(
                PathBuf::from(incoming.repo).as_path(),
                &incoming.branch,
                &hisyocode_base(),
            ) {
                Ok(path) => json_ok(id, serde_json::json!({ "path": path })),
                Err(error) => fail(id, error.to_string()),
            }
        }
        "workspace.scratch" => {
            let incoming = match serde_json::from_value::<ScratchBody>(body) {
                Ok(incoming) if !incoming.id.is_empty() => incoming,
                _ => return fail(id, "invalid request"),
            };
            match hisyocode_core::git::worktrees::create_scratch(&hisyocode_base(), &incoming.id) {
                Ok(path) => json_ok(id, serde_json::json!({ "path": path })),
                Err(error) => fail(id, error.to_string()),
            }
        }
        "workspace.remove" => {
            let incoming = match serde_json::from_value::<RemoveBody>(body) {
                Ok(incoming) if !incoming.path.is_empty() => incoming,
                _ => return fail(id, "invalid request"),
            };
            match hisyocode_core::git::worktrees::remove_managed(&hisyocode_base(), PathBuf::from(incoming.path).as_path())
            {
                Ok(()) => json_ok(id, serde_json::json!({ "ok": true })),
                Err(error) => fail(id, error.to_string()),
            }
        }
        _ => fail(id, "unknown method"),
    }
}
