//! Recovery entry point for an admitted local project checkout.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::project_metadata::{
    self, MAX_LOCK_WAIT, MetadataRefusal, RecoveryGuard, RecoverySidecar, recovery_marker_digest,
};
use serde_json::Value;
use uuid::Uuid;

use super::initialize::{checkout_is_current, open_checkout};
use super::metadata_lock::{LockedMetadata, unavailable};
use crate::user_document::Refused;

/// The checkout cannot provide a coherent project configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryRequired;

impl From<TransactionError> for RecoveryRequired {
    fn from(_: TransactionError) -> Self {
        Self
    }
}

impl From<RecoveryRequired> for Refused {
    fn from(_: RecoveryRequired) -> Self {
        Self::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Project update recovery required",
        )
    }
}

impl From<TransactionError> for Refused {
    fn from(_: TransactionError) -> Self {
        RecoveryRequired.into()
    }
}

/// Resolve any interrupted project metadata update before using this checkout.
pub async fn recover_checkout(
    pool: &Arc<Pool>,
    project: Uuid,
    machine: Uuid,
    root: &Path,
) -> Result<(), RecoveryRequired> {
    let pool = Arc::clone(pool);
    let root = root.to_owned();
    tokio::spawn(async move {
        lock_checkout(&pool, project, machine, root, false)
            .await
            .map(drop)
            .map_err(|_| RecoveryRequired)
    })
    .await
    .map_err(|_| RecoveryRequired)?
}

// Authorize creation under the pinned binding. Release it before waiting for flock so a holder
// can still acquire the database locks needed to finish its update and release the sidecar.
pub(super) async fn lock_checkout(
    pool: &Pool,
    project: Uuid,
    machine: Uuid,
    root: PathBuf,
    create: bool,
) -> Result<Option<LockedMetadata>, Refused> {
    let prepared = pool
        .transaction(None, async |tx| {
            set_lock_budget(tx).await?;
            pin_checkout(tx, project, machine, &root).await?;
            tokio::task::spawn_blocking(move || prepare(root, create))
                .await
                .map_err(|_| RecoveryRequired)?
        })
        .await?;
    let Some((root, directory, sidecar)) = prepared else {
        return Ok(None);
    };
    let (directory, mut guard) = tokio::task::spawn_blocking(move || {
        let guard = sidecar
            .lock(&directory, MAX_LOCK_WAIT)
            .map_err(|error| match error {
                MetadataRefusal::LockDeadline => unavailable(),
                _ => RecoveryRequired.into(),
            })?;
        Ok::<_, Refused>((directory, guard))
    })
    .await
    .map_err(|_| RecoveryRequired)??;
    if guard.record().is_some() {
        let held = directory.try_clone().map_err(|_| RecoveryRequired)?;
        guard = resolve(pool, project, machine, root.clone(), held, guard).await?;
    }

    tokio::task::spawn_blocking(move || {
        let guard = guard.into_metadata().map_err(|_| RecoveryRequired)?;
        LockedMetadata::new(root, directory, guard).map(Some)
    })
    .await
    .map_err(|_| RecoveryRequired)?
}

fn prepare(
    root: PathBuf,
    create: bool,
) -> Result<Option<(PathBuf, File, RecoverySidecar)>, Refused> {
    let directory = match open_checkout(&root) {
        Ok(directory) => directory,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
            return Ok(None);
        }
        Err(_) => return Err(unavailable()),
    };
    if !checkout_is_current(&root, &directory).map_err(|_| RecoveryRequired)? {
        return Err(RecoveryRequired.into());
    }
    let sidecar = project_metadata::prepare_recovery_in(&directory, &root, create)
        .map_err(|_| RecoveryRequired)?;
    Ok(sidecar.map(|sidecar| (root, directory, sidecar)))
}

pub(super) async fn set_lock_budget(tx: &Transaction<'_>) -> Result<(), RecoveryRequired> {
    let timeout = format!("{}ms", MAX_LOCK_WAIT.as_millis());
    tx.query_one("SELECT set_config('lock_timeout', $1, true)", &[&timeout])
        .await?;
    Ok(())
}

pub(super) async fn pin_checkout(
    tx: &Transaction<'_>,
    project: Uuid,
    machine: Uuid,
    root: &Path,
) -> Result<(), RecoveryRequired> {
    let root = root
        .to_str()
        .filter(|_| root.is_absolute())
        .ok_or(RecoveryRequired)?;
    tx.query_one(
        "SELECT 1 FROM public.project_checkouts
         WHERE project_id = $1 AND machine_id = $2 AND root_path = $3 FOR SHARE",
        &[&project, &machine, &root],
    )
    .await?;
    Ok(())
}

async fn resolve(
    pool: &Pool,
    project: Uuid,
    machine: Uuid,
    root: PathBuf,
    directory: File,
    mut guard: RecoveryGuard,
) -> Result<RecoveryGuard, RecoveryRequired> {
    pool.transaction(None, async |tx| {
        set_lock_budget(tx).await?;
        tx.query_one(
            "SELECT 1 FROM public.projects WHERE id = $1 FOR UPDATE",
            &[&project],
        )
        .await?;
        pin_checkout(tx, project, machine, &root).await?;
        let record = Record::read(guard.record().ok_or(RecoveryRequired)?, project)?;
        let witness = tx
            .query_opt(
                "SELECT project_id, candidate_sha256 FROM public.project_file_mutations
             WHERE operation_id = $1",
                &[&record.operation],
            )
            .await?;
        if let Some(witness) = &witness {
            let witnessed_project: Uuid = witness.try_get(0).map_err(TransactionError::from)?;
            let witnessed_digest: &[u8] = witness.try_get(1).map_err(TransactionError::from)?;
            if witnessed_project != project || witnessed_digest != record.digest {
                return Err(RecoveryRequired);
            }
        }
        let committed = witness.is_some();
        let operation = record.operation;
        let digest = record.digest;
        guard = tokio::task::spawn_blocking(move || {
            if !checkout_is_current(&root, &directory).map_err(|_| RecoveryRequired)?
                || !guard
                    .is_current_in(&directory)
                    .map_err(|_| RecoveryRequired)?
            {
                return Err(RecoveryRequired);
            }
            guard
                .finish(
                    record.predecessor.as_deref().map(str::as_bytes),
                    record.candidate.as_bytes(),
                    committed,
                )
                .map_err(|_| RecoveryRequired)?;
            Ok(guard)
        })
        .await
        .map_err(|_| RecoveryRequired)??;
        if committed {
            tx.execute(
                "DELETE FROM public.project_file_mutations
                 WHERE operation_id = $1 AND project_id = $2 AND candidate_sha256 = $3",
                &[&operation, &project, &&digest[..]],
            )
            .await?;
        }
        Ok(guard)
    })
    .await
}

struct Record {
    operation: Uuid,
    predecessor: Option<String>,
    candidate: String,
    digest: [u8; 32],
}

impl Record {
    fn read(bytes: &[u8], project: Uuid) -> Result<Self, RecoveryRequired> {
        let value: Value = serde_json::from_slice(bytes).map_err(|_| RecoveryRequired)?;
        let id = |field| {
            Uuid::parse_str(
                value
                    .get(field)
                    .and_then(Value::as_str)
                    .ok_or(RecoveryRequired)?,
            )
            .map_err(|_| RecoveryRequired)
        };
        if id("project_id")? != project {
            return Err(RecoveryRequired);
        }
        let operation = id("operation_id")?;
        let predecessor = match value.get("predecessor").ok_or(RecoveryRequired)? {
            Value::Null => None,
            revision => Some(Self::revision(revision, project)?.0),
        };
        let (candidate, digest) =
            Self::revision(value.get("candidate").ok_or(RecoveryRequired)?, project)?;
        Ok(Self {
            operation,
            predecessor,
            candidate,
            digest,
        })
    }

    fn revision(value: &Value, project: Uuid) -> Result<(String, [u8; 32]), RecoveryRequired> {
        let bytes = value
            .get("bytes")
            .and_then(Value::as_str)
            .ok_or(RecoveryRequired)?;
        let hash = value
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or(RecoveryRequired)?;
        let digest =
            recovery_marker_digest(bytes.as_bytes(), project).map_err(|_| RecoveryRequired)?;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        if hash.len() != 2 * digest.len()
            || !hash
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .zip(digest)
                .all(|(hex, byte)| {
                    *hex == [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 0xf)]]
                })
        {
            return Err(RecoveryRequired);
        }
        Ok((bytes.to_owned(), digest))
    }
}
