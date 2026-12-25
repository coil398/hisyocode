use std::fmt::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{AgentProject, directory, instructions_text, read_json, save_json, transact};
use crate::{session::Timestamp, threads::ThreadKey, project::work_split::UuidString};

const FILE: &str = "memory.json";
const NOT_FOUND: &str = "記憶が見つかりません";
const GUIDE: &str = "- 作業に関係しそうな見出しがあれば、始める前に `hisyocode_project_memory_read` で本文を読んでください。
- 今後のスレッドにも役立ち、リポジトリを読んでも分からないこと（決定とその理由、はまった落とし穴、利用者の好み）が分かったら、`hisyocode_project_memory_save` で残してください。同じ話の記憶があれば、新しく作らず `id` を付けて書き直してください。
- 進捗、コードや文書を読めば分かること、パスワードや鍵は残さないでください。
- 記憶は書いた時点の内容です。ファイルや設定の名前は今もあるか確かめてから使ってください。
- これらの道具が無ければ、記憶の読み書きはしなくてかまいません。";

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Memory {
    pub revision: u64,
    pub notes: Vec<Note>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Note {
    pub id: UuidString,
    pub title: String,
    pub body: String,
    pub source: Option<ThreadKey>,
    pub revision: u64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

pub fn load(home: &Path, project: &UuidString) -> Result<Memory, String> {
    let mut memory: Memory =
        read_json(&directory(home).join(project.to_string()).join(FILE))?.unwrap_or_default();
    memory
        .notes
        .sort_unstable_by_key(|note| std::cmp::Reverse(note.revision));
    Ok(memory)
}

pub(crate) fn visit_sources(
    home: &Path, project: &UuidString, mut visit: impl FnMut(&mut Option<ThreadKey>) -> bool,
) -> Result<(), String> {
    let mut visit_notes = |memory: &mut Memory| {
        let mut changed = false;
        for note in &mut memory.notes {
            changed |= visit(&mut note.source);
        }
        changed
    };
    if visit_notes(&mut load(home, project)?) {
        transact(home, |dir| {
            let mut memory = load(home, project)?;
            if visit_notes(&mut memory) {
                save_json(&dir.join(project.to_string()), FILE, &memory)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub fn save(
    home: &Path,
    project: &UuidString,
    id: Option<UuidString>,
    title: String,
    body: String,
    source: Option<ThreadKey>,
) -> Result<UuidString, String> {
    let title = title.trim().replace("\r\n", " ").replace(['\r', '\n'], " ");
    if title.is_empty() {
        return Err("見出しを入力してください".into());
    }
    transact(home, |dir| {
        super::load(home, project)?.ok_or("プロジェクトが見つかりません")?;
        let mut memory = load(home, project)?;
        let now = crate::storage::now_ms();
        let revision = memory.revision + 1;
        let id = if let Some(id) = id {
            let note = memory
                .notes
                .iter_mut()
                .find(|note| note.id == id)
                .ok_or(NOT_FOUND)?;
            if note.title == title && note.body == body {
                return Ok(id);
            }
            note.title = title;
            note.body = body;
            note.source = source;
            note.revision = revision;
            note.updated_at = now;
            id
        } else {
            let id = UuidString::new_v4();
            memory.notes.push(Note {
                id: id.clone(),
                title,
                body,
                source,
                revision,
                created_at: now,
                updated_at: now,
            });
            id
        };
        memory.revision = revision;
        save_json(&dir.join(project.to_string()), FILE, &memory)?;
        Ok(id)
    })
}

pub fn delete(home: &Path, project: &UuidString, id: &UuidString) -> Result<(), String> {
    transact(home, |dir| {
        let mut memory = load(home, project)?;
        let index = memory
            .notes
            .iter()
            .position(|note| &note.id == id)
            .ok_or(NOT_FOUND)?;
        memory.notes.remove(index);
        save_json(&dir.join(project.to_string()), FILE, &memory)
    })
}

pub(crate) fn instructions(project: &AgentProject, memory: &Memory) -> String {
    let mut text = instructions_text(project);
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    write!(text, "# 記憶\n{GUIDE}").unwrap();
    if !memory.notes.is_empty() {
        text.push('\n');
        for note in memory.notes.iter().take(100) {
            write!(text, "\n- {} (id: {})", note.title, note.id).unwrap();
        }
        if memory.notes.len() > 100 {
            write!(
                text,
                "\nほか {} 件。\n`hisyocode_project_memory_read` で一覧を読めます。",
                memory.notes.len() - 100
            )
            .unwrap();
        }
    }
    text
}

pub(crate) fn updates(memory: &Memory, after: u64, thread: &ThreadKey) -> Option<String> {
    let mut text = String::new();
    for note in memory.notes.iter().take_while(|note| note.revision > after) {
        if note.source.as_ref() != Some(thread) {
            if text.is_empty() {
                text.push_str("プロジェクトの指示は変わっていません。プロジェクトの記憶が増えました。\n\n# 記憶の更新");
            }
            write!(text, "\n- {} (id: {})", note.title, note.id).unwrap();
        }
    }
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn concurrent_saves_keep_both_threads_notes() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project =
            super::super::create(home, "課題".into(), String::new(), String::new(), vec![])
                .unwrap();
        let ready = Barrier::new(2);
        std::thread::scope(|scope| {
            for thread in ["claude/first", "codex/second"] {
                let project = &project.id;
                let ready = &ready;
                scope.spawn(move || {
                    ready.wait();
                    save(
                        home,
                        project,
                        None,
                        thread.into(),
                        String::new(),
                        Some(ThreadKey(thread.into())),
                    )
                    .unwrap();
                });
            }
        });
        let memory = load(home, &project.id).unwrap();
        assert_eq!(memory.revision, 2);
        assert_eq!(
            memory
                .notes
                .iter()
                .map(|note| note.revision)
                .collect::<Vec<_>>(),
            [2, 1]
        );
        let mut titles: Vec<_> = memory
            .notes
            .iter()
            .map(|note| note.title.as_str())
            .collect();
        titles.sort_unstable();
        assert_eq!(titles, ["claude/first", "codex/second"]);
    }
}
