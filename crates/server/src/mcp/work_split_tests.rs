use super::*;

#[test]
fn mcp_work_split_summary_waits_for_parallel_and_blocked_steps() {
    use hisyocode_core::project::work_split::{self, Assignment, Plan, Proposal, State};
    let home = tempfile::tempdir().unwrap();
    let parent = ThreadKey("codex/parent".into());
    let item = Assignment {
        title: "Work".into(), task: "Do work".into(), provider: ProviderId("codex".into()),
        model: None, remote: None, folder: None, order: 1,
    };
    let mut plan = Plan::new(parent.clone(), "Request".into(), Proposal {
        instructions: String::new(), steps: vec![item; 3],
    });
    plan.start().unwrap();
    plan.steps[0].state = State::Failed;
    plan.steps[1].state = State::Approval;
    plan.steps[2].assignment.order = 2;
    work_split::save(home.path(), &plan).unwrap();
    assert!(work_split_values(home.path(), &parent).unwrap()[0]["summary"].is_null());
    work_split::update(home.path(), &plan.id, |saved| {
        saved.steps[1].state = State::Done;
        Ok(())
    }).unwrap();
    assert!(work_split_values(home.path(), &parent).unwrap()[0]["summary"].is_null());
    work_split::update(home.path(), &plan.id, |saved| {
        saved.stop();
        Ok(())
    }).unwrap();
    assert!(work_split_values(home.path(), &parent).unwrap()[0]["summary"].is_string());
}

#[test]
fn linked_listing_includes_plans_started_from_this_desktop() {
    use hisyocode_core::project::work_split::{self, Plan, Proposal};
    let home = tempfile::tempdir().unwrap();
    let local = Plan::new(ThreadKey("@pc:h-parent".into()), "Local plan".into(), Proposal::default());
    let unrelated = Plan::new(ThreadKey("@other:h-parent".into()), "Other plan".into(), Proposal::default());
    work_split::save(home.path(), &local).unwrap();
    work_split::save(home.path(), &unrelated).unwrap();
    let remote: RemoteCall = Arc::new(|pc, scope, tool, args, _| {
        assert_eq!(pc, "pc");
        assert_eq!(scope, Scope::Read);
        assert_eq!(tool, "work_split_list");
        assert_eq!(args["thread_id"], "h-parent");
        Ok(json!({"plans":[{"plan":{"id":"remote"}}]}))
    });
    let result = call_external(&Supervisor::new(Vec::new()), home.path(), Scope::Read, "work_split_list",
        json!({"thread_id":"@pc:h-parent"}), Some(&remote), || true, None, None).unwrap();
    let plans = result["plans"].as_array().unwrap();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0]["plan"]["id"], "remote");
    assert_eq!(plans[1]["plan"]["id"], json!(local.id));
}
