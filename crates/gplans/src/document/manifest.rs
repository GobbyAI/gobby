use std::collections::{HashMap, HashSet};

use serde::{Deserialize, de::IgnoredAny};

use super::{
    PlanKind, PlanOutline, PlanSectionDetails, PlanSectionKind, collect_section_outline,
    find_yaml_block, is_plan_whitespace,
    yaml_shape::{Scalar, YamlShape},
};
use PlanManifestErrorKind as Error;
use PlanManifestField as Field;
use PlanManifestInvariantErrorKind as Invariant;

#[derive(Debug, PartialEq, Eq)]
pub struct PlanManifestEntry {
    pub title: String,
    pub category: String,
    pub task_type: String,
    pub depends_on: Vec<String>,
    pub validation_criteria: String,
    pub labels: Vec<String>,
    pub assigned_agent: Option<String>,
    pub implementation_domain: Option<String>,
    pub tdd: bool,
    pub source_section: String,
    pub source_line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanManifestField {
    Title,
    Category,
    TaskType,
    DependsOn,
    ValidationCriteria,
    Labels,
    AssignedAgent,
    ImplementationDomain,
    Tdd,
    SourceSection,
}

impl PlanManifestField {
    /// The field's YAML key.
    pub fn name(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Category => "category",
            Self::TaskType => "task_type",
            Self::DependsOn => "depends_on",
            Self::ValidationCriteria => "validation_criteria",
            Self::Labels => "labels",
            Self::AssignedAgent => "assigned_agent",
            Self::ImplementationDomain => "implementation_domain",
            Self::Tdd => "tdd",
            Self::SourceSection => "source_section",
        }
    }
}

/// What is wrong with the manifest. The strings are untrusted plan text.
#[derive(Debug, PartialEq, Eq)]
pub enum PlanManifestErrorKind {
    StrategyManifest,
    MultipleManifests,
    ManifestNotLast,
    MissingYaml,
    InvalidYaml,
    ExpectedNonemptyList,
    EntryNotMapping,
    /// Required text fields that are absent, empty or of another type.
    MissingFields(Vec<PlanManifestField>),
    InvalidField(PlanManifestField),
    UnsupportedTaskType(String),
    UnsupportedCategory(String),
    /// Holds the category, which does not allow TDD.
    TddNotAllowed(String),
    MissingImplementationDomain,
    UnsupportedImplementationDomain(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanManifestError {
    pub line: usize,
    pub entry: Option<usize>,
    pub kind: PlanManifestErrorKind,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PlanManifest {
    pub entries: Vec<PlanManifestEntry>,
    pub errors: Vec<PlanManifestError>,
}

/// How the manifest disagrees with the plan's sections. The strings are untrusted plan text.
#[derive(Debug, PartialEq, Eq)]
pub enum PlanManifestInvariantErrorKind {
    OrphanEntry {
        title: String,
        section_id: String,
    },
    MissingEntry {
        section_id: String,
    },
    DuplicateEntries {
        section_id: String,
        count: usize,
    },
    SelfDependency {
        section_id: String,
    },
    UnknownDependency {
        section_id: String,
        dependency: String,
    },
    DependencyCycle {
        sections: Vec<String>,
    },
    UnexpectedCoverageLabel {
        title: String,
        section_id: String,
        label: String,
    },
    MissingCoverageLabel {
        section_id: String,
        label: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanManifestInvariantError {
    pub line: usize,
    pub kind: PlanManifestInvariantErrorKind,
}

/// Check the cross-entry contract after parsing an outline, details and manifest.
pub fn validate_manifest_invariants(
    entries: &[PlanManifestEntry],
    outline: &PlanOutline<'_>,
    details: &PlanSectionDetails<'_>,
    plan_id: Option<&str>,
) -> Vec<PlanManifestInvariantError> {
    if entries.is_empty() {
        return Vec::new();
    }

    let mut errors = Vec::new();
    let mut deliverables: HashMap<_, Vec<usize>> = outline
        .sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
        .map(|section| (section.section_id, Vec::new()))
        .collect();
    for entry in entries {
        if let Some(lines) = deliverables.get_mut(entry.source_section.as_str()) {
            lines.push(entry.source_line);
        } else {
            errors.push(PlanManifestInvariantError {
                line: entry.source_line,
                kind: Invariant::OrphanEntry {
                    title: entry.title.clone(),
                    section_id: entry.source_section.clone(),
                },
            });
        }
    }

    check_dependencies(entries, &mut errors);

    for section in outline
        .sections
        .iter()
        .filter(|section| section.kind == PlanSectionKind::Deliverable)
    {
        let Some(lines) = deliverables.get(section.section_id) else {
            continue;
        };
        let (line, kind) = match lines.as_slice() {
            [] => (
                section.source_span.0,
                Invariant::MissingEntry {
                    section_id: section.section_id.to_owned(),
                },
            ),
            [_] => continue,
            [_, second, ..] => (
                *second,
                Invariant::DuplicateEntries {
                    section_id: section.section_id.to_owned(),
                    count: lines.len(),
                },
            ),
        };
        errors.push(PlanManifestInvariantError { line, kind });
    }

    let acceptance: HashMap<_, _> = details
        .sections
        .iter()
        .map(|section| (section.section_id, section.acceptance_items.as_slice()))
        .collect();
    let plan_id = plan_id.filter(|id| !id.is_empty()).unwrap_or("unknown");
    for entry in entries {
        let section_id = entry.source_section.as_str();
        if !deliverables.contains_key(section_id) {
            continue;
        }
        let items = acceptance.get(section_id).copied().unwrap_or_default();
        let expected: Vec<_> = items
            .iter()
            .map(|item| format!("covers:{plan_id}:{section_id}:{}", item.item_id))
            .collect();
        check_coverage(entry, expected, &mut errors);
    }
    errors
}

fn check_dependencies(entries: &[PlanManifestEntry], errors: &mut Vec<PlanManifestInvariantError>) {
    // Each section's last row supplies its outgoing edges.
    let graph: HashMap<_, _> = entries
        .iter()
        .map(|entry| (entry.source_section.as_str(), entry.depends_on.as_slice()))
        .collect();
    for entry in entries {
        for dependency in &entry.depends_on {
            let kind = if *dependency == entry.source_section {
                Invariant::SelfDependency {
                    section_id: entry.source_section.clone(),
                }
            } else if !graph.contains_key(dependency.as_str()) {
                Invariant::UnknownDependency {
                    section_id: entry.source_section.clone(),
                    dependency: dependency.clone(),
                }
            } else {
                continue;
            };
            errors.push(PlanManifestInvariantError {
                line: entry.source_line,
                kind,
            });
        }
    }
    if let Some(cycle) = first_dependency_cycle(entries, &graph) {
        errors.push(cycle);
    }
}

fn first_dependency_cycle<'a>(
    entries: &'a [PlanManifestEntry],
    graph: &HashMap<&'a str, &'a [String]>,
) -> Option<PlanManifestInvariantError> {
    let mut completed = HashSet::new();
    let mut positions = HashMap::new();
    let mut stack = Vec::new();

    // Traversal starts at each section's first row, in manifest order.
    for entry in entries {
        let root = entry.source_section.as_str();
        if completed.contains(root) {
            continue;
        }
        positions.insert(root, 0);
        stack.push((root, graph.get(root)?.iter()));
        while let Some((section_id, edges)) = stack.last_mut() {
            let Some(dependency) = edges.next().map(String::as_str) else {
                positions.remove(*section_id);
                completed.insert(*section_id);
                stack.pop();
                continue;
            };
            if dependency == *section_id || completed.contains(dependency) {
                continue;
            }
            let Some(next_edges) = graph.get(dependency) else {
                continue;
            };
            if let Some(&start) = positions.get(dependency) {
                let mut sections = Vec::with_capacity(stack.len() - start + 1);
                sections.extend(stack[start..].iter().map(|(id, _)| (*id).to_owned()));
                sections.push(dependency.to_owned());
                let first = entries
                    .iter()
                    .find(|entry| entry.source_section == dependency)?;
                return Some(PlanManifestInvariantError {
                    line: first.source_line,
                    kind: Invariant::DependencyCycle { sections },
                });
            }
            positions.insert(dependency, stack.len());
            stack.push((dependency, next_edges.iter()));
        }
    }
    None
}

fn check_coverage(
    entry: &PlanManifestEntry,
    expected: Vec<String>,
    errors: &mut Vec<PlanManifestInvariantError>,
) {
    let expected_set: HashSet<_> = expected.iter().map(String::as_str).collect();
    let mut actual = HashSet::new();
    for label in entry
        .labels
        .iter()
        .filter(|label| label.starts_with("covers:"))
    {
        actual.insert(label.as_str());
        if !expected_set.contains(label.as_str()) {
            errors.push(PlanManifestInvariantError {
                line: entry.source_line,
                kind: Invariant::UnexpectedCoverageLabel {
                    title: entry.title.clone(),
                    section_id: entry.source_section.clone(),
                    label: label.clone(),
                },
            });
        }
    }
    for label in expected {
        if !actual.contains(label.as_str()) {
            errors.push(PlanManifestInvariantError {
                line: entry.source_line,
                kind: Invariant::MissingCoverageLabel {
                    section_id: entry.source_section.clone(),
                    label,
                },
            });
        }
    }
}

/// Read an optional contract manifest from an implementation draft.
pub fn collect_draft_manifest(lines: &[&str], plan_kind: PlanKind) -> PlanManifest {
    let outline = collect_section_outline(lines, plan_kind);
    let mut sections = outline
        .sections
        .iter()
        .enumerate()
        .filter(|(_, section)| section.kind == PlanSectionKind::Manifest);
    let mut manifest = PlanManifest::default();
    let Some((index, section)) = sections.next() else {
        return manifest;
    };

    let (start, end) = section.source_span;
    if plan_kind == PlanKind::Strategy {
        manifest.error(start, None, Error::StrategyManifest);
        for (_, extra) in sections {
            manifest.error(extra.source_span.0, None, Error::StrategyManifest);
        }
        return manifest;
    }
    for (_, extra) in sections {
        manifest.error(extra.source_span.0, None, Error::MultipleManifests);
    }
    if !manifest.errors.is_empty() {
        return manifest;
    }
    if index + 1 != outline.sections.len() {
        manifest.error(start, None, Error::ManifestNotLast);
    }
    let Some((fence_index, block)) = find_yaml_block(&lines[start..end]) else {
        manifest.error(start, None, Error::MissingYaml);
        return manifest;
    };
    let source_line = start + fence_index + 1;
    match read_manifest_rows(&block) {
        Ok(rows) => {
            for (index, row) in rows.into_iter().enumerate() {
                match manifest_entry(row, source_line) {
                    Ok(entry) => manifest.entries.push(entry),
                    Err(kind) => manifest.error(source_line, Some(index + 1), kind),
                }
            }
        }
        Err(kind) => manifest.error(source_line, None, kind),
    }
    manifest
}

impl PlanManifest {
    fn error(&mut self, line: usize, entry: Option<usize>, kind: Error) {
        self.errors.push(PlanManifestError { line, entry, kind });
    }
}

type StringList = YamlShape<IgnoredAny, Vec<Scalar>>;
type ManifestRow = YamlShape<RawManifestEntry, IgnoredAny>;

#[derive(Deserialize)]
struct RawManifestEntry {
    title: Option<Scalar>,
    category: Option<Scalar>,
    task_type: Option<Scalar>,
    #[serde(default = "empty_list")]
    depends_on: StringList,
    validation_criteria: Option<Scalar>,
    #[serde(default = "empty_list")]
    labels: StringList,
    assigned_agent: Option<Scalar>,
    implementation_domain: Option<Scalar>,
    tdd: Option<Scalar>,
    source_section: Option<Scalar>,
}

fn empty_list() -> StringList {
    YamlShape::Sequence(Vec::new())
}

fn read_manifest_rows(block: &str) -> Result<Vec<ManifestRow>, Error> {
    // As for deferrals, decode typed fields from the caller's local plan; the pinned
    // decoder limits nesting and alias traversal, and rows stay inert data.
    // A blank block decodes to None.
    let yaml: Option<YamlShape<IgnoredAny, Vec<ManifestRow>>> =
        serde_yaml::from_str(block).map_err(|_| Error::InvalidYaml)?;
    match yaml {
        Some(YamlShape::Sequence(rows)) if !rows.is_empty() => Ok(rows),
        _ => Err(Error::ExpectedNonemptyList),
    }
}

fn manifest_entry(row: ManifestRow, source_line: usize) -> Result<PlanManifestEntry, Error> {
    let YamlShape::Mapping(row) = row else {
        return Err(Error::EntryNotMapping);
    };
    let mut missing = Vec::new();
    let mut required = |value, field| match value {
        Some(YamlShape::Text(text)) if !text.is_empty() => text,
        _ => {
            missing.push(field);
            String::new()
        }
    };
    let title = required(row.title, Field::Title);
    let category = required(row.category, Field::Category);
    let task_type = required(row.task_type, Field::TaskType);
    let validation_criteria = required(row.validation_criteria, Field::ValidationCriteria);
    let source_section = required(row.source_section, Field::SourceSection);
    if !missing.is_empty() {
        return Err(Error::MissingFields(missing));
    }
    let tdd = manifest_tdd(row.tdd)?;
    let task_type = normalize_task_type(&task_type)?;
    if !is_expansion_category(&category) {
        return Err(Error::UnsupportedCategory(category));
    }
    if tdd && !matches!(category.as_str(), "code" | "config") {
        return Err(Error::TddNotAllowed(category));
    }
    let implementation_domain =
        optional_text(row.implementation_domain, Field::ImplementationDomain)?;
    match &implementation_domain {
        Some(domain) if !is_implementation_domain(domain) => {
            return Err(Error::UnsupportedImplementationDomain(domain.clone()));
        }
        None if category == "code" => return Err(Error::MissingImplementationDomain),
        _ => {}
    }
    let assigned_agent = optional_text(row.assigned_agent, Field::AssignedAgent)?;
    let depends_on = text_list(row.depends_on, Field::DependsOn)?;
    let labels = text_list(row.labels, Field::Labels)?;
    Ok(PlanManifestEntry {
        title,
        category,
        task_type,
        depends_on,
        validation_criteria,
        labels,
        assigned_agent,
        implementation_domain,
        tdd,
        source_section,
        source_line,
    })
}

fn manifest_tdd(value: Option<Scalar>) -> Result<bool, Error> {
    let invalid = Error::InvalidField(Field::Tdd);
    match value {
        Some(YamlShape::Boolean(value)) => Ok(value),
        // Accept legacy boolean words from the typed value, including quoted words.
        Some(YamlShape::Text(text)) => match text.as_str() {
            "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => Ok(true),
            "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => Ok(false),
            _ => Err(invalid),
        },
        _ => Err(invalid),
    }
}

fn optional_text(value: Option<Scalar>, field: Field) -> Result<Option<String>, Error> {
    match value {
        Some(YamlShape::Text(text)) if !text.is_empty() => Ok(Some(text)),
        Some(_) => Err(Error::InvalidField(field)),
        None => Ok(None),
    }
}

fn text_list(value: StringList, field: Field) -> Result<Vec<String>, Error> {
    let YamlShape::Sequence(items) = value else {
        return Err(Error::InvalidField(field));
    };
    items
        .into_iter()
        .map(|value| match value {
            YamlShape::Text(text) => Ok(text),
            _ => Err(Error::InvalidField(field)),
        })
        .collect()
}

fn normalize_task_type(value: &str) -> Result<String, Error> {
    let task_type = value.trim_matches(is_plan_whitespace).to_lowercase();
    let alias = match task_type.as_str() {
        "documentation" | "docs" => "chore",
        "fix" | "nit" => "simple_fix",
        "performance" | "test" => "task",
        "research" => "research_spike",
        kind if is_normalized_task_type(kind) => return Ok(task_type),
        _ => return Err(Error::UnsupportedTaskType(value.to_owned())),
    };
    Ok(alias.to_owned())
}

pub(crate) fn is_normalized_task_type(kind: &str) -> bool {
    matches!(
        kind,
        "task"
            | "bug"
            | "feature"
            | "epic"
            | "chore"
            | "refactor"
            | "simple_fix"
            | "research_spike"
            | "architecture_doc"
            | "prd_doc"
    )
}

pub(crate) fn is_expansion_category(category: &str) -> bool {
    matches!(category, "code" | "config" | "docs" | "refactor" | "test")
}

pub(crate) fn is_implementation_domain(domain: &str) -> bool {
    matches!(domain, "backend" | "frontend" | "fullstack")
}
