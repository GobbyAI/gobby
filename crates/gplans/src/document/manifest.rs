use super::PlanKind;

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

/// Read an optional contract manifest from an implementation draft.
pub fn collect_draft_manifest(_lines: &[&str], _plan_kind: PlanKind) -> PlanManifest {
    PlanManifest::default()
}
