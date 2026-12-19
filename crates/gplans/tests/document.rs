use std::path::Path;

use anyhow::Result;
use gobby_plans::document::{
    PlanAcceptanceItem, PlanArtifactKind, PlanDeferral, PlanFramingHeading, PlanHeading,
    PlanIdentity, PlanIdentityError, PlanIdentitySource, PlanKind, PlanOutline, PlanOutlineError,
    PlanSection, PlanSectionDetailErrorKind, PlanSectionKind, collect_headings,
    collect_section_details, collect_section_outline, compute_fence_mask, decode_plan,
    resolve_plan_identity,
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

#[test]
fn outlines_kinds_spans_and_nearest_shallower_parents() {
    let lines = [
        "# Plan",
        "## 1 Parent",
        "~~~",
        "kind: framing",
        "~~~",
        "\u{1f}",
        "` kind:\u{1f}verification `",
        "##### 1.1 Deep",
        "kind: deferred",
        "### 1.2 Shallower",
        "kind: manifest",
        "## 2 Sibling",
        "kind: framing",
        "",
    ];
    let outline = collect_section_outline(&lines, PlanKind::Implementation);
    assert_eq!(
        outline.sections,
        [
            PlanSection {
                section_id: "1",
                parent_id: None,
                heading_level: 2,
                title: "Parent",
                kind: PlanSectionKind::Verification,
                source_span: (2, 7)
            },
            PlanSection {
                section_id: "1.1",
                parent_id: Some("1"),
                heading_level: 5,
                title: "Deep",
                kind: PlanSectionKind::Deferred,
                source_span: (8, 9)
            },
            PlanSection {
                section_id: "1.2",
                parent_id: Some("1"),
                heading_level: 3,
                title: "Shallower",
                kind: PlanSectionKind::Manifest,
                source_span: (10, 11)
            },
            PlanSection {
                section_id: "2",
                parent_id: None,
                heading_level: 2,
                title: "Sibling",
                kind: PlanSectionKind::Framing,
                source_span: (12, 14)
            },
        ]
    );
    assert!(outline.framing_headings.is_empty());
    assert!(outline.errors.is_empty());
}

#[test]
fn implementation_requires_first_visible_kind_and_explicit_noncanonical_framing() {
    let lines = [
        "## Context",
        "kind: framing",
        "## Loose",
        "kind: verification",
        "## 1 Late kind",
        "Prose first",
        "kind: deliverable",
        "### 1.1 Invalid kind",
        "kind: invalid",
        "kind: framing",
        "## 2 Empty body",
    ];
    let outline = collect_section_outline(&lines, PlanKind::Implementation);
    assert_eq!(
        outline,
        PlanOutline {
            sections: vec![],
            framing_headings: vec![PlanFramingHeading {
                line: 1,
                raw: "## Context",
                heading_level: 2
            }],
            errors: vec![
                PlanOutlineError::NoncanonicalHeading { line: 3 },
                PlanOutlineError::MissingKind { line: 5 },
                PlanOutlineError::MissingKind { line: 8 },
                PlanOutlineError::MissingKind { line: 11 },
            ],
        }
    );
}

#[test]
fn strategy_records_implicit_framing_and_rejects_duplicate_ids() {
    let lines = [
        "## Overview",
        "Context",
        "## 1 First",
        "### 1.1 Child",
        "kind: manifest",
        "### 1 Duplicate",
        "## Loose",
        "kind: verification",
    ];
    let outline = collect_section_outline(&lines, PlanKind::Strategy);
    assert_eq!(
        outline,
        PlanOutline {
            sections: vec![
                PlanSection {
                    section_id: "1",
                    parent_id: None,
                    heading_level: 2,
                    title: "First",
                    kind: PlanSectionKind::Framing,
                    source_span: (3, 3)
                },
                PlanSection {
                    section_id: "1.1",
                    parent_id: Some("1"),
                    heading_level: 3,
                    title: "Child",
                    kind: PlanSectionKind::Manifest,
                    source_span: (4, 5)
                },
            ],
            framing_headings: vec![PlanFramingHeading {
                line: 1,
                raw: "## Overview",
                heading_level: 2
            }],
            errors: vec![
                PlanOutlineError::DuplicateSectionId {
                    line: 6,
                    section_id: "1"
                },
                PlanOutlineError::NoncanonicalHeading { line: 7 }
            ],
        }
    );
}

#[test]
fn rejected_headings_bound_spans_without_reserving_ids_or_becoming_parents() {
    let lines = [
        "## 1 Accepted",
        "kind: verification",
        "### 1 Duplicate",
        "kind: framing",
        "#### 2 Child",
        "kind: deliverable",
        "## 3 Missing kind",
        "### 4 Child",
        "kind: deliverable",
        "## 3 Accepted now",
        "kind: verification",
    ];
    let outline = collect_section_outline(&lines, PlanKind::Implementation);
    let section_fields: Vec<_> = outline
        .sections
        .iter()
        .map(|section| (section.section_id, section.parent_id, section.source_span))
        .collect();
    assert_eq!(
        section_fields,
        [
            ("1", None, (1, 2)),
            ("2", Some("1"), (5, 6)),
            ("4", Some("1"), (8, 9)),
            ("3", None, (10, 11))
        ]
    );
    assert_eq!(
        outline.errors,
        [
            PlanOutlineError::DuplicateSectionId {
                line: 3,
                section_id: "1"
            },
            PlanOutlineError::MissingKind { line: 7 }
        ]
    );
}

#[test]
fn acceptance_items_follow_visible_marker_and_continuations() {
    let lines = [
        "## A1 Deliverable",
        "kind: deliverable",
        "~~~md",
        "**Acceptance:**",
        "- A1.99 - file: ignored.rs",
        "~~~",
        " **Acceptance:** ",
        "- A1.1 — test: `tests/sample.rs::example`",
        "",
        "  confirms the behavior",
        "- A1.2 - file: src/sample.rs, behavior: logs a result",
        "",
        "Prose after the list",
        "- A1.3 - file: ignored.rs",
        "## 2 Rejected heading",
        "- A1.4 - file: ignored.rs",
    ];
    let details = collect_section_details(&lines, PlanKind::Implementation);
    assert_eq!(details.sections.len(), 1);
    assert_eq!(details.sections[0].section_id, "A1");
    assert_eq!(
        details.sections[0].acceptance_items,
        [
            PlanAcceptanceItem {
                item_id: "A1.1",
                prose: "test: `tests/sample.rs::example` confirms the behavior".into(),
                artifact_kind: PlanArtifactKind::Test,
                artifact_ref: "tests/sample.rs::example".into(),
                source_line: 8,
            },
            PlanAcceptanceItem {
                item_id: "A1.2",
                prose: "file: src/sample.rs, behavior: logs a result".into(),
                artifact_kind: PlanArtifactKind::File,
                artifact_ref: "src/sample.rs".into(),
                source_line: 11,
            },
        ]
    );
    assert!(details.errors.is_empty());
}

#[test]
fn acceptance_diagnostics_distinguish_invalid_items_and_sections() {
    use PlanSectionDetailErrorKind as Error;

    let lines = [
        "## 1 Invalid items",
        "kind: deliverable",
        "**Acceptance:**",
        "- 1.1 : file: wrong-separator.rs",
        "- 1.2 - prose only",
        "- 1.2 - file: repeated.rs",
        "- 2.1 - file: wrong-section.rs",
        "- 1.ab - file: invalid-id.rs",
        "## 2 Missing block",
        "kind: deliverable",
        "## 3 Verification",
        "kind: verification",
        "**Acceptance:**",
    ];
    let details = collect_section_details(&lines, PlanKind::Implementation);
    let diagnostics: Vec<_> = details
        .errors
        .into_iter()
        .map(|error| (error.line, error.section_id, error.kind))
        .collect();
    assert_eq!(
        diagnostics,
        [
            (4, "1", Error::MalformedAcceptanceItem { item_id: "1.1" }),
            (5, "1", Error::MissingArtifact { item_id: "1.2" }),
            (6, "1", Error::DuplicateAcceptanceId { item_id: "1.2" }),
            (7, "1", Error::ForeignAcceptanceId { item_id: "2.1" }),
            (
                8,
                "1",
                Error::InvalidAcceptanceId {
                    item_id: "1.ab".into()
                }
            ),
            (3, "1", Error::EmptyAcceptance),
            (9, "2", Error::MissingAcceptance),
            (
                13,
                "3",
                Error::UnexpectedAcceptance {
                    kind: PlanSectionKind::Verification
                }
            ),
        ]
    );
}

#[test]
fn deferral_reads_the_first_bounded_yaml_fence() {
    let lines = [
        "## D1 Deferred",
        "kind: deferred",
        "```text",
        "```yaml",
        "```",
        "  ~~~~YmL metadata",
        "deferral:",
        "  task_ref: '#1234'",
        "  reason: Move the remaining work",
        "  owner: pipeline team",
        "  original_acceptance_items: [A7.3, ' 1.2 ']",
        "  ~~~~",
        "```yaml",
        "ignored: second yaml block",
        "```",
    ];
    let details = collect_section_details(&lines, PlanKind::Implementation);
    assert_eq!(details.sections.len(), 1);
    assert_eq!(details.sections[0].section_id, "D1");
    assert_eq!(
        details.sections[0].deferral,
        Some(PlanDeferral {
            task_ref: "#1234".into(),
            reason: "Move the remaining work".into(),
            owner: "pipeline team".into(),
            original_acceptance_ids: vec!["A7.3".into(), "1.2".into()],
            raw_block: lines[6..11].join("\n"),
        })
    );
    assert!(details.errors.is_empty());
}

#[test]
fn deferral_diagnostics_preserve_fence_lines_and_original_id_validation() {
    use PlanSectionDetailErrorKind as Error;

    let lines = [
        "## D1 Missing fence",
        "kind: deferred",
        "## D2 Invalid wrapper",
        "kind: deferred",
        "```yaml",
        "reason: No deferral wrapper",
        "```",
        "## D3 Missing fields",
        "kind: deferred",
        "```yaml",
        "deferral: {task_ref: '#12', owner: team}",
        "```",
        "## D4 Invalid original item",
        "kind: deferred",
        "```yaml",
        "deferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: [1.2]}",
        "```",
        "## D5 Invalid YAML",
        "kind: deferred",
        "```yaml",
        "deferral: [",
        "```",
        "## D6 Non-mapping wrapper value",
        "kind: deferred",
        "```yaml",
        "deferral: [team]",
        "```",
        "## D7 Non-list original items",
        "kind: deferred",
        "```yaml",
        "deferral: {task_ref: '#12', reason: Later, owner: team, original_acceptance_items: A7.3}",
        "```",
    ];
    let details = collect_section_details(&lines, PlanKind::Implementation);
    let diagnostics: Vec<_> = details
        .errors
        .into_iter()
        .map(|error| (error.line, error.section_id, error.kind))
        .collect();
    assert_eq!(
        diagnostics,
        [
            (1, "D1", Error::MissingDeferral),
            (5, "D2", Error::InvalidDeferralWrapper),
            (
                10,
                "D3",
                Error::MissingDeferralFields {
                    fields: vec!["reason", "original_acceptance_items"]
                }
            ),
            (
                15,
                "D4",
                Error::OriginalAcceptanceItemNotScalar { index: 1 }
            ),
            (20, "D5", Error::InvalidDeferralYaml),
            (25, "D6", Error::InvalidDeferralWrapper),
            (30, "D7", Error::OriginalAcceptanceItemsNotList),
        ]
    );
}

#[test]
fn deferral_rejects_a_structured_owner() {
    let lines = [
        "## D1 Deferred",
        "kind: deferred",
        "```yaml",
        "deferral:",
        "  task_ref: '#1234'",
        "  reason: Move the remaining work",
        "  owner: [team]",
        "  original_acceptance_items: [A7.3]",
        "```",
    ];
    let details = collect_section_details(&lines, PlanKind::Implementation);
    assert_eq!(details.sections.len(), 1);
    assert!(details.sections[0].deferral.is_none());
    assert_eq!(
        details.errors,
        [gobby_plans::document::PlanSectionDetailError {
            line: 3,
            section_id: "D1",
            kind: PlanSectionDetailErrorKind::InvalidDeferralField { field: "owner" },
        }]
    );
}

#[test]
fn deferral_skips_unused_anchored_subtrees() {
    let lines = [
        "## D1 Deferred",
        "kind: deferred",
        "```yaml",
        "deferral:",
        "  task_ref: '#1234'",
        "  reason: Move the remaining work",
        "  owner: team",
        "  original_acceptance_items: [A7.3]",
        "  unused: &unused {loop: *unused}",
        "  also_unused: [*unused, *unused]",
        "```",
    ];
    let details = collect_section_details(&lines, PlanKind::Implementation);
    assert!(details.errors.is_empty());
    assert_eq!(
        details.sections[0]
            .deferral
            .as_ref()
            .map(|deferral| deferral.owner.as_str()),
        Some("team")
    );
}
