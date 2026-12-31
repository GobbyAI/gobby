//! The text of structural plan errors, as Python's `validate_plan_file` writes it.
//!
//! The text quotes untrusted plan content. Each finished string has its non-printable characters
//! escaped, and nothing here logs. Differences from Python: that escape also covers the parts
//! Python prints unquoted, invalid YAML is reported without the parser's message, missing covers
//! labels keep a fixed order, a non-empty list or mapping in a deferral's text field is an error,
//! and the text for a plan without phases names the contract document.

use std::path::Path;

use crate::{
    document::{
        PlanIdentityError, PlanManifestError, PlanManifestErrorKind, PlanManifestField,
        PlanManifestInvariantErrorKind, PlanOutlineError, PlanSectionDetailError,
        PlanSectionDetailErrorKind, PlanSectionKind,
    },
    semantic_lint::{escape_unprintable, py_str_repr as repr},
    validation::PlanStructureError,
};

/// The `errors` list for a plan that failed the structural stage.
pub fn structural_errors(plan_path: &Path, errors: &[PlanStructureError<'_>]) -> Vec<String> {
    let path = python_path(plan_path);
    let mut texts = Vec::new();
    let mut parse_errors = Vec::new();
    for error in errors {
        match describe(error, &path) {
            (Some(line), text) => parse_errors.push(format!("line {line}: {text}")),
            (None, text) => texts.push(text),
        }
    }
    if !parse_errors.is_empty() {
        texts.push(format!(
            "Plan file is not contract-conforming: {path}: {}",
            parse_errors.join("; ")
        ));
    }
    texts
        .iter()
        .map(|text| escape_unprintable(text).into_owned())
        .collect()
}

/// The error's line in the plan, also where the text leaves it out.
pub(crate) fn error_line(error: &PlanStructureError<'_>) -> Option<usize> {
    match error {
        PlanStructureError::MissingPlanId { line }
        | PlanStructureError::InvalidTestArtifact { line, .. } => Some(*line),
        _ => describe(error, "").0,
    }
}

/// The error's text, with its line if it is a parse error.
fn describe(error: &PlanStructureError<'_>, path: &str) -> (Option<usize>, String) {
    use PlanStructureError as Error;

    match error {
        Error::Decode(error) => (Some(error.line), error.message.clone()),
        Error::UnclosedFence { line } => {
            (Some(*line), format!("unclosed fence opened at line {line}"))
        }
        Error::Identity(PlanIdentityError::BlankOverride) => {
            (Some(1), "plan_id_override must not be blank".to_owned())
        }
        Error::Identity(PlanIdentityError::OverrideMismatch {
            line,
            embedded,
            override_id,
        }) => (
            Some(*line),
            format!(
                "embedded Plan ID {} does not match override {}",
                repr(embedded),
                repr(override_id)
            ),
        ),
        Error::Outline(error) => (Some(error.line()), outline_text(error)),
        Error::Detail(error) => (Some(error.line), detail_text(error)),
        Error::Manifest(error) => (Some(error.line), manifest_text(error)),
        Error::ManifestInvariant(error) => (Some(error.line), invariant_text(&error.kind)),
        Error::MissingPlanId { .. } => (
            None,
            "implementation plans must declare a real **Plan ID:**; missing or literal \
             'unknown' Plan IDs would produce covers:unknown:* labels"
                .to_owned(),
        ),
        Error::NoDeliverables => (
            None,
            format!("Plan file has no kind: deliverable sections: {path}"),
        ),
        Error::NoPhases => (
            None,
            "Plan has deliverable sections but no phase sections. Phases must use canonical IDs \
             matching ^P\\d+$ (e.g. `## P1: Setup`). Headings like `## Phase 1: Setup` or \
             `## 1: Setup` are silently dropped by the parser and cannot anchor expansion. See \
             docs/contracts/plan-coverage.md."
                .to_owned(),
        ),
        Error::InvalidTestArtifact {
            item_id, reference, ..
        } => (
            None,
            format!(
                "acceptance item {} test artifact {} must use path::test_symbol",
                repr(item_id),
                repr(reference)
            ),
        ),
    }
}

fn outline_text(error: &PlanOutlineError<'_>) -> String {
    match error {
        PlanOutlineError::NoncanonicalHeading { .. } => {
            "non-canonical heading missing kind: framing".to_owned()
        }
        PlanOutlineError::MissingKind { .. } => "missing kind: front-matter".to_owned(),
        PlanOutlineError::DuplicateSectionId { section_id, .. } => {
            format!("duplicate section ID {}", repr(section_id))
        }
    }
}

fn detail_text(error: &PlanSectionDetailError<'_>) -> String {
    use PlanSectionDetailErrorKind as Kind;

    let section = repr(error.section_id);
    match &error.kind {
        Kind::MissingAcceptance => {
            format!("deliverable section {section} missing **Acceptance:** block")
        }
        Kind::EmptyAcceptance => format!("deliverable section {section} has no acceptance items"),
        Kind::UnexpectedAcceptance { kind } => {
            let kind = match kind {
                PlanSectionKind::Deliverable => "deliverable",
                PlanSectionKind::Framing => "framing",
                PlanSectionKind::Verification => "verification",
                PlanSectionKind::Deferred => "deferred",
                PlanSectionKind::Manifest => "manifest",
            };
            format!(
                "section {section} with kind '{kind}' must not contain an **Acceptance:** block"
            )
        }
        Kind::MalformedAcceptanceItem { item_id } => format!(
            "malformed acceptance item {}; expected separator ' - ' or ' \u{2014} '",
            repr(item_id)
        ),
        Kind::DuplicateAcceptanceId { item_id } => {
            format!("duplicate acceptance item ID {}", repr(item_id))
        }
        Kind::InvalidAcceptanceId { item_id } => format!(
            "acceptance item ID {} does not match the dotted-ID grammar",
            repr(item_id)
        ),
        Kind::ForeignAcceptanceId { item_id } => format!(
            "acceptance item {} does not belong to section {section}",
            repr(item_id)
        ),
        Kind::MissingArtifact { item_id } => {
            format!(
                "acceptance item {} has no artifact reference",
                repr(item_id)
            )
        }
        Kind::MissingDeferral => "deferred section missing YAML deferral object".to_owned(),
        Kind::InvalidDeferralYaml => "invalid deferred YAML".to_owned(),
        Kind::InvalidDeferralMapping => "deferred YAML must be a mapping".to_owned(),
        Kind::InvalidDeferralWrapper => {
            "deferred YAML is missing the required top-level 'deferral:' wrapper".to_owned()
        }
        Kind::MissingDeferralFields { fields } => {
            format!("deferred YAML missing fields: {}", fields.join(", "))
        }
        Kind::InvalidDeferralField { field } => {
            format!("deferred YAML field '{field}' must be a scalar")
        }
        Kind::OriginalAcceptanceItemsNotList => {
            "original_acceptance_items must be a non-empty list".to_owned()
        }
        Kind::OriginalAcceptanceItemNotScalar { index } => {
            format!("original_acceptance_items[{index}] must be a scalar acceptance-item ID")
        }
    }
}

fn manifest_text(error: &PlanManifestError) -> String {
    use PlanManifestErrorKind as Kind;
    use PlanManifestField as Field;

    let problem = match &error.kind {
        Kind::StrategyManifest => "strategy plans must not contain a kind: manifest section".into(),
        Kind::MultipleManifests => "more than one kind: manifest section is not allowed".into(),
        Kind::ManifestNotLast => "manifest section must be last".into(),
        Kind::MissingYaml => "manifest section missing YAML block".into(),
        Kind::InvalidYaml => "invalid manifest YAML".into(),
        Kind::ExpectedNonemptyList => "manifest YAML must be a non-empty list".into(),
        Kind::EntryNotMapping => "must be a mapping".into(),
        Kind::MissingFields(fields) => {
            let names: Vec<_> = fields.iter().map(|field| field.name()).collect();
            format!("missing fields: {}", names.join(", "))
        }
        Kind::InvalidField(field) => {
            let expected = match field {
                Field::Tdd => "a bool",
                Field::DependsOn | Field::Labels => "a list of strings",
                Field::AssignedAgent => "a non-empty string when provided",
                _ => "a string",
            };
            format!("field '{}' must be {expected}", field.name())
        }
        // Python puts the quotes around the task type itself, without repr.
        Kind::UnsupportedTaskType(task_type) => format!(
            "has Invalid task_type '{task_type}'. Expected one of: task, bug, feature, epic, \
             chore, refactor, simple_fix, research_spike, architecture_doc, prd_doc."
        ),
        Kind::UnsupportedCategory(category) => format!(
            "has unsupported category {}; expansion manifests only support development-forward \
             categories: code, config, docs, refactor, test",
            repr(category)
        ),
        Kind::TddNotAllowed(category) => format!(
            "has tdd: true for category {}; TDD is only allowed for: code, config",
            repr(category)
        ),
        Kind::MissingImplementationDomain => {
            "category 'code' requires implementation_domain".into()
        }
        Kind::UnsupportedImplementationDomain(domain) => format!(
            "has unsupported implementation_domain {}; expected one of: backend, frontend, \
             fullstack",
            repr(domain)
        ),
    };
    match error.entry {
        Some(entry) => format!("manifest entry {entry} {problem}"),
        None => problem,
    }
}

fn invariant_text(kind: &PlanManifestInvariantErrorKind) -> String {
    use PlanManifestInvariantErrorKind as Kind;

    match kind {
        Kind::OrphanEntry { title, section_id } => format!(
            "manifest entry {} references unknown deliverable section {} (orphan)",
            repr(title),
            repr(section_id)
        ),
        Kind::MissingEntry { section_id } => format!(
            "deliverable section {} has no manifest entry",
            repr(section_id)
        ),
        Kind::DuplicateEntries { section_id, count } => format!(
            "deliverable section {} has multiple manifest entries ({count})",
            repr(section_id)
        ),
        Kind::SelfDependency { section_id } => format!(
            "manifest entry source_section={} cannot depend on itself",
            repr(section_id)
        ),
        Kind::UnknownDependency {
            section_id,
            dependency,
        } => format!(
            "manifest entry source_section={} depends on {}, which has no manifest entry",
            repr(section_id),
            repr(dependency)
        ),
        Kind::DependencyCycle { sections } => format!(
            "manifest dependency cycle detected: {}",
            sections.join(" -> ")
        ),
        Kind::UnexpectedCoverageLabel {
            title,
            section_id,
            label,
        } => format!(
            "manifest entry {} covers label {} does not match any acceptance item in section {}",
            repr(title),
            repr(label),
            repr(section_id)
        ),
        Kind::MissingCoverageLabel { section_id, label } => format!(
            "manifest entry for section {} missing covers label {}",
            repr(section_id),
            repr(label)
        ),
    }
}

/// The path as Python's `str(Path)` writes it. A byte that is not UTF-8 reads as the escape of
/// the lone surrogate that stands for it in Python.
pub(crate) fn python_path(path: &Path) -> String {
    let mut text = String::new();
    for chunk in path.as_os_str().as_encoded_bytes().utf8_chunks() {
        text.push_str(chunk.valid());
        for byte in chunk.invalid() {
            text.push_str(&format!("\\udc{byte:02x}"));
        }
    }
    // POSIX keeps exactly two leading slashes.
    let root = match text.len() - text.trim_start_matches('/').len() {
        0 => "",
        2 => "//",
        _ => "/",
    };
    let parts: Vec<_> = text
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    let shown = format!("{root}{}", parts.join("/"));
    if shown.is_empty() {
        ".".to_owned()
    } else {
        shown
    }
}
