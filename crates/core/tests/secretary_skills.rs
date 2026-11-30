#[path = "../../test_home.rs"]
mod test_home;

use hisyocode_core::{pi, secretary, skills};
use std::fs;

#[test]
fn secretary_home_seeds_current_skills_and_refreshes_managed_files() {
    let home = secretary::home_dir();
    assert!(test_home::isolated(&home));
    let dir = home.join("skills");
    let sample = dir.join("fleet-glance");
    fs::create_dir_all(sample.join("docs")).unwrap();
    fs::write(
        sample.join("SKILL.md"),
        "---\nname: 一覧の答え方\ndescription: エージェントの状態を聞かれたとき、待ちを先に言う\n---\n\n待ちがいるときは名前と最後の一文を先に出す。実行中はタスク名だけ。聞かれていない件数は言わない。\n",
    ).unwrap();
    fs::write(sample.join("docs/my-notes.md"), "利用者のメモ").unwrap();

    pi::seed().unwrap();
    assert!(!sample.join("SKILL.md").exists());
    assert_eq!(
        fs::read_to_string(sample.join("docs/my-notes.md")).unwrap(),
        "利用者のメモ"
    );
    assert!(dir.join("hisyocode-guide/docs/usage.md").is_file());
    assert!(dir.join("hisyocode-bug/SKILL.md").is_file());

    secretary::ensure().unwrap();
    let ids = [
        "bug", "db", "extend", "guide", "inspect", "memory", "ops", "voice",
    ];
    for id in ids {
        let path = dir.join(format!("hisyocode-{id}/SKILL.md"));
        let raw = fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
        fs::write(path, raw.replace('\n', "\r\n")).unwrap();
    }
    let installed = skills::list().unwrap();
    let context = skills::context_block();
    for id in ids {
        let id = format!("hisyocode-{id}");
        let skill = installed.iter().find(|skill| skill.id == id).unwrap();
        assert_eq!(skill.name, id);
        assert!(!skill.description.is_empty());
        assert!(context.contains(&format!("\n# SKILL {id}\n")), "{id}");
    }
    assert!(home.join("bin/hisyocode").is_file());

    for path in [
        "AGENTS.md",
        ".pi/SYSTEM.md",
        "skills/hisyocode-bug/SKILL.md",
        "skills/hisyocode-db/SKILL.md",
        "skills/hisyocode-extend/SKILL.md",
        "skills/hisyocode-guide/SKILL.md",
        "skills/hisyocode-guide/docs/usage.md",
        "skills/hisyocode-inspect/SKILL.md",
    ] {
        fs::write(home.join(path), "古い内容").unwrap();
    }
    for id in ["memory", "ops", "voice"] {
        fs::write(dir.join(format!("hisyocode-{id}/SKILL.md")), "古い内容").unwrap();
    }
    skills::set_enabled("hisyocode-voice", false).unwrap();
    let custom = dir.join("my-skill/SKILL.md");
    fs::create_dir_all(custom.parent().unwrap()).unwrap();
    fs::write(
        &custom,
        "---\nname: my-skill\ndescription: 利用者の手順\n---\n",
    )
    .unwrap();
    let dropped = dir.join("hisyocode-guide/docs/dropped.md");
    fs::write(&dropped, "配布が終わった文書").unwrap();
    fs::write(dir.join("hisyocode-guide/docs/local.md"), "追記メモ").unwrap();
    let manifest = dir.join(".bundled-skills.json");
    let mut paths: Vec<String> = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    paths.push("hisyocode-guide/docs/dropped.md".into());
    fs::write(&manifest, serde_json::to_vec(&paths).unwrap()).unwrap();

    pi::seed().unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("hisyocode-guide/docs/usage.md")).unwrap(),
        include_str!("../secretary-agent/skills/guide/docs/usage.md")
    );
    for id in ids {
        let skill = fs::read_to_string(dir.join(format!("hisyocode-{id}/SKILL.md"))).unwrap();
        let mut lines = skill.lines();
        assert_eq!(lines.next(), Some("---"));
        assert_eq!(lines.next(), Some(format!("name: hisyocode-{id}").as_str()));
    }
    let voice = skills::list().unwrap().into_iter()
        .find(|skill| skill.id == "hisyocode-voice").unwrap();
    assert!(!voice.enabled);
    assert!(!skills::context_block().contains("\n# SKILL hisyocode-voice\n"));
    assert!(!dropped.exists());
    assert_eq!(
        fs::read_to_string(dir.join("hisyocode-guide/docs/local.md")).unwrap(),
        "追記メモ"
    );
    assert!(fs::read_to_string(custom).unwrap().contains("利用者の手順"));
    for path in ["AGENTS.md", ".pi/SYSTEM.md"] {
        assert_ne!(fs::read_to_string(home.join(path)).unwrap(), "古い内容");
    }
}
