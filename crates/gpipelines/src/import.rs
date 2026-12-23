//! Dormant importer for definitions from selected local roots.

use std::path::{Path, PathBuf};

use serde_json::Value;
use uuid::Uuid;

#[cfg(any(unix, windows))]
pub(crate) mod read_provider;
mod scan;

#[cfg(windows)]
pub(crate) use scan::scan_held;

/// A definition kind accepted by the landed-file importer.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ImportKind {
    Agent,
    Rule,
    Variable,
    Pipeline,
}

/// Whether this scan can establish which files are absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanState {
    Unavailable,
    Incomplete,
    Complete,
}

/// A validated document envelope. Grouped rules share one file and body.
#[derive(Debug)]
pub struct ImportFile {
    pub path: PathBuf,
    pub kind: ImportKind,
    pub names: Vec<String>,
    pub body: Value,
}

#[derive(Clone, Debug)]
pub struct ImportIssue {
    pub path: PathBuf,
    pub message: String,
}

/// Planned imports from one trusted root. Only complete project scans allow retirement.
#[derive(Debug)]
pub struct ImportPlan {
    project_id: Option<Uuid>,
    state: ScanState,
    files: Vec<ImportFile>,
    issues: Vec<ImportIssue>,
}

impl ImportPlan {
    pub fn project_id(&self) -> Option<Uuid> {
        self.project_id
    }

    pub fn state(&self) -> ScanState {
        self.state
    }

    pub fn files(&self) -> &[ImportFile] {
        &self.files
    }

    pub fn issues(&self) -> &[ImportIssue] {
        &self.issues
    }
}

/// Scan a selected main checkout for a project, or a trusted configuration root for global imports.
pub fn scan_landed(root: &Path, project_id: Option<Uuid>) -> ImportPlan {
    scan::scan(root, project_id)
}

/// Results of applying the pipeline portion of an import plan.
#[derive(Debug, Default)]
pub struct PipelineImportReport {
    pub upserted: usize,
    pub retired: usize,
    pub issues: Vec<ImportIssue>,
}

/// Reconcile the pipeline files in a plan with the pipeline store.
pub async fn apply_pipeline_plan(
    store: &crate::store::PipelineStore,
    plan: &ImportPlan,
) -> Result<PipelineImportReport, gobby_core::domain_error::DomainError> {
    crate::store::landed_import::apply(store, plan).await
}
