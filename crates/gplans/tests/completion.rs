use std::collections::BTreeSet;

use gobby_plans::{
    completion::{
        CoverageOwner, MissingCompletionIdentity, SectionCompletion, classify_section_completion,
    },
    document::{PlanKind, PlanSectionDetails, collect_section_details},
};

const FIRST: &str = "covers:7:A1:A1.1";
const SECOND: &str = "covers:7:A1:A1.2";
const OTHER: &str = "covers:7:A2:A2.1";

#[test]
fn single_owner_completion_uses_delivery_or_landing() {
    let details = details();
    let result = classify(
        &details,
        &[
            owner("first", &[FIRST, SECOND, FIRST]),
            CoverageOwner {
                is_closed: false,
                closed_reason: None,
                has_landed_commit: true,
                ..owner("other", &[OTHER])
            },
        ],
    );
    assert_eq!(result.completed, BTreeSet::from(["A1", "A2"]));
    assert_eq!(result.executed, BTreeSet::from(["A1"]));

    for reason in ["superseded", "wont_do", "moot"] {
        let result = classify(
            &details,
            &[CoverageOwner {
                closed_reason: Some(reason),
                has_landed_commit: true,
                ..owner("first", &[FIRST, SECOND])
            }],
        );
        assert_eq!(
            result,
            SectionCompletion::default(),
            "excluded close reason {reason}"
        );
    }

    let result = classify(
        &details,
        &[CoverageOwner {
            is_epic: true,
            ..owner("first", &[FIRST, SECOND])
        }],
    );
    assert_eq!(result.completed, BTreeSet::from(["A1"]));
    assert!(result.executed.is_empty());
    assert_eq!(
        classify_section_completion("", "7", &details, &[]),
        Err(MissingCompletionIdentity)
    );
    assert_eq!(
        classify_section_completion("project", "", &details, &[]),
        Err(MissingCompletionIdentity)
    );
}

#[test]
fn executed_sections_require_done_and_closed_leaves_for_each_item() {
    let details = details();
    let result = classify(
        &details,
        &[
            owner("first", &[FIRST]),
            owner("second", &[SECOND]),
            CoverageOwner {
                closed_reason: Some("superseded"),
                ..owner("replaced", &[SECOND])
            },
        ],
    );
    assert_eq!(result.executed, BTreeSet::from(["A1"]));
    assert!(result.completed.is_empty());

    for blocker in [
        CoverageOwner {
            project_id: "foreign",
            ..owner("foreign", &[FIRST])
        },
        CoverageOwner {
            is_epic: true,
            ..owner("epic", &[FIRST])
        },
        CoverageOwner {
            is_closed: false,
            ..owner("open", &[FIRST])
        },
    ] {
        let result = classify(&details, &[owner("first", &[FIRST, SECOND]), blocker]);
        assert_eq!(result, SectionCompletion::default());
    }
    let result = classify(
        &details,
        &[
            owner("first", &[FIRST]),
            CoverageOwner {
                closed_reason: Some("superseded"),
                ..owner("other", &[SECOND])
            },
        ],
    );
    assert_eq!(result, SectionCompletion::default());
}

#[test]
fn missing_or_unrelated_coverage_proves_nothing() {
    let result = classify(
        &details(),
        &[
            owner("partial", &[FIRST]),
            owner("other-plan", &["covers:8:A1:A1.2"]),
            owner("near-match", &["covers:7:A2:A2.1-extra"]),
            CoverageOwner {
                project_id: "foreign",
                ..owner("foreign", &[OTHER])
            },
        ],
    );
    assert_eq!(result, SectionCompletion::default());
}

fn owner<'a>(task_id: &'a str, labels: &'a [&'a str]) -> CoverageOwner<'a> {
    CoverageOwner {
        task_id,
        project_id: "project",
        labels,
        is_epic: false,
        is_closed: true,
        closed_reason: Some("done"),
        has_landed_commit: false,
    }
}

fn details() -> PlanSectionDetails<'static> {
    collect_section_details(
        &[
            "## A1 Deliver one",
            "kind: deliverable",
            "**Acceptance:**",
            "- A1.1 - file: first.rs",
            "- A1.2 - file: second.rs",
            "## A2 Deliver two",
            "kind: deliverable",
            "**Acceptance:**",
            "- A2.1 - file: other.rs",
        ],
        PlanKind::Implementation,
    )
}

fn classify<'a>(
    details: &PlanSectionDetails<'a>,
    owners: &[CoverageOwner<'_>],
) -> SectionCompletion<'a> {
    classify_section_completion("project", "7", details, owners)
        .expect("project and plan identified")
}
