use super::*;

pub(super) fn diff(session: &Session, selected: Option<&str>) -> Result<Value, String> {
    let Some(cwd) = session.cwd.as_ref() else {
        return Ok(json!([]));
    };
    let project = ProjectDirectory::new(cwd, session.location.clone().unwrap_or_default())?;
    let Some(refresh) = project_git::refresh(&project, true, &[])? else {
        return Ok(json!([]));
    };
    let diff = refresh.diff.transpose()?.ok_or("差分を読めません")?;
    let repo = ProjectDirectory::new(&refresh.branches.root, project.location)?;
    let mut rows = Vec::new();
    for file in diff.files {
        if let Some(selected) = selected {
            if file.path != Path::new(selected) {
                continue;
            }
            let file = if file.untracked {
                project_git::untracked_patch(&repo, &file.path).result?
            } else {
                file
            };
            rows.push(diff_file(file, true));
        } else {
            rows.push(diff_file(file, false));
        }
    }
    Ok(json!(rows))
}

pub(super) fn turn_diff(session: &Session, body: &Value) -> Result<Value, String> {
    let index: u32 = decode(body["turn"].clone())?;
    let turn = session
        .turns
        .iter()
        .find(|turn| turn.index == index)
        .ok_or("ターンが見つかりません")?;
    let selected = body.get("path").and_then(Value::as_str).map(Path::new);
    if let Some((started_at, repo)) = turn.started_at.zip(
        session
            .cwd
            .as_deref()
            .and_then(|cwd| snapshot_repo(cwd, &session.location.clone().unwrap_or_default())),
    ) {
        if let Some(files) =
            checkpoint::turn_patch(&repo, &session.id, index, started_at, selected)?
        {
            return Ok(
                json!({ "captured": true, "files": files.into_iter().map(|file| {
                let row = diff_file(file, selected.is_some());
                TurnDiffFile { path: row.path, added: Some(row.added), removed: Some(row.removed),
                    patch: selected.map(|_| row.patch) }
            }).collect::<Vec<_>>() }),
            );
        }
    }
    let mut files = BTreeMap::new();
    for item in &turn.items {
        if let TurnItem::FileChange {
            path,
            additions,
            deletions,
        } = item
        {
            if selected.is_none_or(|selected| selected == path) {
                files.insert(
                    path,
                    TurnDiffFile {
                        path: path.to_string_lossy().into_owned(),
                        added: additions.map(|n| n as usize),
                        removed: deletions.map(|n| n as usize),
                        patch: None,
                    },
                );
            }
        }
    }
    Ok(json!({ "captured": false, "files": files.into_values().collect::<Vec<_>>() }))
}

pub(super) fn diff_file(file: project_git::FileDiff, contents: bool) -> DiffFile {
    let mut patch = String::new();
    if contents {
        if !file.hunks.is_empty() {
            let path = file.path.display();
            if file.untracked {
                patch.push_str(&format!("--- /dev/null\n+++ b/{path}\n"));
            } else if file.deleted {
                patch.push_str(&format!("--- a/{path}\n+++ /dev/null\n"));
            } else {
                patch.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
            }
        }
        for line in file.summary {
            patch.push_str(&line);
            patch.push('\n');
        }
        for hunk in file.hunks {
            patch.push_str(&hunk.header);
            patch.push('\n');
            for line in hunk.lines {
                patch.push(line.mark);
                patch.push_str(&line.text);
                patch.push('\n');
            }
        }
    }
    DiffFile {
        path: file.path.to_string_lossy().into_owned(),
        untracked: file.untracked,
        added: file.added,
        removed: file.removed,
        patch,
    }
}
