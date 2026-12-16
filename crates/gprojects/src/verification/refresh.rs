//! Verify the prepared checkout's identity again under the shared metadata guard.

use std::fs::{self, File};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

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
        if marker.get("verification") == Some(&self.verification)
            || (marker.get("verification").is_none()
                && self
                    .verification
                    .as_object()
                    .is_some_and(Metadata::is_empty))
        {
            return Ok(false);
        }
        marker.insert("verification".to_owned(), self.verification.clone());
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

fn project_id(marker: &Metadata) -> Option<Uuid> {
    marker.get("id")?.as_str()?.parse().ok()
}
