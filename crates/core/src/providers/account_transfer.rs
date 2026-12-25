//! Copies a provider conversation between CLI homes so another account can resume it.

use crate::providers::account_profiles::AccountHome;
use crate::agent::location::{self, HostOs, Location};
use crate::providers::provider_paths::ProviderPaths;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// The provider conversation to carry over.
pub struct Conversation<'a> {
    pub provider: &'a str,
    pub location: &'a Location,
    /// The working directory as stored by hisyocode. WSL uses its Linux path.
    pub cwd: &'a Path,
    pub native_id: &'a str,
}

/// Copy the conversation from the `from` account to the `to` account. `None` is the default
/// CLI home. The source is kept. Existing destination files are only replaced by a longer
/// version of the same record, so nothing in the destination is lost.
pub fn copy_conversation(
    home: &Path,
    conversation: &Conversation,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(), String> {
    if from == to {
        return Ok(());
    }
    let source = cli_home(home, conversation.location, conversation.provider, from)?;
    let target = cli_home(home, conversation.location, conversation.provider, to)?;
    let cwd = location::location_cwd(
        &conversation.cwd.to_string_lossy(),
        conversation.location,
        HostOs::current(),
    )
    .ok();
    copy_between(conversation.provider, &source, &target, cwd.as_deref(), conversation.native_id)
}

fn cli_home(home: &Path, location: &Location, provider: &str, name: Option<&str>) -> Result<PathBuf, String> {
    if let Some(name) = name {
        return Ok(AccountHome::for_location(home, location)?.resolve(provider, name)?.host);
    }
    let paths = ProviderPaths::resolve(home, location).map_err(|err| err.to_string())?;
    match provider {
        "claude" => Ok(paths.claude().to_owned()),
        "codex" => Ok(paths.codex().to_owned()),
        _ => Err("このプロバイダーではアカウントを替えられません".into()),
    }
}

/// Copy a Claude transcript into the project directory used by a fork in another cwd.
pub fn copy_claude_conversation_to_cwd(
    home: &Path, location: &Location, account_profile: Option<&str>, source_cwd: &Path,
    target_cwd: &Path, native_id: &str,
) -> Result<(), String> {
    if source_cwd == target_cwd { return Ok(()); }
    let cli = cli_home(home, location, "claude", account_profile)?;
    let projects = cli.join("projects");
    let source_raw = location::location_cwd(&source_cwd.to_string_lossy(), location, HostOs::current()).ok();
    let file = crate::agent::claude::transcript_path(&projects, source_raw.as_deref(), native_id)
        .ok_or("Claude の会話ファイルが見つかりません")?;
    let target_raw = location::location_cwd(&target_cwd.to_string_lossy(), location, HostOs::current())
        .map_err(|err| err.to_string())?;
    let project = crate::agent::claude::encode_project_dir(&target_raw);
    let folder = projects.join(project);
    let mut plan = Vec::new();
    plan_copy_with_conflict(&file, &folder.join(format!("{native_id}.jsonl")), &mut plan, "写し先に別の会話の記録があります")?;
    let side = file.with_extension("");
    if side.is_dir() { plan_copy_with_conflict(&side, &folder.join(native_id), &mut plan, "写し先に別の会話の記録があります")?; }
    for (from, to) in plan { copy_file(&from, &to).map_err(|err| format!("会話の記録を写せません ({err})"))?; }
    Ok(())
}

pub(crate) fn copy_between(
    provider: &str,
    source: &Path,
    target: &Path,
    cwd: Option<&str>,
    native_id: &str,
) -> Result<(), String> {
    let mut plan = Vec::new();
    let compare = crate::dlog::slow("account.switch.compare");
    match provider {
        "claude" => {
            let file = crate::agent::claude::transcript_path(&source.join("projects"), cwd, native_id)
                .ok_or("Claude の会話ファイルが見つかりません")?;
            let project = file.parent().and_then(Path::file_name)
                .ok_or("Claude の会話ファイルが見つかりません")?;
            let folder = target.join("projects").join(project);
            plan_copy(&file, &folder.join(format!("{native_id}.jsonl")), &mut plan)?;
            // Subagent transcripts and large tool results live beside the transcript.
            let side = file.with_extension("");
            if side.is_dir() {
                plan_copy(&side, &folder.join(native_id), &mut plan)?;
            }
            let history = source.join("file-history").join(native_id);
            if history.is_dir() {
                plan_file_history(&history, &target.join("file-history").join(native_id), &mut plan)?;
            }
        }
        "codex" => {
            let rollouts = codex_rollouts(source);
            let id = uuid::Uuid::parse_str(native_id).map_err(|_| "Codex の会話 ID を確認できません")?.to_string();
            let (file, stamp) = rollouts.iter().find(|rollout| rollout.id == id)
                .map(|rollout| (rollout.path.clone(), rollout.stamp.clone()))
                .ok_or("Codex の会話ファイルが見つかりません")?;
            let mut files = vec![file];
            files.extend(codex_children(&rollouts, &id, &stamp));
            for file in files {
                let relative = file.strip_prefix(source).map_err(|_| "Codex の会話ファイルが見つかりません")?;
                plan_copy(&file, &target.join(relative), &mut plan)?;
            }
        }
        _ => return Err("このプロバイダーではアカウントを替えられません".into()),
    }
    drop(compare);
    let _copy = crate::dlog::slow("account.switch.copy");
    for (from, to) in plan {
        copy_file(&from, &to).map_err(|err| format!("会話の記録を写せません ({err})"))?;
    }
    Ok(())
}

struct Rollout {
    path: PathBuf,
    id: String,
    stamp: String,
}

fn codex_rollouts(source: &Path) -> Vec<Rollout> {
    ["sessions", "archived_sessions"].into_iter().flat_map(|dir| {
        walkdir::WalkDir::new(source.join(dir)).max_depth(4).into_iter().filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?;
                let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
                let id = uuid::Uuid::try_parse(stem.get(stem.len().checked_sub(36)?..)?).ok()?;
                let stamp = stem.get(..stem.len() - 36)?.to_owned();
                Some(Rollout { path: entry.into_path(), id: id.to_string(), stamp })
            })
            .collect::<Vec<_>>()
    }).collect()
}

/// Subagent threads name their parent in the first record. They start after the parent.
fn codex_children(rollouts: &[Rollout], parent: &str, stamp: &str) -> Vec<PathBuf> {
    let heads: Vec<_> = rollouts.iter()
        .filter(|rollout| rollout.id != parent && rollout.stamp.as_str() >= stamp)
        .filter_map(|rollout| Some((rollout, head(&rollout.path).ok()?)))
        .collect();
    let mut parents = vec![parent.to_owned()];
    let mut found = Vec::new();
    loop {
        let before = found.len();
        for (rollout, head) in &heads {
            if found.contains(&rollout.path) {
                continue;
            }
            if parents.iter().any(|id| head.contains(&format!(r#""parent_thread_id":"{id}""#))) {
                found.push(rollout.path.clone());
                parents.push(rollout.id.clone());
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

fn head(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(8 * 1024).read_to_end(&mut bytes)?;
    let end = bytes.iter().position(|&byte| byte == b'\n').unwrap_or(bytes.len());
    Ok(String::from_utf8_lossy(&bytes[..end]).into_owned())
}

/// Check every file before writing anything.
fn plan_copy(source: &Path, target: &Path, plan: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), String> {
    plan_copy_with_conflict(source, target, plan, "写し先のアカウントに別の会話の記録があります")
}

fn plan_file_history(source: &Path, target: &Path, plan: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), String> {
    let unreadable = |err: io::Error| format!("会話の記録を読めません ({err})");
    for entry in fs::read_dir(source).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let name = entry.file_name();
        let is_backup = name.to_str().and_then(|name| name.rsplit_once("@v"))
            .is_some_and(|(_, version)| !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit()));
        if is_backup && entry.file_type().map_err(unreadable)?.is_file() {
            plan_copy(&entry.path(), &target.join(name), plan)?;
        }
    }
    Ok(())
}

fn plan_copy_with_conflict(source: &Path, target: &Path, plan: &mut Vec<(PathBuf, PathBuf)>, conflict: &str) -> Result<(), String> {
    let unreadable = |err: io::Error| format!("会話の記録を読めません ({err})");
    let metadata = fs::symlink_metadata(source).map_err(unreadable)?;
    if metadata.is_dir() {
        for entry in fs::read_dir(source).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            plan_copy_with_conflict(&entry.path(), &target.join(entry.file_name()), plan, conflict)?;
        }
        return Ok(());
    }
    if !metadata.is_file() {
        return Ok(());
    }
    match fs::symlink_metadata(target) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => plan.push((source.to_owned(), target.to_owned())),
        Err(err) => return Err(unreadable(err)),
        // A copy keeps the time of its source, so an untouched pair needs no reading.
        Ok(existing) if existing.is_file() && existing.len() == metadata.len()
            && existing.modified().is_ok_and(|time| metadata.modified().is_ok_and(|other| time == other)) => {}
        Ok(existing) if existing.is_file() && same_start(source, target).map_err(unreadable)? => {
            // A longer copy holds everything in the shorter one.
            if existing.len() < metadata.len() {
                plan.push((source.to_owned(), target.to_owned()));
            }
        }
        Ok(_) => return Err(conflict.into()),
    }
    Ok(())
}

fn same_start(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (io::BufReader::new(fs::File::open(a)?), io::BufReader::new(fs::File::open(b)?));
    let (mut left, mut right) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(true);
        }
        let mut read = 0;
        while read < n {
            let m = b.read(&mut right[read..n])?;
            if m == 0 {
                return Ok(left[..read] == right[..read]);
            }
            read += m;
        }
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}

fn copy_file(source: &Path, target: &Path) -> io::Result<()> {
    let parent = target.parent().ok_or_else(|| io::Error::other("no parent"))?;
    fs::create_dir_all(parent)?;
    let name = target.file_name().ok_or_else(|| io::Error::other("no name"))?.to_string_lossy();
    let temp = parent.join(format!(".{name}.hisyocode-{}.tmp", std::process::id()));
    let result = fs::metadata(source).and_then(|metadata| {
        let modified = metadata.modified()?;
        fs::copy(source, &temp)?;
        // Without the time (a read-only file), the next switch only compares the contents again.
        if let Ok(file) = fs::File::options().write(true).open(&temp) {
            let _ = file.set_modified(modified);
        }
        fs::rename(&temp, target)
    });
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "a20dacd6-e254-489f-b6d7-e82c314209e5";

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn claude_transcript_and_side_files_reach_the_named_account() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let project = home.join(".claude/projects/-work-app");
        write(&project.join(format!("{ID}.jsonl")), "one\n");
        write(&project.join(ID).join("subagents/agent-1.jsonl"), "sub\n");
        write(&project.join(ID).join("tool-results/out.txt"), "out\n");
        write(&home.join(".claude/file-history").join(ID).join("a@v1"), "v1");
        write(&home.join(".claude/file-history").join(ID).join("b@v2"), "v2");
        write(&home.join(".claude/file-history").join(ID).join("starter.json"), "default starter");
        write(&project.join("other.jsonl"), "other\n");
        AccountHome::for_location(home, &Location::Native).unwrap().create("claude", "work").unwrap();
        let conversation = Conversation {
            provider: "claude", location: &Location::Native, cwd: Path::new("/work/app"), native_id: ID,
        };
        copy_conversation(home, &conversation, None, Some("work")).unwrap();
        let account = home.join(".hisyocode/claude-profiles/work");
        let copied = account.join("projects/-work-app");
        assert_eq!(fs::read_to_string(copied.join(format!("{ID}.jsonl"))).unwrap(), "one\n");
        assert_eq!(fs::read_to_string(copied.join(ID).join("subagents/agent-1.jsonl")).unwrap(), "sub\n");
        assert!(copied.join(ID).join("tool-results/out.txt").is_file());
        assert!(account.join("file-history").join(ID).join("a@v1").is_file());
        assert_eq!(fs::read_to_string(account.join("file-history").join(ID).join("b@v2")).unwrap(), "v2");
        assert!(!account.join("file-history").join(ID).join("starter.json").exists());
        assert!(!copied.join("other.jsonl").exists());
        assert!(project.join(format!("{ID}.jsonl")).is_file());

        // A starter is process-specific. Keep different copies while moving back and forth.
        write(&account.join("file-history").join(ID).join("starter.json"), "work starter");
        copy_conversation(home, &conversation, Some("work"), None).unwrap();
        copy_conversation(home, &conversation, None, Some("work")).unwrap();
        assert_eq!(fs::read_to_string(home.join(".claude/file-history").join(ID).join("starter.json")).unwrap(), "default starter");
        assert_eq!(fs::read_to_string(account.join("file-history").join(ID).join("starter.json")).unwrap(), "work starter");

        // Same length and time means the same record: the second switch reads nothing.
        let agent = copied.join(ID).join("subagents/agent-1.jsonl");
        let time = fs::metadata(project.join(ID).join("subagents/agent-1.jsonl")).unwrap().modified().unwrap();
        assert_eq!(fs::metadata(&agent).unwrap().modified().unwrap(), time);
        write(&agent, "SUB\n");
        assert!(copy_conversation(home, &conversation, None, Some("work")).is_err());
        fs::File::options().write(true).open(&agent).unwrap().set_modified(time).unwrap();
        copy_conversation(home, &conversation, None, Some("work")).unwrap();
        write(&agent, "sub\n");

        // Coming back replaces the older, shorter copy with the continued conversation.
        write(&copied.join(format!("{ID}.jsonl")), "one\ntwo\n");
        copy_conversation(home, &conversation, Some("work"), None).unwrap();
        assert_eq!(fs::read_to_string(project.join(format!("{ID}.jsonl"))).unwrap(), "one\ntwo\n");

        // A diverged record is left alone and the switch fails.
        write(&project.join(format!("{ID}.jsonl")), "one\nthree\n");
        let error = copy_conversation(home, &conversation, None, Some("work")).unwrap_err();
        assert_eq!(error, "写し先のアカウントに別の会話の記録があります");
        assert_eq!(fs::read_to_string(copied.join(format!("{ID}.jsonl"))).unwrap(), "one\ntwo\n");

        let missing = Conversation { native_id: "00000000-0000-0000-0000-000000000000", ..conversation };
        assert_eq!(copy_conversation(home, &missing, None, Some("work")).unwrap_err(), "Claude の会話ファイルが見つかりません");
        assert!(copy_conversation(home, &conversation, None, Some("missing")).is_err());
    }

    #[test]
    fn claude_conversation_copies_to_worktree_project_and_keeps_source() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let source = home.join(".claude/projects/-work-app");
        write(&source.join(format!("{ID}.jsonl")), "conversation\n");
        write(&source.join(ID).join("subagents/agent.jsonl"), "side\n");
        copy_claude_conversation_to_cwd(home, &Location::Native, None,
            Path::new("/work/app"), Path::new("/work/app-wt"), ID).unwrap();
        let target = home.join(".claude/projects/-work-app-wt");
        assert_eq!(fs::read_to_string(target.join(format!("{ID}.jsonl"))).unwrap(), "conversation\n");
        assert_eq!(fs::read_to_string(target.join(ID).join("subagents/agent.jsonl")).unwrap(), "side\n");
        assert_eq!(fs::read_to_string(source.join(format!("{ID}.jsonl"))).unwrap(), "conversation\n");
    }

    #[test]
    fn codex_rollout_keeps_its_date_folder_and_brings_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let (source, target) = (dir.path().join("a"), dir.path().join("b"));
        let child = "01a22b57-96e4-7993-8b89-43db0a171e9e";
        let grandchild = "01a22b58-0000-7993-8b89-43db0a171e9e";
        let day = source.join("sessions/2026/11/30");
        let parent = format!("rollout-2026-11-30T16-00-00-{ID}.jsonl");
        write(&day.join(&parent), "parent\n");
        write(&day.join(format!("rollout-2026-11-30T16-24-50-{child}.jsonl")),
            &format!("{{\"payload\":{{\"id\":\"{child}\",\"parent_thread_id\":\"{ID}\"}}}}\nturn\n"));
        write(&source.join(format!("sessions/2026/12/01/rollout-2026-12-01T09-00-00-{grandchild}.jsonl")),
            &format!("{{\"payload\":{{\"parent_thread_id\":\"{child}\"}}}}\n"));
        write(&day.join("rollout-2026-11-30T17-00-00-01a22b59-0000-7993-8b89-43db0a171e9e.jsonl"),
            r#"{"payload":{"parent_thread_id":"someone-else"}}"#);
        copy_between("codex", &source, &target, None, ID).unwrap();
        let copied = target.join("sessions/2026/11/30");
        assert_eq!(fs::read_to_string(copied.join(&parent)).unwrap(), "parent\n");
        assert!(copied.join(format!("rollout-2026-11-30T16-24-50-{child}.jsonl")).is_file());
        assert!(target.join(format!("sessions/2026/12/01/rollout-2026-12-01T09-00-00-{grandchild}.jsonl")).is_file());
        assert_eq!(fs::read_dir(&copied).unwrap().count(), 2);
        assert!(day.join(&parent).is_file());
        // Copying again is a no-op.
        copy_between("codex", &source, &target, None, ID).unwrap();
        assert_eq!(
            copy_between("codex", &source, &target, None, "01a22cac-994d-7213-8115-eb29f20a6d87").unwrap_err(),
            "Codex の会話ファイルが見つかりません",
        );
    }
}
