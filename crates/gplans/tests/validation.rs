use std::{collections::BTreeMap, path::Path};

use gobby_plans::{
    document::{
        PlanManifestInvariantError, PlanManifestInvariantErrorKind, PlanSectionDetailErrorKind,
    },
    validation::{PlanStructure, PlanStructureError, validate_implementation_structure},
};

const DELIVERABLE: &str =
    "### A1 Update parser\nkind: deliverable\n**Acceptance:**\n- A1.1 - file: src/parser.rs\n";

#[test]
fn valid_draft_reports_phases_and_deliverable_count() {
    let draft = format!(
        "## P01 Superseded title\nkind: framing\n\
         ## P1: Parse  inputs [CATEGORY: code] (depends: P0)\nkind: framing\n\
         ### P1.1 Notes\nkind: framing\n{DELIVERABLE}\
         ## P2 Verify output\nkind: framing\n"
    );
    let structure = validate(draft.as_bytes()).expect("draft has two phases and one deliverable");
    let PlanStructure {
        plan_id,
        phases,
        deliverable_count,
        details,
        ..
    } = structure;
    assert_eq!(plan_id, "7");
    assert_eq!(
        phases,
        BTreeMap::from([("1", "Parse inputs".into()), ("2", "Verify output".into())])
    );
    assert_eq!(deliverable_count, 1);
    assert_eq!(
        details
            .sections
            .iter()
            .map(|section| section.section_id)
            .collect::<Vec<_>>(),
        ["A1"],
        "accepted deliverable details are returned"
    );
}

#[test]
fn invalid_draft_surfaces_structural_diagnostics() {
    let draft = br"## P1 Setup
kind: framing
### A1 Deliver
kind: deliverable
## M1 Manifest
kind: manifest
```yaml
- title: Example
  category: docs
  task_type: task
  validation_criteria: Verify the contract
  source_section: A2
  tdd: false
```
";
    let errors = validate(draft).expect_err("draft has missing acceptance and an orphan row");
    assert!(
        matches!(
            errors.as_slice(),
            [PlanStructureError::Detail(detail),
             PlanStructureError::ManifestInvariant(PlanManifestInvariantError {
                kind: PlanManifestInvariantErrorKind::OrphanEntry { section_id: orphan, .. }, ..
             }),
             PlanStructureError::ManifestInvariant(PlanManifestInvariantError {
                kind: PlanManifestInvariantErrorKind::MissingEntry { section_id: missing }, ..
             })]
            if detail.kind == PlanSectionDetailErrorKind::MissingAcceptance
                && orphan == "A2" && missing == "A1"
        ),
        "unexpected structural diagnostics: {errors:#?}"
    );

    let malformed = format!(
        "## P1 Setup\nkind: framing\n{DELIVERABLE}## M1 Manifest\nkind: manifest\n```yaml\n[]\n```\n"
    );
    assert!(matches!(
        validate(malformed.as_bytes())
            .expect_err("explicitly empty manifest")
            .as_slice(),
        [PlanStructureError::Manifest(_)]
    ));

    let complete = format!("## P1 Setup\nkind: framing\n{DELIVERABLE}");
    let identity =
        validate_implementation_structure(Path::new("draft.md"), complete.as_bytes(), None)
            .expect_err("draft requires a plan ID");
    assert!(matches!(
        identity.as_slice(),
        [PlanStructureError::MissingPlanId { line: 1 }]
    ));
}

#[test]
fn structure_requires_deliverables_and_canonical_phases() {
    let without_phase = format!("## P1a Non-phase\nkind: framing\n{DELIVERABLE}");
    assert!(matches!(
        validate(without_phase.as_bytes())
            .expect_err("missing phase")
            .as_slice(),
        [PlanStructureError::NoPhases]
    ));
    assert!(matches!(
        validate(b"## P1 Setup\nkind: framing\n")
            .expect_err("missing deliverable")
            .as_slice(),
        [PlanStructureError::NoDeliverables]
    ));
}

#[test]
fn manifestless_draft_reports_first_invalid_test_artifact() {
    for reference in ["tests/suite.rs", "::case", "tests/suite.rs::"] {
        let draft = format!(
            "## P1 Check\nkind: framing\n### A1 Cover cases\nkind: deliverable\n**Acceptance:**\n\
             - A1.1 - file: tests/suite.rs\n- A1.2 - test: {reference}\n- A1.3 - test: other.rs\n"
        );
        let errors = validate(draft.as_bytes()).expect_err("incomplete test reference");
        assert!(
            matches!(
                errors.as_slice(),
                [PlanStructureError::InvalidTestArtifact { line: 7, item_id: "A1.2", reference: actual }]
                if actual == reference
            ),
            "unexpected diagnostics for {reference:?}: {errors:#?}"
        );
    }
}

#[test]
fn manifest_bearing_draft_rejects_empty_quoted_test_symbol() {
    let draft = br#"## P1 Check
kind: framing
### A1 Cover cases
kind: deliverable
**Acceptance:**
- A1.1 - test: `tests/suite.rs::" "`
## M1 Manifest
kind: manifest
```yaml
- title: Cover cases
  category: docs
  task_type: task
  validation_criteria: Verify the contract
  source_section: A1
  tdd: false
  labels: ["covers:7:A1:A1.1"]
```
"#;
    let errors = validate(draft).expect_err("blank quoted test symbol");
    assert!(
        matches!(
            errors.as_slice(),
            [PlanStructureError::InvalidTestArtifact { line: 6, item_id: "A1.1", reference }]
            if reference == r#"tests/suite.rs::" ""#
        ),
        "unexpected diagnostics: {errors:#?}"
    );
}

#[test]
fn qualified_test_and_non_test_artifacts_pass() {
    let draft = br#"## P1 Check
kind: framing
### A1 Cover cases
kind: deliverable
**Acceptance:**
- A1.1 - test: tests/suite.rs::parser::case
- A1.2 - test: `tests/suite.rs :: 'accepts a draft'`
- A1.3 - test: `tests/suite.rs::"reports a failure"`
- A1.4 - file: tests/suite.rs
"#;
    let structure = validate(draft).expect("qualified and non-test references are valid");
    assert_eq!(structure.deliverable_count, 1);
}

fn validate(bytes: &[u8]) -> Result<PlanStructure<'_>, Vec<PlanStructureError<'_>>> {
    validate_implementation_structure(Path::new("task-7.md"), bytes, None)
}
