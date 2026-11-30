//! PR の手動 / 自動リンク。トークンは読まず `gh` に任せる。設定は既定オフ。

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::session::{GitContext, Session};
use crate::threads::{MetaStore, ThreadKey, Undo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrLink {
    pub number: u64,
    pub url: String,
    pub title: Option<String>,
    pub state: PrState,
}

pub trait Gh {
    fn run(&self, cwd: &Path, args: &[&str]) -> Result<String, String>;
}

/// `gh pr view --json number,url,title,state`
pub fn view(cwd: &Path, gh: &dyn Gh) -> Result<PrLink, String> {
    parse_view(&gh.run(cwd, &["pr", "view", "--json", "number,url,title,state"])?)
}

pub fn parse_view(raw: &str) -> Result<PrLink, String> {
    #[derive(Deserialize)]
    struct Raw {
        number: u64,
        url: String,
        #[serde(default)]
        title: Option<String>,
        state: String,
    }
    let raw: Raw = serde_json::from_str(raw).map_err(|_| "pr json")?;
    let state = match raw.state.to_ascii_uppercase().as_str() {
        "MERGED" => PrState::Merged,
        "CLOSED" => PrState::Closed,
        _ => PrState::Open,
    };
    Ok(PrLink {
        number: raw.number,
        url: raw.url,
        title: raw.title,
        state,
    })
}

pub fn set_pr(store: &mut MetaStore, key: ThreadKey, pr: PrLink, now: u64) -> Undo {
    store.set_pr(key, Some(pr), now)
}

pub fn clear_pr(store: &mut MetaStore, key: ThreadKey, now: u64) -> Undo {
    store.set_pr(key, None, now)
}

/// `auto_link` が false なら新規リンクはしない。既にリンクがあるスレッドは状態だけ更新する。
pub fn refresh(
    sessions: &[Session],
    store: &mut MetaStore,
    auto_link: bool,
    now: u64,
    gh: &dyn Gh,
) -> usize {
    let mut updated = 0usize;
    for session in sessions {
        let key = ThreadKey::of(session);
        let linked = store.threads.get(&key).and_then(|meta| meta.pr.clone());
        if linked.is_none() && !auto_link {
            continue;
        }
        let Some(cwd) = session.cwd.as_deref().or_else(|| {
            session
                .git
                .as_ref()
                .and_then(|git: &GitContext| git.worktree.as_deref())
        }) else {
            continue;
        };
        let Ok(pr) = view(cwd, gh) else {
            continue;
        };
        if linked.as_ref() == Some(&pr) {
            continue;
        }
        store.set_pr(key, Some(pr), now);
        updated += 1;
    }
    updated
}

/// 実 `gh`。トークンは読まない。
pub struct SystemGh;

impl Gh for SystemGh {
    fn run(&self, cwd: &Path, args: &[&str]) -> Result<String, String> {
        let out = crate::sys::cmd(crate::pr_open::gh_bin())
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|err| {
                let text = err.to_string();
                if text.contains("not found") || text.contains("os error 2") {
                    "gh が入っていない".to_string()
                } else {
                    "gh を実行できない".to_string()
                }
            })?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("not logged") || err.contains("authentication") || err.contains("auth") {
                return Err("gh にログインして".into());
            }
            if err.contains("no pull requests") || err.contains("no pull request") {
                return Err("pr がない".into());
            }
            return Err("gh が失敗".into());
        }
        String::from_utf8(out.stdout).map_err(|_| "gh output".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AgentKind, ModelSelection, SessionId, TokenUsage,
    };
    use std::path::PathBuf;

    struct FakeGh(Result<String, String>);

    impl Gh for FakeGh {
        fn run(&self, _cwd: &Path, _args: &[&str]) -> Result<String, String> {
            self.0.clone()
        }
    }

    fn session() -> Session {
        Session {
            id: SessionId("s".into()),
            agent: AgentKind::Codex,
            title: Some("fix typo".into()),
            title_from_provider: false,
            cwd: Some(PathBuf::from("/tmp/example")),
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
            },
            turns: Vec::new(),
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            context_updated_at: None,
            started_at: None,
            updated_at: Some(1),
        }
    }

    #[test]
    fn parse_view_reads_merged_state() {
        let pr = parse_view(
            r#"{"number":7,"url":"https://github.com/example-repo/app/pull/7","title":"fix","state":"MERGED"}"#,
        )
        .unwrap();
        assert_eq!(pr.number, 7);
        assert_eq!(pr.state, PrState::Merged);
        assert_eq!(pr.url, "https://github.com/example-repo/app/pull/7");
    }

    #[test]
    fn refresh_does_not_link_when_the_flag_is_off() {
        let sessions = vec![session()];
        let mut store = MetaStore::default();
        let gh = FakeGh(Ok(
            r#"{"number":1,"url":"https://github.com/example-repo/app/pull/1","state":"OPEN"}"#
                .into(),
        ));
        assert_eq!(refresh(&sessions, &mut store, false, 10, &gh), 0);
        assert!(store.threads.is_empty());
        assert_eq!(refresh(&sessions, &mut store, true, 11, &gh), 1);
        let key = ThreadKey::of(&sessions[0]);
        assert_eq!(store.threads[&key].pr.as_ref().unwrap().number, 1);
        assert_eq!(store.threads[&key].pr.as_ref().unwrap().state, PrState::Open);
        let gh = FakeGh(Ok(
            r#"{"number":1,"url":"https://github.com/example-repo/app/pull/1","state":"MERGED"}"#
                .into(),
        ));
        assert_eq!(refresh(&sessions, &mut store, false, 12, &gh), 1);
        assert_eq!(store.threads[&key].pr.as_ref().unwrap().state, PrState::Merged);
    }
}
