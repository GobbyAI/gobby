use std::path::Path;

use anyhow::Result;
use gobby_plans::document::{
    PlanHeading, PlanIdentity, PlanIdentityError, PlanIdentitySource, PlanKind, collect_headings,
    compute_fence_mask, decode_plan, resolve_plan_identity,
};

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

#[test]
fn collects_heading_levels_and_source_lines_outside_fences() -> Result<()> {
    let source = decode_plan(
        concat!(
            "# Document title\r\n",
            "## Preface  \r\n",
            "   ## Indented\r\n",
            "##Missing whitespace\r\n",
            "####### Too deep\r\n",
            "~~~\r\n",
            "## Hidden\r\n",
            "~~~\r\n",
            "######\tEnd\r\n",
            "```\r\n",
            "## Also hidden\r\n",
        )
        .as_bytes(),
    )?;
    assert_eq!(
        collect_headings(&source.lines),
        [
            PlanHeading {
                line_index: 1,
                raw: "## Preface  ",
                level: 2,
                section_id: None,
                title: "Preface"
            },
            PlanHeading {
                line_index: 8,
                raw: "######\tEnd",
                level: 6,
                section_id: None,
                title: "End"
            },
        ]
    );
    Ok(())
}

#[test]
fn parses_canonical_section_ids_and_strips_one_title_separator() {
    let lines = [
        "## § A12b.3c.Z9 ) First",
        "### 2.4.: Keep colon",
        "#### 4a- Fourth  ",
        "##### 5",
        "###### 6: Sixth",
    ];
    let headings = collect_headings(&lines);
    let fields: Vec<_> = headings
        .iter()
        .map(|heading| (heading.section_id, heading.title))
        .collect();
    assert_eq!(
        fields,
        [
            (Some("A12b.3c.Z9"), "First"),
            (Some("2.4"), ": Keep colon"),
            (Some("4a"), "Fourth"),
            (Some("5"), ""),
            (Some("6"), "Sixth"),
        ]
    );
}

#[test]
fn distinguishes_decimal_ids_from_noncanonical_headings() {
    let lines = [
        "##\u{1f}§\u{a0}٣.4\u{a0}: Decimal",
        "## ² Superscript",
        "## A٣ ASCII-only prefixed digits",
        "## 1.2X Shorter matching prefix",
        "## 8Z Noncanonical suffix",
        "## \t",
    ];
    let headings = collect_headings(&lines);
    let fields: Vec<_> = headings
        .iter()
        .map(|heading| (heading.section_id, heading.title))
        .collect();
    assert_eq!(
        fields,
        [
            (Some("٣.4"), "Decimal"),
            (None, "² Superscript"),
            (None, "A٣ ASCII-only prefixed digits"),
            (Some("1"), "2X Shorter matching prefix"),
            (None, "8Z Noncanonical suffix"),
            (None, ""),
        ]
    );
}

#[test]
fn uses_the_first_unfenced_embedded_plan_id_before_the_filename() {
    let lines = [
        "# Plan",
        "~~~ markdown",
        "**Plan ID:** fenced",
        "~~~",
        "**Plan ID:**",
        "\u{1f}> **Plan ID:** `draft plan`.;,",
        "**Plan ID:** later",
    ];
    let identity = resolve_plan_identity(
        Path::new("task-23-name.md"),
        &lines,
        None,
        PlanKind::Implementation,
    );
    assert_eq!(
        identity,
        PlanIdentity {
            plan_id: Some("draft plan"),
            source_line: 6,
            source: PlanIdentitySource::Embedded,
            error: None,
            missing_implementation_id: false,
        }
    );
    let blank_first = resolve_plan_identity(
        Path::new("task-23.md"),
        &["**Plan ID:** ;", "**Plan ID:** later"],
        None,
        PlanKind::Implementation,
    );
    assert_eq!(
        (
            blank_first.plan_id,
            blank_first.source_line,
            blank_first.source
        ),
        (Some(""), 1, PlanIdentitySource::Embedded)
    );
    assert!(blank_first.missing_implementation_id);
}

#[test]
fn cleans_overrides_and_attributes_identity_errors_to_their_source() {
    let path = Path::new("task-31.md");
    let lines = ["# Draft", "**Plan ID:** 'draft ID';"];
    let mismatch = resolve_plan_identity(
        path,
        &lines,
        Some("\"alternate ID\";"),
        PlanKind::Implementation,
    );
    assert_eq!(
        mismatch,
        PlanIdentity {
            plan_id: Some("alternate ID"),
            source_line: 1,
            source: PlanIdentitySource::Override,
            error: Some(PlanIdentityError::OverrideMismatch {
                line: 2,
                embedded: "draft ID",
                override_id: "alternate ID"
            }),
            missing_implementation_id: false,
        }
    );
    let same = resolve_plan_identity(path, &lines, Some("draft ID"), PlanKind::Implementation);
    assert_eq!(
        (same.plan_id, same.source, same.error),
        (Some("draft ID"), PlanIdentitySource::Override, None)
    );
    let blank = resolve_plan_identity(path, &lines, Some(" ` `, "), PlanKind::Implementation);
    assert_eq!(
        (blank.plan_id, blank.source_line, blank.source, blank.error),
        (
            None,
            1,
            PlanIdentitySource::Override,
            Some(PlanIdentityError::BlankOverride)
        )
    );
    assert!(blank.missing_implementation_id);
}

#[test]
fn falls_back_only_to_matching_task_filename_stems() {
    for (path, expected_id) in [
        ("task-٣٤-subject.md", "٣٤"),
        ("notes/task-٣٤_extra.md", "٣٤"),
        ("task-٣٤", "٣٤"),
        ("task-123.", "123"), // Python 3.14 treats the final dot as a suffix.
    ] {
        let identity = resolve_plan_identity(Path::new(path), &[], None, PlanKind::Implementation);
        assert_eq!(
            (identity.plan_id, identity.source_line, identity.source),
            (Some(expected_id), 1, PlanIdentitySource::Filename),
            "{path}"
        );
        assert!(!identity.missing_implementation_id);
    }
    let invalid = resolve_plan_identity(
        Path::new("task-34suffix.md"),
        &[],
        None,
        PlanKind::Implementation,
    );
    assert_eq!(
        (invalid.plan_id, invalid.source),
        (None, PlanIdentitySource::Missing)
    );
}

#[test]
fn flags_missing_and_unknown_plan_ids_only_for_implementation() {
    for lines in [&[][..], &["intro", "**Plan ID:** unknown"][..]] {
        let path = Path::new("draft.md");
        let implementation = resolve_plan_identity(path, lines, None, PlanKind::Implementation);
        assert!(implementation.missing_implementation_id);
        assert_eq!(
            implementation.source_line,
            if lines.is_empty() { 1 } else { 2 }
        );
        let strategy = resolve_plan_identity(path, lines, None, PlanKind::Strategy);
        assert!(!strategy.missing_implementation_id);
        assert_eq!(strategy.plan_id, implementation.plan_id);
    }
}
