#[test]
fn sender_name_prefixes_the_prompt() {
    assert_eq!(super::with_sender("やって".into(), Some("Claude")), "[Claude からの依頼]\nやって");
    assert_eq!(super::with_sender("やって".into(), Some(" ")), "やって");
    assert_eq!(super::with_sender("やって".into(), None), "やって");
}
