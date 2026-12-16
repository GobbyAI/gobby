use anyhow::Result;
use gobby_plans::document::{compute_fence_mask, decode_plan};

#[test]
fn hashes_original_bytes_and_removes_one_utf8_bom() -> Result<()> {
    let source = decode_plan(b"\xef\xbb\xbfalpha\r\nbeta\r\n")?;
    assert_eq!(
        source.source_hash,
        "c3660080e3eee0ef1c03dd97ef4bb91bb952cf45f1ac2d52b2360e05fb201968"
    );
    assert_eq!(source.lines, ["alpha", "beta"]);
    assert_eq!(
        decode_plan(b"\xef\xbb\xbf\xef\xbb\xbf")?.lines,
        ["\u{feff}"]
    );
    Ok(())
}

#[test]
fn splits_all_plan_line_separators_without_an_extra_final_line() -> Result<()> {
    let text = "a\nb\r\nc\rd\u{b}e\u{c}f\u{1c}g\u{1d}h\u{1e}i\u{85}j\u{2028}k\u{2029}\u{2029}";
    assert_eq!(
        decode_plan(text.as_bytes())?.lines,
        ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", ""]
    );
    assert!(decode_plan(b"")?.lines.is_empty());
    Ok(())
}

#[test]
fn reports_invalid_utf8_on_line_one_with_decoded_byte_positions() {
    let cases: &[(&[u8], &str)] = &[
        (
            b"\xef\xbb\xbf\n\xff",
            "invalid UTF-8: 'utf-8' codec can't decode byte 0xff in position 1: invalid start byte",
        ),
        (
            b"\xe2a",
            "invalid UTF-8: 'utf-8' codec can't decode byte 0xe2 in position 0: invalid continuation byte",
        ),
        (
            b"\xe2\x82",
            "invalid UTF-8: 'utf-8' codec can't decode bytes in position 0-1: unexpected end of data",
        ),
    ];
    for (bytes, message) in cases {
        let error = decode_plan(bytes).expect_err("invalid UTF-8 must be refused");
        assert_eq!(error.line, 1);
        assert_eq!(error.to_string(), *message);
    }
}

#[test]
fn masks_open_and_closed_fences_with_the_expected_delimiter() {
    let lines = [
        "# Outside",
        "   ```` markdown",
        "```",
        "    ````",
        "~~~~",
        "```` extra",
        " ````` \t",
        "# Outside",
        "~~~ markdown",
        "```",
        "~~~\u{1f}",
        "# Outside",
        "    ~~~",
        "## Outside",
    ];
    assert_eq!(
        compute_fence_mask(&lines),
        (
            vec![
                false, true, true, true, true, true, true, false, true, true, true, false, false,
                false
            ],
            None
        )
    );
}

#[test]
fn reports_the_one_based_line_of_an_unclosed_fence() {
    let lines = ["# Outside", "  ~~~~", "~~~", "# Still fenced"];
    assert_eq!(
        compute_fence_mask(&lines),
        (vec![false, true, true, true], Some(2))
    );
}
