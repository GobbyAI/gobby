use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::project_metadata::{self, MetadataRefusal};
use gobby_ingress::project_checkouts::checkouts_for_machine;
use gobby_runtime::classifier::ValidationDetectionConfig;
use gobby_sessions::model::SessionRow;
use gobby_sessions::ports::ProjectScope;
use gobby_sessions::transcripts::raw_read::TranscriptRoots;
use gobby_tasks::git::registered_overlay;
use gobby_workflows::engine::StopSessionRow;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::evidence::{TranscriptEvidenceReads, TranscriptScope};
use gobby_workflows::seams::NodeCheckoutBackend;
use uuid::Uuid;

use super::{HookFactReads, found_work_timestamp};
use crate::hook_rule_queries::bind_hook_transcript_evidence;

pub(super) struct StopEvidence {
    settings: ValidationDetectionConfig,
    transcript_roots: Vec<PathBuf>,
    archive_dir: PathBuf,
}

impl<B: NodeCheckoutBackend + Send + 'static> HookFactReads<B> {
    /// Supply the daemon's validation settings and trusted transcript roots for this delivery.
    pub fn with_stop_evidence(
        mut self,
        settings: ValidationDetectionConfig,
        roots: TranscriptRoots<'_>,
    ) -> Self {
        self.stop_evidence = Some(Arc::new(StopEvidence {
            settings,
            transcript_roots: roots.transcript_roots.to_vec(),
            archive_dir: roots.archive_dir.to_path_buf(),
        }));
        self
    }

    async fn stop_evidence_session(&self, selector: &str) -> Read<SessionRow> {
        let machine = match self.scope {
            EpochScope::Local => self.local_machine,
            EpochScope::Remote(machine) => Some(machine),
        };
        if selector.parse::<Uuid>() != Ok(self.session)
            || machine.is_none()
            || Instant::now() >= self.deadline
        {
            return Read::Unavailable;
        }
        match tokio::time::timeout_at(self.deadline.into(), self.found_work_session(self.session))
            .await
        {
            Ok(Ok(Some(row)))
                if row.project_id == self.project && Some(row.machine_id) == machine =>
            {
                Read::Available(row)
            }
            Ok(Ok(None)) => Read::Missing,
            _ => Read::Unavailable,
        }
    }

    pub(super) async fn read_stop_session(&self, selector: &str) -> Read<StopSessionRow> {
        match self.stop_evidence_session(selector).await {
            Read::Available(row) => match found_work_timestamp(row.created_at) {
                Ok(created_at) => Read::Available(StopSessionRow {
                    project_id: Some(row.project_id.to_string()),
                    created_at,
                }),
                Err(_) => Read::Unavailable,
            },
            Read::Missing => Read::Missing,
            Read::Unavailable => Read::Unavailable,
        }
    }

    pub(super) fn read_validation_settings(&self) -> Read<ValidationDetectionConfig> {
        self.stop_evidence
            .as_ref()
            .map_or(Read::Unavailable, |evidence| {
                Read::Available(evidence.settings.clone())
            })
    }

    /// Settings that certainly cannot be used read as missing, so Stop goes on with the
    /// defaults as Python does. An unanswered or untrusted read stays unavailable.
    pub(super) async fn read_project_metadata(
        &self,
        project_path: &str,
    ) -> Read<project_metadata::Metadata> {
        let (EpochScope::Local, Some(machine)) = (self.scope, self.local_machine) else {
            return Read::Unavailable;
        };
        let root = Path::new(project_path);
        let deadline = self.deadline;
        if Instant::now() >= deadline {
            return Read::Unavailable;
        }
        let registered = tokio::time::timeout_at(
            deadline.into(),
            self.is_registered_root(machine, project_path),
        );
        match registered.await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => return use_defaults("the folder is not registered"),
            _ => return Read::Unavailable,
        }
        let project = self.project;
        let root = root.to_owned();
        let work =
            tokio::task::spawn_blocking(move || read_registered_metadata(&root, project, deadline));
        match tokio::time::timeout_at(deadline.into(), work).await {
            Ok(Ok(Ok(read))) => read,
            Ok(Ok(Err(reason))) => use_defaults(&reason),
            _ => Read::Unavailable,
        }
    }

    /// Whether `path` is exactly a registered checkout, worktree or clone of this project on
    /// `machine`; `None` when the hub did not answer.
    async fn is_registered_root(&self, machine: Uuid, path: &str) -> Option<bool> {
        let checkouts = checkouts_for_machine(&self.pool, machine).await.ok()?;
        if checkouts
            .iter()
            .any(|row| row.root_path == path && row.project_id.parse::<Uuid>() == Ok(self.project))
        {
            return Some(true);
        }
        let client = self.pool.get().await.ok()?;
        let (machine, project) = (machine.to_string(), self.project.to_string());
        let overlay = registered_overlay(&client, &machine, &project, path)
            .await
            .ok()?;
        Some(overlay.as_deref() == Some(path))
    }

    pub(super) async fn read_stop_transcript(
        &self,
        selector: &str,
    ) -> Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)> {
        let (EpochScope::Local, Some(machine), Some(evidence)) =
            (self.scope, self.local_machine, &self.stop_evidence)
        else {
            return Read::Unavailable;
        };
        let Read::Available(row) = self.stop_evidence_session(selector).await else {
            return Read::Unavailable;
        };
        let evidence = Arc::clone(evidence);
        let deadline = self.deadline;
        let project = self.project;
        let work = tokio::task::spawn_blocking(move || {
            if Instant::now() >= deadline {
                return None;
            }
            bind_hook_transcript_evidence(
                ProjectScope::Confined(project),
                &row,
                machine,
                &TranscriptRoots {
                    transcript_roots: &evidence.transcript_roots,
                    archive_dir: &evidence.archive_dir,
                },
            )
            .ok()
        });
        match tokio::time::timeout_at(deadline.into(), work).await {
            Ok(Ok(Some((scope, reader)))) => Read::Available((scope, Box::new(reader))),
            _ => Read::Unavailable,
        }
    }
}

fn use_defaults(reason: &str) -> Read<project_metadata::Metadata> {
    tracing::warn!(
        reason,
        "Project settings not used; Stop uses the validation defaults"
    );
    Read::Missing
}

/// The settings under `root`, or why they certainly cannot be used.
fn read_registered_metadata(
    root: &Path,
    project: Uuid,
    deadline: Instant,
) -> Result<Read<project_metadata::Metadata>, String> {
    if Instant::now() >= deadline {
        return Ok(Read::Unavailable);
    }
    let canonical = root
        .canonicalize()
        .map_err(|error| format!("the folder cannot be opened: {:?}", error.kind()))?;
    if !registered_root_matches_canonical(root, &canonical) || !canonical.is_dir() {
        return Err("the registered path is not the real folder".into());
    }
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Ok(Read::Unavailable);
    };
    match project_metadata::read(&canonical, remaining) {
        Ok(Some(metadata))
            if metadata
                .get("id")
                .and_then(|id| id.as_str())
                .and_then(|id| id.parse().ok())
                == Some(project) =>
        {
            Ok(Read::Available(metadata))
        }
        Ok(Some(_)) => Err("project.json names another project".into()),
        Ok(None) => Ok(Read::Missing),
        // These say nothing about the settings in force, so Stop waits for a trusted read.
        Err(
            MetadataRefusal::LockDeadline
            | MetadataRefusal::LockInvalid
            | MetadataRefusal::PendingRecovery
            | MetadataRefusal::RecoveryInvalid,
        ) => Ok(Read::Unavailable),
        Err(refusal) => Err(format!("project.json was refused: {refusal:?}")),
    }
}

#[cfg(not(windows))]
fn registered_root_matches_canonical(root: &Path, canonical: &Path) -> bool {
    root.as_os_str() == canonical.as_os_str()
}

#[cfg(windows)]
fn registered_root_matches_canonical(root: &Path, canonical: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    let root: Vec<_> = root.as_os_str().encode_wide().collect();
    let canonical: Vec<_> = canonical.as_os_str().encode_wide().collect();
    registered_windows_root_matches(&root, &canonical)
}

#[cfg(any(windows, test))]
fn registered_windows_root_matches(root: &[u16], canonical: &[u16]) -> bool {
    root == canonical
        || gobby_core::windows_path::ordinary_windows_path_spelling(canonical)
            .is_some_and(|ordinary| root == ordinary)
}

#[cfg(test)]
#[path = "stop_evidence_tests.rs"]
mod tests;
