//! PR の手動 / 自動リンク。トークンは読まず `gh` に任せる。設定は既定オフ。

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::session::{GitContext, Session};
use crate::threads::{MetaStore, ThreadKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkKind {
    #[default]
    Pr,
    Issue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrLink {
    #[serde(default)]
    pub kind: LinkKind,
    pub number: u64,
    pub url: String,
    pub title: Option<String>,
    pub state: PrState,
}

pub trait Gh {
    fn run(&self, cwd: &Path, args: &[&str]) -> Result<String, String>;
}

/// `gh pr view [URL] --json number,url,title,state`
pub fn view(cwd: &Path, url: Option<&str>, gh: &dyn Gh) -> Result<PrLink, String> {
    let mut args = vec!["pr", "view"];
    args.extend(url);
    args.extend(["--json", "number,url,title,state"]);
    parse_view(&gh.run(cwd, &args)?, LinkKind::Pr)
}

/// `gh issue view URL --json number,url,title,state`
pub fn view_issue(cwd: &Path, url: &str, gh: &dyn Gh) -> Result<PrLink, String> {
    parse_view(&gh.run(cwd, &["issue", "view", url, "--json", "number,url,title,state"])?, LinkKind::Issue)
}

pub fn parse_view(raw: &str, kind: LinkKind) -> Result<PrLink, String> {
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
        kind,
        number: raw.number,
        url: raw.url,
        title: raw.title,
        state,
    })
}

/// 現在のブランチの PR を足す。つないだ PR と Issue は状態だけ更新する。
/// `auto_link` が false なら新規リンクはしない。
pub fn refresh<'a>(
    sessions: impl IntoIterator<Item = (ThreadKey, &'a Session)>,
    store: &mut MetaStore,
    auto_link: bool,
    now: u64,
    gh: &dyn Gh,
) -> usize {
    let mut updated = 0usize;
    for (key, session) in sessions {
        let linked = store.threads.get(&key).map(|meta| meta.links.clone()).unwrap_or_default();
        let unlinked = store.threads.get(&key).map(|meta| meta.unlinked.clone()).unwrap_or_default();
        if linked.is_empty() && !auto_link {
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
        for item in &linked {
            let fresh = match item.kind {
                LinkKind::Pr => view(cwd, Some(&item.url), gh),
                LinkKind::Issue => view_issue(cwd, &item.url, gh),
            };
            if let Ok(fresh) = fresh {
                if fresh != *item {
                    store.link(key.clone(), fresh, now);
                    updated += 1;
                }
            }
        }
        if auto_link {
            if let Ok(branch) = view(cwd, None, gh) {
                if !linked.iter().any(|item| item.url == branch.url) && !unlinked.contains(&branch.url) {
                    store.link(key.clone(), branch, now);
                    updated += 1;
                }
            }
        }
    }
    updated
}

/// 実 `gh`。トークンは読まない。
pub struct SystemGh;

impl Gh for SystemGh {
    fn run(&self, cwd: &Path, args: &[&str]) -> Result<String, String> {
        let out = crate::sys::cmd(crate::git::pr_open::gh_bin())
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|err| {
                let text = err.to_string();
                if text.contains("not found") || text.contains("os error 2") {
                    "gh が入っていません".to_string()
                } else {
                    "gh を実行できません".to_string()
                }
            })?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("not logged") || err.contains("authentication") || err.contains("auth") {
                return Err("gh にログインして".into());
            }
            if err.contains("no pull requests") || err.contains("no pull request") {
                return Err("pr がありません".into());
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

    struct FakeGh {
        branch_pr: u64,
    }

    impl Gh for FakeGh {
        fn run(&self, _cwd: &Path, args: &[&str]) -> Result<String, String> {
            let number = match args {
                ["pr", "view", "--json", _] => self.branch_pr,
                ["pr", "view", "https://github.com/example-repo/app/pull/1", "--json", _] => 1,
                _ => return Err("unknown PR".into()),
            };
            Ok(serde_json::json!({
                "number": number,
                "url": format!("https://github.com/example-repo/app/pull/{number}"),
                "state": if number == 1 && self.branch_pr == 2 { "MERGED" } else { "OPEN" },
            }).to_string())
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
                provider: None,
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
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: Some(1),
        }
    }

    #[test]
    fn parse_view_reads_merged_state() {
        let pr = parse_view(
            r#"{"number":7,"url":"https://github.com/example-repo/app/pull/7","title":"fix","state":"MERGED"}"#,
            LinkKind::Pr,
        )
        .unwrap();
        assert_eq!(pr.number, 7);
        assert_eq!(pr.state, PrState::Merged);
        assert_eq!(pr.url, "https://github.com/example-repo/app/pull/7");
    }

    #[test]
    fn closed_pr_refresh_uses_active_folder_and_saves_link_on_anchor() {
        struct ActiveFolder;
        impl Gh for ActiveFolder {
            fn run(&self, cwd: &Path, _args: &[&str]) -> Result<String, String> {
                assert_eq!(cwd, Path::new("/tmp/switch-target"));
                Ok(r#"{"number":7,"url":"https://example.org/pull/7","state":"CLOSED"}"#.into())
            }
        }

        let anchor = ThreadKey::of(&session());
        let mut active = session();
        active.id = SessionId("active".into());
        active.cwd = Some(PathBuf::from("/tmp/switch-target"));
        let mut store = MetaStore::default();
        assert_eq!(refresh([(anchor.clone(), &active)], &mut store, true, 10, &ActiveFolder), 1);
        assert!(crate::threads::closed_pr_pending(&store.threads[&anchor]));
        assert!(!store.threads.contains_key(&ThreadKey::of(&active)));
    }

    #[test]
    fn refresh_links_only_when_enabled_and_keeps_every_linked_item_after_branch_switch() {
        let sessions = vec![session()];
        let entries = || sessions.iter().map(|session| (ThreadKey::of(session), session));
        let mut store = MetaStore::default();
        let gh = FakeGh { branch_pr: 1 };
        assert_eq!(refresh(entries(), &mut store, false, 10, &gh), 0);
        assert!(store.threads.is_empty());
        assert_eq!(refresh(entries(), &mut store, true, 11, &gh), 1);
        let key = ThreadKey::of(&sessions[0]);
        assert_eq!(store.threads[&key].links.len(), 1);
        assert_eq!(store.threads[&key].links[0].state, PrState::Open);
        let gh = FakeGh { branch_pr: 2 };
        assert_eq!(refresh(entries(), &mut store, true, 12, &gh), 2);
        let links = &store.threads[&key].links;
        assert_eq!(links.len(), 2);
        assert_eq!((links[0].number, links[0].state), (1, PrState::Merged));
        assert_eq!(links[1].number, 2);
        store.unlink(key.clone(), &links[0].url.clone(), 13);
        assert_eq!(store.threads[&key].links.len(), 1);
        assert_eq!(refresh(entries(), &mut store, true, 14, &FakeGh { branch_pr: 2 }), 0);
        let removed = store.threads[&key].links[0].url.clone();
        store.unlink(key.clone(), &removed, 15);
        assert!(store.threads[&key].links.is_empty());
        assert_eq!(refresh(entries(), &mut store, true, 16, &FakeGh { branch_pr: 2 }), 0);
        assert!(store.threads[&key].links.is_empty());
    }
}
