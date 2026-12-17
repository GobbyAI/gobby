//! Invisible-Unicode stripping, ported from Python's prompt rendering tests.

use gobby_core::invisible_unicode::{InvisibleCounts, strip_invisible_unicode};

fn chars(codes: impl IntoIterator<Item = u32>) -> String {
    codes
        .into_iter()
        .map(|code| char::from_u32(code).expect("test code point is a scalar value"))
        .collect()
}

fn counts(tags: usize, zero_width: usize, bidi: usize, controls: usize) -> InvisibleCounts {
    InvisibleCounts {
        tags,
        zero_width,
        bidi,
        controls,
    }
}

#[test]
fn every_hidden_character_is_removed() {
    let controls = (0..32)
        .chain(127..160)
        .filter(|code| ![9, 10, 13].contains(code));
    let cases = [
        (chars(0xE0000..0xE0080), counts(128, 0, 0, 0)),
        (
            chars([0x200B, 0x200C, 0x200D, 0x2060, 0xFEFF]),
            counts(0, 5, 0, 0),
        ),
        (
            chars([
                0x202A, 0x202B, 0x202C, 0x202D, 0x202E, 0x2066, 0x2067, 0x2068, 0x2069,
            ]),
            counts(0, 0, 9, 0),
        ),
        (chars(controls), counts(0, 0, 0, 62)),
    ];
    for (hidden, expected) in cases {
        let (cleaned, removed) = strip_invisible_unicode(&format!("start{hidden}end\t\n\r"));
        assert_eq!(cleaned, "startend\t\n\r");
        assert_eq!(removed, expected);
        assert_eq!(removed.total(), hidden.chars().count());
    }
}

#[test]
fn clean_text_is_unchanged_and_mixed_text_is_counted() {
    let clean = "Café 日本語 😀\t\n\r\u{2065}\u{206a}\u{2029}";
    let (cleaned, removed) = strip_invisible_unicode(clean);
    assert_eq!(cleaned, clean);
    assert_eq!(removed.total(), 0);

    assert_eq!(
        strip_invisible_unicode("a\u{e0061}\u{200b}\u{202e}\u{0}b"),
        ("ab".to_owned(), counts(1, 1, 1, 1))
    );
}

#[test]
fn counts_add_by_class() {
    let mut total = counts(1, 0, 2, 0);
    total.add(counts(0, 3, 1, 4));
    assert_eq!(total, counts(1, 3, 3, 4));
    assert_eq!(total.total(), 11);
}
