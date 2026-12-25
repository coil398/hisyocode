use super::parse_soak;

#[test]
fn soak_defaults_to_one_and_accepts_positive_integers() {
    assert_eq!(parse_soak(None).unwrap(), 1);
    assert_eq!(parse_soak(Some("10")).unwrap(), 10);
}

#[test]
fn soak_rejects_invalid_and_overflowing_values() {
    for value in ["", "0", "-1", "1.5", "abc", "18446744073709551615"] {
        assert!(parse_soak(Some(value)).is_err(), "{value}");
    }
}
