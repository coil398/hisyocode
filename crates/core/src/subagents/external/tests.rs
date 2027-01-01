use super::*;
use serde_json::json;

const CHILD: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
const OTHER: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083b";
const START: u64 = 1_700_000_000_000;

fn codex(home: &Path, id: &str, cwd: &str, at: u64, done: bool) -> Agent {
    let root = home.join(".codex/sessions/2023/11/14");
    fs::create_dir_all(&root).unwrap();
    let path = root.join(format!("rollout-2023-11-14T22-13-20-{id}.jsonl"));
    let mut rows = vec![
        json!({"type":"session_meta","timestamp":at,"payload":{"id":id,"cwd":cwd,"source":"exec","originator":"codex_exec"}}),
        json!({"type":"turn_context","timestamp":at+1,"payload":{"cwd":cwd, "model":"gpt-5.1"}}),
        json!({"type":"event_msg","timestamp":at+2,"payload":{"type":"task_started","started_at":at+2}}),
        json!({"type":"event_msg","timestamp":at+3,"payload":{"type":"user_message","message":"Check the fixture"}}),
        json!({"type":"event_msg","timestamp":at+4,"payload":{"type":"agent_message","message":"Fixture report"}}),
    ];
    if done {
        rows.push(json!({"type":"event_msg","timestamp":at+5,"payload":{"type":"task_complete","completed_at":at+5}}));
    }
    fs::write(
        &path,
        rows.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    crate::scan::parsers::parse_jsonl(&path, "codex", (at + 10).into(), (at + 10).into()).unwrap()
}

fn claude(home: &Path, commands: &[(u64, &str)], result: Option<&str>) -> Session {
    let mut rows = vec![
        json!({"type":"user","sessionId":"parent","timestamp":START,"cwd":"/original","message":{"role":"user","content":"Delegate the task"}}),
    ];
    for (i, (at, command)) in commands.iter().enumerate() {
        let id = format!("toolu_{i}");
        rows.push(json!({"type":"assistant","sessionId":"parent","timestamp":at,"cwd":"/parent","message":{
            "role":"assistant","content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}}));
        if let Some(result) = result {
            rows.push(json!({"type":"user","sessionId":"parent","timestamp":at+200,"message":{
                "role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":result,"is_error":false}]}}));
        }
    }
    let path = home.join("parent.jsonl");
    fs::write(
        &path,
        rows.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let agent = crate::scan::parsers::parse_jsonl(
        &path,
        "claude",
        (START + 1000).into(),
        (START + 1000).into(),
    )
    .unwrap();
    crate::session::from_agent(&agent)
}

fn link(reader: &mut Reader, home: &Path, parent: &Session, index: &Index) -> Vec<Child> {
    let calls: Vec<_> = parent.turns.iter().flat_map(Call::in_turn).collect();
    reader.read(home, parent, &parent.id.0, &calls, index, None)
}

#[test]
fn claude_agent_uses_the_parent_transcript_and_matches_the_sidecar_tool_id() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let project = home.join(".claude/projects/old-project");
    let directory = project.join(CHILD).join("subagents");
    fs::create_dir_all(&directory).unwrap();
    fs::write(project.join(format!("{CHILD}.jsonl")), "").unwrap();
    let transcript = directory.join("agent-explorer.jsonl");
    fs::write(&transcript, format!("{}\n{}\n",
        json!({"type":"user","sessionId":CHILD,"timestamp":START,"isSidechain":true,
            "message":{"role":"user","content":"Check the fixture"}}),
        json!({"type":"assistant","sessionId":CHILD,"timestamp":START+1,"isSidechain":true,
            "message":{"role":"assistant","content":[{"type":"text","text":"Fixture reply"}]}}),
    )).unwrap();
    let mut parent = claude(home, &[], None);
    for id in ["toolu_match", "toolu_match"] {
        parent.turns[0].items.push(TurnItem::ProviderSubagent(super::super::Report {
            id: id.into(), title: None, status: Status::Running,
            summary: "Inspect".into(), started_at: Some(START), updated_at: START,
        }));
    }
    let calls = Call::in_turn(&parent.turns[0]).collect::<Vec<_>>();
    let index = Index::default();
    let mut reader = Reader::default();
    let meta = transcript.with_extension("meta.json");
    fs::write(&meta, r#"{"toolUseId":"toolu_unrelated"}"#).unwrap();
    assert!(reader.read(home, &parent, CHILD, &calls, &index, None).is_empty());
    fs::write(meta, r#"{"toolUseId":"toolu_match","finished":true}"#).unwrap();
    let rows = reader.read(home, &parent, CHILD, &calls, &index, None);
    let [child] = rows.as_slice() else { panic!("expected one matched child") };
    assert_eq!(child.id, "agent-explorer");
    assert_eq!(child.report_id.as_deref(), Some("toolu_match"));
    assert_eq!(child.preview.as_deref(), Some("Fixture reply"));
    assert_eq!(child.source.read().unwrap().id.0, child.id);
}

#[test]
fn runner_prefers_state_id_and_rereads_done_marker_without_new_parent_events() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let work = home.join("run dir");
    fs::create_dir(&work).unwrap();
    let command = concat!(
        "R=\"$HOME/run dir\"; cd /child && ",
        "(setsid nohup python3 ~/.agents/skills/codex/scripts/codex-run.py ",
        "--cwd \"$PWD\" --work-dir \"${R}\" --run-id task1 > \"$R/launch.log\" 2>&1 &)"
    );
    let parent = claude(home, &[(START + 100, command)], None);
    let parent_at = START + 100;
    let alternate = codex(home, OTHER, "/child", parent_at + 1, true);
    let active = codex(home, CHILD, "/child", parent_at + 300, false);
    fs::write(
        work.join("codex-task1-state.txt"),
        format!("OBSERVATION_ROLLOUT_THREAD_ID={CHILD}\nOBSERVED_CWD=/child\n"),
    )
    .unwrap();
    let mut reader = Reader::default();
    let index = Index::new(&[alternate, active]);
    let rows = link(&mut reader, home, &parent, &index);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, CHILD);
    assert_eq!(rows[0].link, Link::Id);
    assert_eq!(rows[0].status, Status::Running);
    assert_eq!(rows[0].model.as_deref(), Some("gpt-5.1"));
    assert_eq!(rows[0].preview.as_deref(), Some("Fixture report"));
    assert!(rows[0].source.read().is_some());
    let marker = work.join("codex-task1-done");
    fs::write(&marker, "EXIT=0\n").unwrap();
    let modified = fs::metadata(&marker).unwrap().modified().unwrap();
    assert_eq!(
        link(&mut reader, home, &parent, &index)[0].status,
        Status::Completed
    );
    fs::write(&marker, "EXIT=3\n").unwrap();
    fs::File::options().write(true).open(&marker).unwrap().set_modified(modified).unwrap();
    assert_eq!(
        link(&mut reader, home, &parent, &index)[0].status,
        Status::Attention
    );
}

#[test]
fn plain_launches_claim_distinct_nearest_children_by_tool_time_and_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let parent = claude(
        home,
        &[
            (START + 70_000, "codex exec -C /child 'first line'"),
            (
                START + 70_500,
                "cd /child/./tmp/.. && codex e 'second line'",
            ),
        ],
        None,
    );
    let agents = [
        codex(home, CHILD, "/child", START + 70_050, true),
        codex(home, OTHER, "/child", START + 70_550, true),
        codex(home, "unrelated", "/child", START + 500, true),
    ];
    let index = Index::new(&agents);
    let rows = link(&mut Reader::default(), home, &parent, &index);
    assert_eq!(
        rows.iter()
            .map(|row| (row.id.as_str(), row.link))
            .collect::<Vec<_>>(),
        vec![(CHILD, Link::Time), (OTHER, Link::Time)]
    );
}

#[test]
fn agy_child_reads_the_transcript_with_the_already_indexed_summary() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let parent = claude(home, &[(START, "cd /child && timeout 11400 agy --print fixture")], None);
    let logs = home.join("brain").join(CHILD).join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("transcript.jsonl"), json!({
        "step_index":1, "type":"PLANNER_RESPONSE", "content":"Latest reply"
    }).to_string() + "\n").unwrap();
    // The watcher has already read the databases. Only the transcript is available here.
    let index = Index::new(&[Agent {
        id: format!("agy:{CHILD}"), session_id: CHILD.into(), runtime: "agy".into(),
        path: home.join(format!("conversations/{CHILD}.db")).to_string_lossy().into_owned(),
        cwd: "/child".into(), started_at: START + 1, last_beat_at: START + 2,
        status: "idle".into(), name: "Indexed title".into(), ..Agent::default()
    }]);
    let rows = link(&mut Reader::default(), home, &parent, &index);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, CHILD);
    assert_eq!(rows[0].title, "Indexed title");
    assert_eq!(rows[0].preview.as_deref(), Some("Latest reply"));
}

#[test]
fn timeout_wrapped_agent_launch_uses_the_cd_working_directory() {
    let home = Path::new("/home/tester");
    let command = concat!(
        "zsh -lc 'set -eu; cd \"$HOME/ghq/example/duckdb-zig\"; ",
        "timeout 11400 agy --new-project --model gemini-4-neon-high ",
        "--mode auto --output-format stream-json --print fixture'",
    );
    let launches = super::shell::launches(command, None, home, Some(START.into()));
    let [launch] = launches.as_slice() else { panic!("expected one agent launch") };
    assert_eq!(launch.provider, "agy");
    assert_eq!(launch.cwd.as_deref(), Some(Path::new("/home/tester/ghq/example/duckdb-zig")));
    assert_eq!(launch.model.as_deref(), Some("gemini-4-neon-high"));
    for command in [
        "timeout --help 11400 agy --print fixture",
        "timeout --version 11400 agy --print fixture",
    ] {
        assert!(super::shell::launches(command, None, home, Some(START.into())).is_empty());
    }
}

#[test]
fn unmatched_or_nonexecuted_prompt_and_heredoc_commands_do_not_create_rows() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let parent = claude(home, &[
        (START + 10, "echo 'codex exec -C /child test'"),
        (START + 20, "cat > script <<'EOF'\ncodex exec -C /child test\nEOF\ncodex exec -C /elsewhere test"),
        (START + 30, "codex exec -C /child --help"),
    ], None);
    let index = Index::new(&[codex(home, CHILD, "/child", START + 40, true)]);
    assert!(link(&mut Reader::default(), home, &parent, &index).is_empty());
}

#[test]
fn command_resume_and_reported_id_win_without_requiring_matching_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let index = Index::new(&[
        codex(home, CHILD, "/elsewhere", START + 40, true),
        codex(home, OTHER, "/parent", START + 50, true),
    ]);
    let reported = claude(
        home,
        &[(START + 10, "codex exec test")],
        Some(&format!("thread id: {CHILD}")),
    );
    assert_eq!(
        link(&mut Reader::default(), home, &reported, &index)[0].id,
        CHILD
    );
    let command = format!("codex exec resume {CHILD} test");
    let resumed = claude(home, &[(START + 90_000, &command)], None);
    assert_eq!(
        link(&mut Reader::default(), home, &resumed, &index)[0].id,
        CHILD
    );
}

#[test]
fn codex_tool_argv_uses_the_tool_workdir_for_a_nested_shell() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let parent = home.join("parent.jsonl");
    let records = [
        json!({"type":"session_meta","timestamp":START,"payload":{"id":"parent","cwd":"/parent"}}),
        json!({"type":"event_msg","timestamp":START+1,"payload":{"type":"task_started","started_at":START+1}}),
        json!({"type":"response_item","timestamp":START+2,"payload":{"type":"function_call","name":"exec_command",
            "call_id":"call","arguments":{"command":["/bin/bash","-lc","codex exec 'nested prompt'"], "workdir":"/child"}}}),
    ];
    fs::write(
        &parent,
        records
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let agent =
        crate::scan::parsers::parse_jsonl(&parent, "codex", (START + 9).into(), (START + 9).into())
            .unwrap();
    let parent = crate::session::from_agent(&agent);
    let index = Index::new(&[codex(home, CHILD, "/child", START + 3, true)]);
    assert_eq!(
        link(&mut Reader::default(), home, &parent, &index)[0].id,
        CHILD
    );
}
