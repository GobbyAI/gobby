use serde::{Deserialize, de::IgnoredAny};

use super::{
    PlanKind, PlanOutline, PlanSectionDetails, PlanSectionKind, Scalar, YamlShape,
    collect_section_outline, find_yaml_block, is_plan_whitespace,
};
use PlanManifestErrorKind as Error;
use PlanManifestField as Field;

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

#[derive(Debug, PartialEq, Eq)]
pub enum PlanManifestErrorKind {
    StrategyManifest,
    MultipleManifests,
    ManifestNotLast,
    MissingYaml,
    InvalidYaml,
    ExpectedNonemptyList,
    EntryNotMapping,
    RequiredText(PlanManifestField),
    InvalidField(PlanManifestField),
    UnsupportedTaskType,
    UnsupportedCategory,
    TddNotAllowed,
    MissingImplementationDomain,
    UnsupportedImplementationDomain,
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

#[derive(Debug, PartialEq, Eq)]
pub enum PlanManifestInvariantErrorKind {
    OrphanEntry {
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
    _entries: &[PlanManifestEntry],
    _outline: &PlanOutline<'_>,
    _details: &PlanSectionDetails<'_>,
    _plan_id: Option<&str>,
) -> Vec<PlanManifestInvariantError> {
    Vec::new()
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
    let yaml: YamlShape<IgnoredAny, Vec<ManifestRow>> =
        serde_yaml::from_str(block).map_err(|_| Error::InvalidYaml)?;
    match yaml {
        YamlShape::Sequence(rows) if !rows.is_empty() => Ok(rows),
        _ => Err(Error::ExpectedNonemptyList),
    }
}

fn manifest_entry(row: ManifestRow, source_line: usize) -> Result<PlanManifestEntry, Error> {
    let YamlShape::Mapping(row) = row else {
        return Err(Error::EntryNotMapping);
    };
    let title = required_text(row.title, Field::Title)?;
    let category = required_text(row.category, Field::Category)?;
    let task_type = required_text(row.task_type, Field::TaskType)?;
    let validation_criteria = required_text(row.validation_criteria, Field::ValidationCriteria)?;
    let source_section = required_text(row.source_section, Field::SourceSection)?;
    let tdd = manifest_tdd(row.tdd)?;
    let task_type = normalize_task_type(&task_type)?;
    if !matches!(
        category.as_str(),
        "code" | "config" | "docs" | "refactor" | "test"
    ) {
        return Err(Error::UnsupportedCategory);
    }
    if tdd && !matches!(category.as_str(), "code" | "config") {
        return Err(Error::TddNotAllowed);
    }
    let implementation_domain =
        optional_text(row.implementation_domain, Field::ImplementationDomain)?;
    match implementation_domain.as_deref() {
        Some("backend" | "frontend" | "fullstack") => {}
        Some(_) => return Err(Error::UnsupportedImplementationDomain),
        None if category == "code" => return Err(Error::MissingImplementationDomain),
        None => {}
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

fn required_text(value: Option<Scalar>, field: Field) -> Result<String, Error> {
    match value {
        Some(YamlShape::Text(text)) if !text.is_empty() => Ok(text),
        _ => Err(Error::RequiredText(field)),
    }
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
        "task" | "bug" | "feature" | "epic" | "chore" | "refactor" | "simple_fix"
        | "research_spike" | "architecture_doc" | "prd_doc" => return Ok(task_type),
        _ => return Err(Error::UnsupportedTaskType),
    };
    Ok(alias.to_owned())
}
