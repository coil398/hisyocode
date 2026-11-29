#[path = "../../test_home.rs"]
mod test_home;

use hisyocode_core::{pi, secretary, skills};
use std::fs;

#[test]
fn secretary_home_seeds_current_skills_and_refreshes_managed_files() {
    let home = secretary::home_dir();
    assert!(test_home::isolated(&home));
    let dir = skills::ensure().unwrap();
    assert!(dir.join("hisyocode-guide/docs/usage.md").is_file());
    assert!(dir.join("hisyocode-bug/SKILL.md").is_file());
    for id in ["fleet-glance", "how-to", "voice-talk"] {
        assert!(!dir.join(id).exists(), "{id}");
    }

    secretary::ensure().unwrap();
    let ids = [
        "bug", "db", "extend", "guide", "inspect", "memory", "ops", "voice",
    ];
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
        fs::write(dir.join(format!("hisyocode-{id}/SKILL.md")), "利用者の手順").unwrap();
    }

    pi::seed().unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("hisyocode-guide/docs/usage.md")).unwrap(),
        include_str!("../secretary-agent/skills/guide/docs/usage.md")
    );
    for id in ["bug", "db", "extend", "guide", "inspect"] {
        let skill = fs::read_to_string(dir.join(format!("hisyocode-{id}/SKILL.md"))).unwrap();
        assert!(skill.starts_with(&format!("---\nname: hisyocode-{id}\n")));
    }
    for id in ["memory", "ops", "voice"] {
        assert_eq!(
            fs::read_to_string(dir.join(format!("hisyocode-{id}/SKILL.md"))).unwrap(),
            "利用者の手順"
        );
    }
    for path in ["AGENTS.md", ".pi/SYSTEM.md"] {
        assert_ne!(fs::read_to_string(home.join(path)).unwrap(), "古い内容");
    }
}
