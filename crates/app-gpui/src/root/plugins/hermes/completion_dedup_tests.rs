use super::*;

fn row(running: bool) -> SessionRow {
    SessionRow { id: "s".into(), title: "s".into(), source: "gui".into(), activity: 1,
        running, waiting: false, tool_activity: None, model: None }
}

#[test]
fn push_and_listing_deduplicate_per_turn_and_reset_for_next_turn() {
    let mut completed_pushed = BTreeSet::from(["s".to_owned()]);
    let pushed_terminal = BTreeSet::from(["s".to_owned()]);
    assert!(pushed_terminal.contains("s"));
    assert!(!completed_pushed.is_empty());
    let empty = BTreeSet::new();
    assert!(!listing_completion(&row(false), Some(&row(true)), &mut completed_pushed, &empty));
    assert!(completed_pushed.is_empty());

    listing_completion(&row(true), Some(&row(false)), &mut completed_pushed, &empty);
    assert!(completed_pushed.is_empty());
    assert!(listing_completion(&row(false), Some(&row(true)), &mut completed_pushed, &empty));
}
