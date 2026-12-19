use gobby_plans::document::{
    PlanKind, PlanManifest, PlanManifestEntry, PlanManifestErrorKind as Error,
    PlanManifestField as Field, PlanManifestInvariantError,
    PlanManifestInvariantErrorKind as Invariant, collect_draft_manifest, collect_section_details,
    collect_section_outline, validate_manifest_invariants,
};

#[test]
fn draft_manifest_reads_the_first_bounded_yaml_fence() {
    let lines = [
        "## 1 Code change",
        "kind: deliverable",
        "## M1 Task Manifest",
        "kind: manifest",
        "```text",
        "```yaml ignored",
        "```",
        "~~~YmL manifest",
        "- title: Update the parser",
        "  category: code",
        "  task_type: ' Fix '",
        "  depends_on: ['2']",
        "  validation_criteria: Targeted integration tests pass",
        "  labels: [sample-label]",
        "  assigned_agent: example-assignee",
        "  implementation_domain: backend",
        "  tdd: true",
        "  source_section: '1'",
        "- title: yes",
        "  category: docs",
        "  task_type: documentation",
        "  validation_criteria: Example commands still work",
        "  tdd: no",
        "  source_section: '2'",
        "- title: Document the follow-up",
        "  category: docs",
        "  task_type: chore",
        "  validation_criteria: Notes describe the behavior",
        "  tdd: 'no'",
        "  source_section: '3'",
        "~~~",
        "```yaml",
        "[ignored second block]",
        "```",
    ];
    let manifest = collect_draft_manifest(&lines, PlanKind::Implementation);
    assert_eq!(
        manifest.entries,
        [
            PlanManifestEntry {
                title: "Update the parser".into(),
                category: "code".into(),
                task_type: "simple_fix".into(),
                depends_on: vec!["2".into()],
                validation_criteria: "Targeted integration tests pass".into(),
                labels: vec!["sample-label".into()],
                assigned_agent: Some("example-assignee".into()),
                implementation_domain: Some("backend".into()),
                tdd: true,
                source_section: "1".into(),
                source_line: 8,
            },
            PlanManifestEntry {
                title: "yes".into(),
                category: "docs".into(),
                task_type: "chore".into(),
                depends_on: vec![],
                validation_criteria: "Example commands still work".into(),
                labels: vec![],
                assigned_agent: None,
                implementation_domain: None,
                tdd: false,
                source_section: "2".into(),
                source_line: 8,
            },
            PlanManifestEntry {
                title: "Document the follow-up".into(),
                category: "docs".into(),
                task_type: "chore".into(),
                depends_on: vec![],
                validation_criteria: "Notes describe the behavior".into(),
                labels: vec![],
                assigned_agent: None,
                implementation_domain: None,
                tdd: false,
                source_section: "3".into(),
                source_line: 8,
            },
        ]
    );
    assert!(manifest.errors.is_empty());
}

#[test]
fn draft_manifest_enforces_section_rules() {
    let duplicate = [
        "## M1 Task Manifest",
        "kind: manifest",
        "## M2 Extra manifest",
        "kind: manifest",
    ];
    let strategy = collect_draft_manifest(&duplicate, PlanKind::Strategy);
    assert_eq!(
        diagnostics(strategy),
        [
            (1, None, Error::StrategyManifest),
            (3, None, Error::StrategyManifest)
        ]
    );
    let implementation = collect_draft_manifest(&duplicate, PlanKind::Implementation);
    assert_eq!(
        diagnostics(implementation),
        [(3, None, Error::MultipleManifests)]
    );

    let misplaced = [
        "## M1 Task Manifest",
        "kind: manifest",
        "## 1 Later section",
        "kind: framing",
        "```yaml",
        "- ignored",
        "```",
    ];
    let implementation = collect_draft_manifest(&misplaced, PlanKind::Implementation);
    assert_eq!(
        diagnostics(implementation),
        [
            (1, None, Error::ManifestNotLast),
            (1, None, Error::MissingYaml)
        ]
    );
    assert_eq!(
        collect_draft_manifest(&misplaced[2..], PlanKind::Implementation),
        PlanManifest::default()
    );
}

#[test]
fn draft_manifest_distinguishes_missing_invalid_and_empty_yaml() {
    let cases: &[(&[&str], usize, Error)] = &[
        (&["```yaml", "- ignored"], 1, Error::MissingYaml),
        (&["```yaml", "[", "```"], 3, Error::InvalidYaml),
        (&["```yaml", "[]", "```"], 3, Error::ExpectedNonemptyList),
        (
            &["```yaml", "title: Wrong root shape", "```"],
            3,
            Error::ExpectedNonemptyList,
        ),
        (
            &["```yaml", "- {title: first, title: second}", "```"],
            3,
            Error::InvalidYaml,
        ),
    ];
    for (body, line, kind) in cases {
        let mut lines = vec!["## M1 Task Manifest", "kind: manifest"];
        lines.extend_from_slice(body);
        let manifest = collect_draft_manifest(&lines, PlanKind::Implementation);
        assert!(manifest.entries.is_empty());
        assert_eq!(manifest.errors.len(), 1);
        assert_eq!(
            (&manifest.errors[0].kind, manifest.errors[0].line),
            (kind, *line)
        );
    }
}

#[test]
fn draft_manifest_keeps_valid_siblings_of_invalid_entries() {
    let lines = [
        "## M1 Task Manifest",
        "kind: manifest",
        "```yaml",
        "- unexpected scalar",
        "- {title: false, category: docs, task_type: task, validation_criteria: Pass, tdd: false, source_section: A1}",
        "- {title: Invalid flag, category: docs, task_type: task, validation_criteria: Pass, tdd: 'not-a-flag', source_section: A1}",
        "- {title: Unknown task, category: docs, task_type: other, validation_criteria: Pass, tdd: false, source_section: A1}",
        "- {title: Unknown category, category: planning, task_type: task, validation_criteria: Pass, tdd: false, source_section: A1}",
        "- {title: Invalid TDD, category: docs, task_type: task, validation_criteria: Pass, tdd: true, source_section: A1}",
        "- {title: Missing domain, category: code, task_type: task, validation_criteria: Pass, tdd: false, source_section: A1}",
        "- {title: Invalid domain, category: code, implementation_domain: other, task_type: task, validation_criteria: Pass, tdd: false, source_section: A1}",
        "- {title: Bad labels, category: docs, task_type: task, validation_criteria: Pass, tdd: false, labels: [1], source_section: A1}",
        "- {title: Kept row, category: docs, task_type: task, validation_criteria: Pass, tdd: false, source_section: A2}",
        "```",
    ];
    let manifest = collect_draft_manifest(&lines, PlanKind::Implementation);
    assert_eq!(
        manifest
            .entries
            .iter()
            .map(|entry| entry.title.as_str())
            .collect::<Vec<_>>(),
        ["Kept row"]
    );
    assert_eq!(
        diagnostics(manifest),
        [
            (3, Some(1), Error::EntryNotMapping),
            (3, Some(2), Error::MissingFields(vec![Field::Title])),
            (3, Some(3), Error::InvalidField(Field::Tdd)),
            (3, Some(4), Error::UnsupportedTaskType("other".into())),
            (3, Some(5), Error::UnsupportedCategory("planning".into())),
            (3, Some(6), Error::TddNotAllowed("docs".into())),
            (3, Some(7), Error::MissingImplementationDomain),
            (
                3,
                Some(8),
                Error::UnsupportedImplementationDomain("other".into())
            ),
            (3, Some(9), Error::InvalidField(Field::Labels)),
        ]
    );
}

fn diagnostics(manifest: PlanManifest) -> Vec<(usize, Option<usize>, Error)> {
    manifest
        .errors
        .into_iter()
        .map(|error| (error.line, error.entry, error.kind))
        .collect()
}

#[test]
fn manifest_requires_one_entry_per_deliverable() {
    let lines = [
        "## A1 First deliverable",
        "kind: deliverable",
        "## A2 Missing deliverable",
        "kind: deliverable",
        "## V1 Check",
        "kind: verification",
    ];
    let entries = [
        manifest_entry("A1", 20, &["V1"], &[]),
        manifest_entry("V1", 21, &[], &[]),
        manifest_entry("A1", 22, &[], &[]),
    ];
    assert_eq!(
        invariants(&lines, &entries, Some("draft")),
        [
            PlanManifestInvariantError {
                line: 21,
                kind: Invariant::OrphanEntry {
                    title: "Example deliverable".into(),
                    section_id: "V1".into()
                },
            },
            PlanManifestInvariantError {
                line: 22,
                kind: Invariant::DuplicateEntries {
                    section_id: "A1".into(),
                    count: 2
                },
            },
            PlanManifestInvariantError {
                line: 3,
                kind: Invariant::MissingEntry {
                    section_id: "A2".into()
                },
            },
        ]
    );
}

#[test]
fn manifest_reports_invalid_dependency_edges_and_first_cycle() {
    let lines = [
        "## A1 First deliverable",
        "kind: deliverable",
        "## A2 Second deliverable",
        "kind: deliverable",
        "## A3 Third deliverable",
        "kind: deliverable",
    ];
    let entries = [
        manifest_entry("A1", 20, &["A1", "A404", "A2"], &[]),
        manifest_entry("A2", 21, &["A3"], &[]),
        manifest_entry("A3", 22, &["A2"], &[]),
    ];
    assert_eq!(
        invariants(&lines, &entries, Some("draft")),
        [
            PlanManifestInvariantError {
                line: 20,
                kind: Invariant::SelfDependency {
                    section_id: "A1".into()
                },
            },
            PlanManifestInvariantError {
                line: 20,
                kind: Invariant::UnknownDependency {
                    section_id: "A1".into(),
                    dependency: "A404".into()
                },
            },
            PlanManifestInvariantError {
                line: 21,
                kind: Invariant::DependencyCycle {
                    sections: vec!["A2".into(), "A3".into(), "A2".into()]
                },
            },
        ]
    );
}

#[test]
fn manifest_checks_covers_labels_against_accepted_items() {
    let lines = [
        "## A1 Deliverable",
        "kind: deliverable",
        "**Acceptance:**",
        "- A1.2 - file: source.rs",
        "- A1.1 - file: tests.rs",
        "- A1.3 - No artifact reference",
    ];
    let entries = [manifest_entry(
        "A1",
        12,
        &[],
        &[
            "other-label",
            "covers:different:A1:A1.2",
            "covers:unknown:A1:A1.3",
        ],
    )];
    assert_eq!(
        invariants(&lines, &entries, None),
        [
            PlanManifestInvariantError {
                line: 12,
                kind: Invariant::UnexpectedCoverageLabel {
                    title: "Example deliverable".into(),
                    section_id: "A1".into(),
                    label: "covers:different:A1:A1.2".into()
                },
            },
            PlanManifestInvariantError {
                line: 12,
                kind: Invariant::UnexpectedCoverageLabel {
                    title: "Example deliverable".into(),
                    section_id: "A1".into(),
                    label: "covers:unknown:A1:A1.3".into()
                },
            },
            PlanManifestInvariantError {
                line: 12,
                kind: Invariant::MissingCoverageLabel {
                    section_id: "A1".into(),
                    label: "covers:unknown:A1:A1.2".into()
                },
            },
            PlanManifestInvariantError {
                line: 12,
                kind: Invariant::MissingCoverageLabel {
                    section_id: "A1".into(),
                    label: "covers:unknown:A1:A1.1".into()
                },
            },
        ]
    );
}

#[test]
fn manifest_accepts_complete_and_manifestless_drafts() {
    let lines = [
        "## A1 First deliverable",
        "kind: deliverable",
        "**Acceptance:**",
        "- A1.1 - file: source.rs",
        "## A2 Second deliverable",
        "kind: deliverable",
        "**Acceptance:**",
        "- A2.1 - file: tests.rs",
    ];
    let entries = [
        manifest_entry("A1", 12, &[], &["covers:draft:A1:A1.1"]),
        manifest_entry("A2", 12, &["A1"], &["covers:draft:A2:A2.1", "other-label"]),
    ];
    assert!(invariants(&lines, &entries, Some("draft")).is_empty());
    assert!(invariants(&lines, &[], Some("draft")).is_empty());
}

fn manifest_entry(
    section_id: &str,
    source_line: usize,
    deps: &[&str],
    labels: &[&str],
) -> PlanManifestEntry {
    PlanManifestEntry {
        title: "Example deliverable".into(),
        category: "docs".into(),
        task_type: "task".into(),
        depends_on: deps.iter().map(|dep| (*dep).into()).collect(),
        validation_criteria: "Targeted checks pass".into(),
        labels: labels.iter().map(|label| (*label).into()).collect(),
        assigned_agent: None,
        implementation_domain: None,
        tdd: false,
        source_section: section_id.into(),
        source_line,
    }
}

fn invariants(
    lines: &[&str],
    entries: &[PlanManifestEntry],
    plan_id: Option<&str>,
) -> Vec<PlanManifestInvariantError> {
    let outline = collect_section_outline(lines, PlanKind::Implementation);
    let details = collect_section_details(lines, PlanKind::Implementation);
    validate_manifest_invariants(entries, &outline, &details, plan_id)
}
