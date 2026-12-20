use super::{Int, lax_int};

/// Python's accepted and rejected `limit` forms, captured from its record router.
#[test]
fn lax_int_matches_python_forms() {
    let accepted = [
        ("+5", 5),
        ("-5", -5),
        ("1_000", 1000),
        ("05", 5),
        ("5.0", 5),
        ("5.00", 5),
        ("-0", 0),
        (" 5 ", 5),
        ("\t5", 5),
        ("5\u{a0}", 5),
        ("\u{2003}5", 5),
        ("1_0.0", 10),
        ("0_0", 0),
        ("000", 0),
        ("-0.0", 0),
        ("-9223372036854775808", i64::MIN),
    ];
    for (raw, value) in accepted {
        assert_eq!(lax_int(raw), Int::Valid(value), "{raw:?}");
    }
    let rejected = [
        "", "abc", "1.5", "5.", ".0", "1e3", "0x10", "\u{ff15}", "\u{665}", "5_", "_5", "1__0",
        "+_5", "-", "+", "--5", "+-5", "5.0_0", "5.0.0",
    ];
    for raw in rejected {
        assert_eq!(lax_int(raw), Int::Invalid, "{raw:?}");
    }
    for raw in [
        "99999999999999999999",
        "9223372036854775808",
        "-9_223_372_036_854_775_809",
    ] {
        assert_eq!(lax_int(raw), Int::Overflow, "{raw:?}");
    }
}
