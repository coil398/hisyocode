//! Git リモートのホスト種別。認証は `gh` 等に任せ、トークンは読まない。

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitHost {
    GitHub,
    GitLab,
    Bitbucket,
    AzureDevOps,
    Gitea,
    Forgejo,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub url: String,
    pub host: GitHost,
}

/// `git remote -v` を読む。ネットワークには出ない。
pub fn remotes(cwd: &Path) -> Result<Vec<Remote>, String> {
    let output = crate::sys::cmd("git")
        .args(["remote", "-v"])
        .current_dir(cwd)
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(parse_remotes(&String::from_utf8_lossy(&output.stdout)))
}

pub fn parse_remotes(raw: &str) -> Vec<Remote> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let Some(url) = parts.next() else { continue };
        if !seen.insert((name.to_string(), url.to_string())) {
            continue;
        }
        out.push(Remote {
            name: name.to_string(),
            url: url.to_string(),
            host: detect(url),
        });
    }
    out
}

pub fn detect(url: &str) -> GitHost {
    let lowered = url.to_ascii_lowercase();
    let host = host_of(&lowered).unwrap_or("");
    if host == "github.com" || host.ends_with(".github.com") {
        GitHost::GitHub
    } else if host == "gitlab.com" || host.ends_with(".gitlab.com") || host.contains("gitlab") {
        GitHost::GitLab
    } else if host == "bitbucket.org" || host.ends_with(".bitbucket.org") {
        GitHost::Bitbucket
    } else if host == "dev.azure.com" || host.ends_with(".visualstudio.com") {
        GitHost::AzureDevOps
    } else if host == "codeberg.org" || host.ends_with(".codeberg.org") || host.contains("forgejo") {
        GitHost::Forgejo
    } else if host.contains("gitea") {
        GitHost::Gitea
    } else if host.is_empty() {
        GitHost::Other("unknown".into())
    } else {
        GitHost::Other(host.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginCmd {
    pub program: String,
    pub args: Vec<String>,
    pub label: String,
}

/// 公式 CLI のログインだけを返す。認証ファイルは読まない。
pub fn login_cmd(host: &GitHost) -> Result<LoginCmd, String> {
    match host {
        GitHost::GitHub => Ok(LoginCmd {
            program: bin("HISYOCODE_GH", "gh"),
            args: vec!["auth".into(), "login".into()],
            label: "gh auth login".into(),
        }),
        GitHost::GitLab => Ok(LoginCmd {
            program: glab_bin(),
            args: vec!["auth".into(), "login".into()],
            label: "glab auth login".into(),
        }),
        other => Err(format!("{} に公式のログイン手順がありません", host_label(other))),
    }
}

pub fn host_label(host: &GitHost) -> String {
    match host {
        GitHost::GitHub => "GitHub".into(),
        GitHost::GitLab => "GitLab".into(),
        GitHost::Bitbucket => "Bitbucket".into(),
        GitHost::AzureDevOps => "Azure DevOps".into(),
        GitHost::Gitea => "Gitea".into(),
        GitHost::Forgejo => "Forgejo".into(),
        GitHost::Other(name) => name.clone(),
    }
}

pub fn host_from_name(raw: &str) -> Option<GitHost> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "github" | "gh" => Some(GitHost::GitHub),
        "gitlab" | "glab" => Some(GitHost::GitLab),
        "bitbucket" => Some(GitHost::Bitbucket),
        "azure" | "azuredevops" => Some(GitHost::AzureDevOps),
        "gitea" => Some(GitHost::Gitea),
        "forgejo" => Some(GitHost::Forgejo),
        "" => None,
        _ => None,
    }
}

/// プログラムの有無だけ見る。認証状態は見ない。
pub fn login_available(cmd: &LoginCmd) -> bool {
    crate::sys::cmd(&cmd.program)
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn bin(env: &str, fallback: &str) -> String {
    std::env::var(env).unwrap_or_else(|_| fallback.into())
}

pub(crate) fn glab_bin() -> String {
    bin("HISYOCODE_GLAB", "glab")
}

fn host_of(url: &str) -> Option<&str> {
    if let Some(rest) = url.strip_prefix("git@") {
        return rest.split(':').next().map(trim_user);
    }
    if let Some(rest) = url.strip_prefix("ssh://") {
        let rest = rest.split_once('@').map(|(_, host)| host).unwrap_or(rest);
        return rest.split('/').next().and_then(|h| h.split(':').next()).map(trim_user);
    }
    let rest = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .trim_start_matches('/');
    rest.split('/').next().and_then(|h| h.split(':').next()).map(trim_user)
}

fn trim_user(host: &str) -> &str {
    host.rsplit('@').next().unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_known_hosts_from_common_urls() {
        assert_eq!(detect("https://github.com/example-repo/app.git"), GitHost::GitHub);
        assert_eq!(detect("git@github.com:example-repo/app.git"), GitHost::GitHub);
        assert_eq!(detect("https://gitlab.com/group/app.git"), GitHost::GitLab);
        assert_eq!(detect("git@gitlab.com:group/app.git"), GitHost::GitLab);
        assert_eq!(detect("https://bitbucket.org/team/app.git"), GitHost::Bitbucket);
        assert_eq!(detect("https://dev.azure.com/org/proj/_git/app"), GitHost::AzureDevOps);
        assert_eq!(
            detect("https://org.visualstudio.com/proj/_git/app"),
            GitHost::AzureDevOps
        );
        assert_eq!(detect("https://gitea.example.com/org/app.git"), GitHost::Gitea);
        assert_eq!(detect("https://forgejo.example.com/org/app.git"), GitHost::Forgejo);
        match detect("https://git.example.com/org/app.git") {
            GitHost::Other(host) => assert_eq!(host, "git.example.com"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn login_cmd_uses_official_cli_only() {
        let gh = login_cmd(&GitHost::GitHub).unwrap();
        assert_eq!(gh.args, ["auth", "login"]);
        assert!(gh.label.contains("gh auth login"));
        let gl = login_cmd(&GitHost::GitLab).unwrap();
        assert_eq!(gl.args, ["auth", "login"]);
        assert!(login_cmd(&GitHost::Bitbucket).unwrap_err().contains("公式のログイン手順がありません"));
        assert!(login_cmd(&GitHost::Gitea).unwrap_err().contains("公式のログイン手順がありません"));
        assert_eq!(host_from_name("gh"), Some(GitHost::GitHub));
        assert_eq!(host_from_name("gitlab"), Some(GitHost::GitLab));
        assert_eq!(host_from_name("bitbucket"), Some(GitHost::Bitbucket));
    }

    #[test]
    fn parse_remotes_dedups_fetch_and_push() {
        let raw = "origin  git@github.com:example-repo/app.git (fetch)\n\
origin  git@github.com:example-repo/app.git (push)\n\
review  https://gitlab.com/group/app.git (fetch)\n";
        let got = parse_remotes(raw);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].name, "origin");
        assert_eq!(got[0].host, GitHost::GitHub);
        assert_eq!(got[1].name, "review");
        assert_eq!(got[1].host, GitHost::GitLab);
    }
}
