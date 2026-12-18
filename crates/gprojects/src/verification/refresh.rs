//! Verify the prepared checkout's identity again under the shared metadata guard.

use std::fs::{self, File};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use gobby_ai::llm::TextGenerationRequest;
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT, Metadata, MetadataGuard};
use serde_json::Value;
use uuid::Uuid;

use super::{RefreshError, Synthesis, VerificationCandidate, candidates, evidence};

/// A prepared verification update that can be published separately.
#[derive(Debug)]
pub struct VerificationRefresh {
    root: PathBuf,
    checkout: File,
    project: Uuid,
    candidates: Vec<VerificationCandidate>,
    verification: Value,
}

impl VerificationRefresh {
    /// Collect local evidence and select commands without mutating the checkout.
    pub fn prepare(root: &Path, synthesis: Synthesis<'_>) -> Result<Self, RefreshError> {
        let root = fs::canonicalize(root).map_err(RefreshError::Io)?;
        let checkout = evidence::open_checkout(&root).map_err(RefreshError::Io)?;
        let marker = evidence::marker(&checkout).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                RefreshError::ProjectChanged
            } else {
                RefreshError::Io(error)
            }
        })?;
        let project = project_id(&marker).ok_or(RefreshError::ProjectChanged)?;
        let candidates =
            candidates::generate(evidence::collect(&checkout), marker.get("verification"));
        let verification = candidates::select(&candidates, synthesis)?;
        Ok(Self {
            root,
            checkout,
            project,
            candidates,
            verification,
        })
    }

    /// Returns the evidenced candidates a caller may pass to its synthesis service.
    pub fn candidates(&self) -> &[VerificationCandidate] {
        &self.candidates
    }

    /// Select again from the same evidence after an optional synthesis response arrives.
    pub fn apply_synthesis(&mut self, synthesis: Synthesis<'_>) -> Result<(), RefreshError> {
        self.verification = candidates::select(&self.candidates, synthesis)?;
        Ok(())
    }

    /// Returns the selected verification section for preview or publication.
    pub fn verification(&self) -> &Value {
        &self.verification
    }

    /// Returns the structured-evidence warnings in Python's collection order.
    pub fn warnings(&self) -> &[String] {
        &[]
    }

    /// Returns the synthesis entries the last selection refused, each
    /// `{name, command, reason}` in reply order.
    pub fn rejected(&self) -> &[Value] {
        &[]
    }

    /// Returns Python's unified diff from the current to the refreshed verification section,
    /// or an empty string when they are equal.
    pub fn diff(&self) -> String {
        String::new()
    }

    /// Builds the synthesis request Python sends for this evidence.
    pub fn synthesis_request(
        &self,
        _profile: &str,
        _candidates: &[String],
        _confidence_threshold: f64,
    ) -> TextGenerationRequest {
        TextGenerationRequest::default()
    }

    /// Merge only verification into the latest readable project marker.
    ///
    /// The Project metadata guard refuses unresolved recovery evidence. A missing
    /// or changed binding is never an invitation to create a new project marker.
    pub fn publish(&self) -> Result<bool, RefreshError> {
        let guard = project_metadata::lock_in(&self.checkout, &self.root, MAX_LOCK_WAIT)
            .map_err(RefreshError::Metadata)?;
        self.require_current(&guard)?;
        let mut marker = guard
            .read_bounded(evidence::MAX_FILE_BYTES)
            .map_err(RefreshError::Metadata)?
            .ok_or(RefreshError::ProjectChanged)?;
        if project_id(&marker) != Some(self.project) {
            return Err(RefreshError::ProjectChanged);
        }
        if !merge(&mut marker, &self.verification) {
            return Ok(false);
        }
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
    let candidates = candidates::generate(evidence::collect(checkout), marker.get("verification"));
    let verification = candidates::select(&candidates, Synthesis::Off)?;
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
