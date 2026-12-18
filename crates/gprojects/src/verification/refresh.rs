//! Verify the prepared checkout's identity again under the shared metadata guard.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use gobby_ai::llm::TextGenerationRequest;
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT, Metadata, MetadataGuard, MetadataRefusal};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    RefreshError, Synthesis, VerificationCandidate, candidates, evidence, report, synthesis,
};

const BACKUP: &str = "project.json.bak";

/// A prepared verification update that can be published separately.
#[derive(Debug)]
pub struct VerificationRefresh {
    root: PathBuf,
    checkout: File,
    /// The marker's project, or `None` when the marker was unreadable as an object.
    project: Option<Uuid>,
    candidates: Vec<VerificationCandidate>,
    verification: Value,
    rejected: Vec<Value>,
    /// The marker's verification section as read, normalized.
    before: Map<String, Value>,
    intact: bool,
    warnings: Vec<String>,
    /// Python's `EvidenceBundle.to_prompt_dict` for this checkout.
    evidence: Value,
}

impl VerificationRefresh {
    /// Collect local evidence and select commands without mutating the checkout.
    pub fn prepare(root: &Path, synthesis: Synthesis<'_>) -> Result<Self, RefreshError> {
        Self::prepare_bound(root, None, synthesis)
    }

    /// [`Self::prepare`] for the checkout registered to `project`: a readable marker naming
    /// another project is refused before any evidence is collected. A marker unreadable as an
    /// object names no project and stays the corrupt-marker recovery path.
    pub fn prepare_for(
        root: &Path,
        project: Uuid,
        synthesis: Synthesis<'_>,
    ) -> Result<Self, RefreshError> {
        Self::prepare_bound(root, Some(project), synthesis)
    }

    fn prepare_bound(
        root: &Path,
        expected: Option<Uuid>,
        synthesis: Synthesis<'_>,
    ) -> Result<Self, RefreshError> {
        let root = fs::canonicalize(root).map_err(RefreshError::Io)?;
        let checkout = evidence::open_checkout(&root).map_err(RefreshError::Io)?;
        let bytes = evidence::marker_bytes(&checkout).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                RefreshError::MarkerMissing
            } else {
                RefreshError::Io(error)
            }
        })?;
        let marker = evidence::parse_marker(&bytes);
        let project = marker.as_ref().ok().and_then(project_id);
        if marker.is_ok() && project.is_none() {
            return Err(RefreshError::ProjectChanged);
        }
        if expected.is_some() && project.is_some() && project != expected {
            return Err(RefreshError::ProjectChanged);
        }
        let evidence = evidence::collect(&checkout, marker.as_ref().map_err(String::clone));
        let candidates = candidates::generate(&evidence);
        let selection = candidates::select(&candidates, synthesis)?;
        let root_name = root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(Self {
            project,
            verification: selection.verification,
            rejected: selection.rejected,
            before: report::normalize(&evidence.existing),
            intact: evidence.intact,
            evidence: evidence.prompt(&root_name),
            warnings: evidence.warnings,
            candidates,
            checkout,
            root,
        })
    }

    /// The canonical checkout root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the evidenced candidates a caller may pass to its synthesis service.
    pub fn candidates(&self) -> &[VerificationCandidate] {
        &self.candidates
    }

    /// Select again from the same evidence after an optional synthesis response arrives.
    pub fn apply_synthesis(&mut self, synthesis: Synthesis<'_>) -> Result<(), RefreshError> {
        let selection = candidates::select(&self.candidates, synthesis)?;
        self.verification = selection.verification;
        self.rejected = selection.rejected;
        Ok(())
    }

    /// Returns the selected verification section for preview or publication.
    pub fn verification(&self) -> &Value {
        &self.verification
    }

    /// Returns the structured-evidence warnings in Python's collection order.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns the synthesis entries the last selection refused, each
    /// `{name, command, reason}` in reply order.
    pub fn rejected(&self) -> &[Value] {
        &self.rejected
    }

    /// The marker's verification section as read, normalized as Python reports it.
    pub fn before(&self) -> &Map<String, Value> {
        &self.before
    }

    /// The selected verification section, normalized as Python reports it.
    pub fn after(&self) -> Map<String, Value> {
        self.verification
            .as_object()
            .map(report::normalize)
            .unwrap_or_default()
    }

    /// Python's `changed`: the sections differ, or the marker could not be read as an object.
    pub fn changed(&self) -> bool {
        self.before != self.after() || !self.intact
    }

    /// Returns Python's unified diff from the current to the refreshed verification section,
    /// or an empty string when they are equal.
    pub fn diff(&self) -> String {
        report::verification_diff(&self.before, &self.after())
    }

    /// Builds the synthesis request Python sends for this evidence.
    pub fn synthesis_request(
        &self,
        profile: &str,
        candidates: &[String],
        confidence_threshold: f64,
    ) -> TextGenerationRequest {
        synthesis::request(
            &self.root,
            &self.evidence,
            &self.candidates,
            profile,
            candidates,
            confidence_threshold,
        )
    }

    /// Merge only verification into the latest readable project marker.
    ///
    /// The Project metadata guard refuses unresolved recovery evidence. A missing
    /// or changed binding is never an invitation to create a new project marker. A marker
    /// that was prepared unreadable as an object and still is one is backed up to
    /// `project.json.bak` and replaced by the verification section alone, as Python does.
    pub fn publish(&self) -> Result<bool, RefreshError> {
        let guard = project_metadata::lock_in(&self.checkout, &self.root, MAX_LOCK_WAIT)
            .map_err(RefreshError::Metadata)?;
        self.require_current(&guard)?;
        let marker = match guard.read_bounded(evidence::MAX_FILE_BYTES) {
            Ok(Some(mut marker)) => {
                if self.project.is_none() || project_id(&marker) != self.project {
                    return Err(RefreshError::ProjectChanged);
                }
                if !merge(&mut marker, &self.verification) {
                    return Ok(false);
                }
                marker
            }
            Ok(None) => return Err(RefreshError::ProjectChanged),
            Err(MetadataRefusal::Malformed | MetadataRefusal::NotObject)
                if self.project.is_none() =>
            {
                // Read and back up through the guard-held directory, never a reopened path.
                let bytes = guard
                    .read_raw_bounded(evidence::MAX_FILE_BYTES)
                    .map_err(RefreshError::Metadata)?
                    .ok_or(RefreshError::ProjectChanged)?;
                guard
                    .replace_private_file(BACKUP, &bytes)
                    .map_err(RefreshError::Io)?;
                Metadata::from_iter([("verification".to_owned(), self.verification.clone())])
            }
            Err(refusal) => return Err(RefreshError::Metadata(refusal)),
        };
        self.require_current(&guard)?;
        guard
            .replace_preserving_mode(&marker, evidence::MAX_FILE_BYTES)
            .map_err(RefreshError::Io)?;
        Ok(true)
    }

    fn require_current(&self, guard: &MetadataGuard) -> Result<(), RefreshError> {
        let current = evidence::open_checkout(&self.root).map_err(RefreshError::Io)?;
        let held = self.checkout.metadata().map_err(RefreshError::Io)?;
        let current = current.metadata().map_err(RefreshError::Io)?;
        if held.dev() != current.dev()
            || held.ino() != current.ino()
            || !guard
                .is_current_in(&self.checkout)
                .map_err(RefreshError::Metadata)?
        {
            return Err(RefreshError::ProjectChanged);
        }
        Ok(())
    }
}

/// Merge commands selected without synthesis into a marker read under a guard the
/// caller already holds on `checkout`. Returns whether the marker changed; the
/// caller rechecks its binding before writing.
pub(crate) fn merge_held(checkout: &File, marker: &mut Metadata) -> Result<bool, RefreshError> {
    let evidence = evidence::collect(checkout, Ok(&*marker));
    let candidates = candidates::generate(&evidence);
    let verification = candidates::select(&candidates, Synthesis::Off)?.verification;
    Ok(merge(marker, &verification))
}

fn merge(marker: &mut Metadata, verification: &Value) -> bool {
    let unchanged = match marker.get("verification") {
        Some(current) => current == verification,
        None => verification.as_object().is_some_and(Metadata::is_empty),
    };
    if !unchanged {
        marker.insert("verification".to_owned(), verification.clone());
    }
    !unchanged
}

fn project_id(marker: &Metadata) -> Option<Uuid> {
    marker.get("id")?.as_str()?.parse().ok()
}
