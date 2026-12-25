use super::*;

#[gpui::test]
fn project_assignments_saves_name_and_accounts_and_discards_with_escape(
    cx: &mut gpui::TestAppContext,
) {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let accounts = AccountHome::for_location(home, &Location::Native).unwrap();
    let profile = "project-work";
    accounts.create("codex", profile).unwrap();
    accounts.set_label("codex", Some(profile), "Work").unwrap();
    let project =
        agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![])
            .unwrap();
    let id = project.id.clone();
    let role = ProjectRole {
        name: "Writer".into(),
        provider: ProviderId("codex".into()),
        model: Some("test-model".into()),
        effort: Some("high".into()),
    };
    let project =
        agent_projects::update(home, &id, |project| project.roles.push(role.clone())).unwrap();

    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.to_owned());
        root.apply_agent_projects(projects::Projects::load(home));
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    view.update(cx, |root, cx| {
        root.edit_agent_project(None);
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("project-assignments-open").is_none());
    view.update(cx, |root, cx| {
        root.edit_agent_project(Some(id.clone()));
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("project-assignments-open").is_some());
    cx.simulate_keystrokes("tab tab tab enter");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("project-assignments-panel").is_some());
    assert!(cx.debug_bounds("project-account-codex-0").is_some());
    assert!(cx.debug_bounds("project-account-codex-1").is_some());
    assert!(cx.debug_bounds("project-account-claude-0").is_none());
    view.read_with(cx, |root, _| {
        assert_eq!(
            root.project_assignments.as_ref().unwrap().rows[1].label,
            "Work"
        );
    });

    cx.simulate_keystrokes("cmd-a backspace shift-tab enter");
    view.read_with(cx, |root, _| {
        let dialog = root.project_assignments.as_ref().unwrap();
        assert_eq!(
            dialog.error.as_deref(),
            Some(root.label("担当の名前を入力してください"))
        );
        assert_eq!(dialog.field(), Some(InputField::ProjectRoleName(0)));
    });
    assert_eq!(agent_projects::load(home, &id).unwrap().unwrap(), project);
    cx.simulate_input("Editor");
    cx.simulate_keystrokes("tab tab tab tab tab space tab tab enter");
    let saved = agent_projects::load(home, &id).unwrap().unwrap();
    assert_eq!(
        saved.roles,
        [ProjectRole {
            name: "Editor".into(),
            ..role
        }]
    );
    assert_eq!(
        saved.accounts,
        BTreeMap::from([("codex".into(), vec![profile.into()])])
    );
    assert_eq!(saved.revision, project.revision + 1);
    view.read_with(cx, |root, _| {
        assert!(root.project_editor.is_some());
        assert!(root.project_assignments.is_none());
    });

    cx.simulate_keystrokes("space tab tab tab tab space tab space escape");
    assert_eq!(agent_projects::load(home, &id).unwrap().unwrap(), saved);
    view.read_with(cx, |root, _| {
        assert!(root.project_editor.is_some());
        assert!(root.project_assignments.is_none());
    });
}

#[gpui::test]
fn project_assignments_adds_role_and_saves_catalog_choices(cx: &mut gpui::TestAppContext) {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let project =
        agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![])
            .unwrap();
    let id = project.id;
    model_prefs::hide(home, "hidden-model").unwrap();
    let (view, cx) = cx.add_window_view(|_, _| {
        let mut root = RootView::with_sessions(vec![]);
        root.refresh.home = Some(home.to_owned());
        root.apply_agent_projects(projects::Projects::load(home));
        let model = |id: &str, name: &str| Model {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        };
        root.models.entries = [
            ("claude", vec![model("claude-model", "Claude Model")]),
            (
                "codex",
                vec![
                    model("unrelated-id", "General Model"),
                    model("hidden-model", "Launch Hidden"),
                    Model {
                        efforts: vec!["low".into(), "high".into()],
                        ..model("release-id", "Launch Model")
                    },
                ],
            ),
        ]
        .into_iter()
        .map(|(provider, models)| model_catalog::ModelList {
            provider: provider.into(),
            location: Location::Native,
            state: ModelState::Ready,
            failure: None,
            fetched_at_ms: Some(1),
            models,
        })
        .collect();
        root.open_project_assignments(id.clone());
        root
    });
    cx.simulate_resize(gpui::size(px(1200.), px(800.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    cx.run_until_parked();
    cx.simulate_keystrokes("space");
    view.read_with(cx, |root, _| {
        let dialog = root.project_assignments.as_ref().unwrap();
        assert_eq!(dialog.field(), Some(InputField::ProjectRoleName(0)));
        assert_eq!(dialog.picker.as_ref().unwrap().index, 0);
        assert_eq!(
            dialog.roles[0],
            ProjectRole {
                name: String::new(),
                provider: ProviderId("claude".into()),
                model: None,
                effort: None,
            }
        );
    });
    cx.simulate_input("Editor");
    cx.simulate_keystrokes("tab space");
    view.read_with(cx, |root, _| {
        assert!(root.project_assignments.as_ref().unwrap().picker.is_none());
    });
    cx.simulate_keystrokes("space tab tab tab enter tab");
    cx.simulate_input("launch");
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(cx.debug_bounds("project-role-model-default").is_some());
    assert!(cx.debug_bounds("project-role-model-release-id").is_some());
    view.read_with(cx, |root, _| {
        let dialog = root.project_assignments.as_ref().unwrap();
        let picker = dialog.picker.as_ref().unwrap();
        assert_eq!(picker.query, "launch");
        let models = root.project_role_models(dialog, picker).unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["release-id"]
        );
    });
    cx.simulate_keystrokes("tab down enter tab tab tab space");
    assert!(
        agent_projects::load(home, &id)
            .unwrap()
            .unwrap()
            .roles
            .is_empty()
    );
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |root, _| {
        let dialog = root.project_assignments.as_ref().unwrap();
        assert!(dialog.picker.is_none());
        assert_eq!(dialog.target, Target::Picker(0));
    });
    cx.simulate_keystrokes("shift-tab shift-tab enter");
    let saved = agent_projects::load(home, &id).unwrap().unwrap();
    assert_eq!(
        saved.roles,
        [ProjectRole {
            name: "Editor".into(),
            provider: ProviderId("codex".into()),
            model: Some("release-id".into()),
            effort: Some("high".into()),
        }]
    );

    view.update(cx, |root, cx| {
        root.open_project_assignments(id.clone());
        cx.notify();
    });
    cx.simulate_keystrokes("tab enter tab tab enter");
    view.read_with(cx, |root, _| {
        let dialog = root.project_assignments.as_ref().unwrap();
        assert_eq!(
            dialog.roles[0],
            ProjectRole {
                provider: ProviderId("claude".into()),
                model: None,
                effort: None,
                ..saved.roles[0].clone()
            }
        );
    });
    cx.simulate_keystrokes("escape escape");
    assert_eq!(agent_projects::load(home, &id).unwrap().unwrap(), saved);
}
