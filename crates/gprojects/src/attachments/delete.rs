//! Deletes one attachment that nothing is bound to yet.
//!
//! The row is claimed first, so no other owner binds or deletes it meanwhile. The files are opened
//! before the claim is renewed and removed right after it, and only the opened files are removed.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use gobby_core::files_home::{Admitted, FilesHome, FilesHomeError, RelPath, Unlinked};
use gobby_core::postgres_pool::Pool;
use serde_json::json;
use uuid::Uuid;

use super::repository::{self, Claimed, StoredAttachment};
use super::{addressed, database, hold, is_missing, not_found, serve_pool};
use crate::services::ProjectServices;
use crate::user_document::{Refused, blocking, reply};

/// Answers an admitted delete.
pub async fn serve(
    services: &ProjectServices,
    root: Option<PathBuf>,
    request: Request<Body>,
) -> Response<Body> {
    let target = addressed(request.uri().path()).and_then(|id| Ok((id, serve_pool(services)?)));
    let (id, pool) = match target {
        Ok(target) => target,
        Err(refused) => return refused.into_response(),
    };
    // A client that disconnects drops this future, and the claim must still be settled.
    let deleted = tokio::spawn(delete(pool, root, id, services.attachment_layout()))
        .await
        .unwrap_or_else(|error| Err(Refused::Internal(error.to_string())));
    match deleted {
        Ok(deleted) => reply(StatusCode::OK, &json!({ "ok": deleted })),
        Err(refused) => refused.into_response(),
    }
}

/// Claims the row, removes its files and deletes it. A claim whose files were not all removed is
/// released, and the row stays.
async fn delete(
    pool: Arc<Pool>,
    root: Option<PathBuf>,
    id: Uuid,
    namespace: super::namespace::AttachmentNamespace,
) -> Result<bool, Refused> {
    let token = Uuid::new_v4();
    let claimed = match repository::claim(&pool, id, token)
        .await
        .map_err(database)?
    {
        Claimed::Held(claimed) => claimed,
        Claimed::Refused => {
            return Err(Refused::detail(
                StatusCode::CONFLICT,
                "Only unbound queued attachments can be deleted",
            ));
        }
        Claimed::Missing => return Err(not_found()),
    };
    let removed = remove(&pool, root, &claimed, token, namespace).await;
    if matches!(removed, Ok(true)) {
        return repository::delete_claimed(&pool, &claimed, token)
            .await
            .map_err(database);
    }
    repository::release(&pool, &claimed, token)
        .await
        .map_err(database)?;
    removed
}

/// Removes the attachment's files under a renewed claim. False when one may still exist.
async fn remove(
    pool: &Pool,
    root: Option<PathBuf>,
    claimed: &StoredAttachment,
    token: Uuid,
    namespace: super::namespace::AttachmentNamespace,
) -> Result<bool, Refused> {
    let locators = [claimed.locator(), claimed.temporary_locator()]
        .map(|locator| namespace.storage_path(locator));
    let opened = blocking(move || Ok(OpenFiles::open(root.as_deref(), &locators))).await?;
    let files = match opened {
        Ok(files) => files,
        Err(error) => {
            tracing::warn!(attachment_id = %claimed.id, error_class = error.class(), "attachment was not deleted");
            return match error {
                FilesHomeError::Unsupported => Err(Refused::Detail(
                    StatusCode::NOT_IMPLEMENTED,
                    error.to_string(),
                )),
                _ => Ok(false),
            };
        }
    };
    if !repository::renew(pool, claimed, token)
        .await
        .map_err(database)?
    {
        tracing::warn!(attachment_id = %claimed.id, "attachment lost its deletion claim");
        return Ok(false);
    }
    blocking(move || Ok(files.unlink())).await
}

/// The files to remove. Each stays open until it is removed, so its inode number cannot pass to
/// a file that replaces it.
pub(super) struct OpenFiles {
    home: FilesHome,
    files: Vec<(RelPath, Admitted<File>)>,
}

impl OpenFiles {
    /// Opens every file that exists, or none when one of them is refused.
    pub(super) fn open(root: Option<&Path>, locators: &[String]) -> Result<Self, FilesHomeError> {
        let home = hold(root)?;
        let mut files = Vec::new();
        for locator in locators {
            let path = RelPath::new(locator)?;
            match home.open_read(&path) {
                Ok(file) => files.push((path, file)),
                Err(error) if is_missing(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Self { home, files })
    }

    /// Removes the opened files. False when a name may still hold something.
    pub(super) fn unlink(self) -> bool {
        self.files.iter().all(|(path, file)| {
            let outcome = self.home.unlink_if(path, file.identity());
            let is_gone = matches!(outcome, Ok(Unlinked::Removed | Unlinked::Missing));
            if !is_gone {
                super::warn_unlink_refused(&outcome);
            }
            is_gone
        })
    }
}
