use gobby_plans::document::{
    PlanKind, PlanManifest, PlanManifestEntry, PlanManifestErrorKind as Error,
    PlanManifestField as Field, collect_draft_manifest,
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
            (3, Some(2), Error::RequiredText(Field::Title)),
            (3, Some(3), Error::InvalidField(Field::Tdd)),
            (3, Some(4), Error::UnsupportedTaskType),
            (3, Some(5), Error::UnsupportedCategory),
            (3, Some(6), Error::TddNotAllowed),
            (3, Some(7), Error::MissingImplementationDomain),
            (3, Some(8), Error::UnsupportedImplementationDomain),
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
