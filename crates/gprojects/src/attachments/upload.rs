//! Stores one uploaded file.
//!
//! The row is inserted unpublished before the bytes are stored and is published after them. A
//! failure in between leaves no published row without its bytes.

use std::fs::File;
use std::io::{self, Read, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, Response, StatusCode};
use gobby_core::admission::scoped_get;
use gobby_core::files_home::{
    Cancel, Durability, FilesHome, FilesHomeError, Identity, Published, RelPath, Unlinked,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::route_family::ProxiedCheck;
use serde_json::Value;
use uuid::Uuid;

use super::repository::{self, NewAttachment};
use super::{DEFAULT_NAME, database, form, is_text, matches_declared, max_file_bytes};
use super::{mime_type, safe_name, serve_pool, sniffed_type};
use crate::services::ProjectServices;
use crate::user_document::{Refused, blocking, owned_root, reply};

/// How much of a file its type is read from.
const SAMPLE_BYTES: u64 = 512;
const CHUNK: usize = 64 * 1024;

pub(crate) async fn check_proxied(
    services: &ProjectServices,
    parts: &Parts,
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    use ProxiedCheck::{Mismatch, Skipped, Verified};

    if !status.is_success() {
        return Skipped;
    }
    let (Ok(pool), Ok(root), Some(machine_id)) = (
        serve_pool(services),
        owned_root(services.home()).await,
        services
            .hub_machine_id()
            .and_then(|id| Uuid::parse_str(id).ok()),
    ) else {
        return Skipped;
    };
    let Ok(answer) = serde_json::from_slice::<Value>(response) else {
        return Mismatch("attachment upload response body".into());
    };
    let Some(id) = answer["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
    else {
        return Mismatch("/id".into());
    };
    let Ok(proof) = scoped_get(parts, || async {
        repository::published_upload(&pool, id, machine_id)
            .await
            .map(|row| {
                row.map(|row| {
                    let project = row.project_id.to_string();
                    (row, Some(project))
                })
            })
    })
    .await
    else {
        return Skipped;
    };
    let proof = proof.into_inner();
    let Ok(Value::Object(record)) = serde_json::from_str(&proof.record) else {
        return Skipped;
    };
    if status != StatusCode::OK {
        return Mismatch("attachment upload response status".into());
    }
    for (field, value) in &record {
        let observed = answer.get(field);
        // A normal upload returns the insertion snapshot. Publication advances updated_at.
        let insertion_time =
            field == "updated_at" && same_utc_timestamp(observed, record.get("created_at"));
        let matches = observed == Some(value)
            || insertion_time
            || (matches!(field.as_str(), "created_at" | "updated_at" | "bound_at")
                && same_utc_timestamp(observed, Some(value)));
        if !matches {
            return Mismatch(format!("/{field}"));
        }
    }
    let Some(size) = record.get("size_bytes").and_then(Value::as_u64) else {
        return Mismatch("/size_bytes".into());
    };
    if size > max_file_bytes(&services.config_epoch()) {
        return Mismatch("attachment exceeds configured limit".into());
    }
    if proof.locator
        != services
            .attachment_layout()
            .storage_path(proof.legacy_locator)
    {
        return Mismatch("attachment storage locator".into());
    }
    blocking(move || {
        let Ok(files) = super::hold(root.as_deref()) else {
            return Ok(Skipped);
        };
        let Ok(path) = RelPath::new(&proof.locator) else {
            return Ok(Mismatch("attachment storage locator".into()));
        };
        match files.open_read(&path) {
            Ok(file) if file.len() == size => Ok(Verified),
            Ok(_) => Ok(Mismatch("stored attachment size".into())),
            Err(error)
                if super::is_missing(&error) || matches!(error, FilesHomeError::NotRegular) =>
            {
                Ok(Mismatch("stored attachment unavailable".into()))
            }
            Err(_) => Ok(Skipped),
        }
    })
    .await
    .unwrap_or(Skipped)
}

fn same_utc_timestamp(observed: Option<&Value>, expected: Option<&Value>) -> bool {
    fn utc_value(value: &Value) -> Option<&str> {
        let time = value.as_str()?;
        time.strip_suffix('Z')
            .or_else(|| time.strip_suffix("+00:00"))
    }

    observed
        .and_then(utc_value)
        .zip(expected.and_then(utc_value))
        .is_some_and(|(observed, expected)| observed == expected)
}

/// Answers an admitted upload.
pub async fn serve(
    services: &ProjectServices,
    root: Option<PathBuf>,
    request: Request<Body>,
) -> Response<Body> {
    let canonical_url = request.uri().path() == super::HUB_PATH;
    match store(services, root, request).await {
        Ok(mut record) => {
            if canonical_url {
                let Some(id) = record
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                else {
                    return storage_unavailable().into_response();
                };
                let url =
                    super::namespace::AttachmentNamespace::Canonical.canonical_content_path(id);
                record["content_url"] = serde_json::json!(url);
            }
            reply(StatusCode::OK, &record)
        }
        Err(refused) => refused.into_response(),
    }
}

fn storage_unavailable() -> Refused {
    Refused::detail(
        StatusCode::INSUFFICIENT_STORAGE,
        "Attachment storage unavailable",
    )
}

fn parsed(record: &str) -> Result<Value, Refused> {
    serde_json::from_str(record).map_err(|error| Refused::Internal(error.to_string()))
}

async fn store(
    services: &ProjectServices,
    root: Option<PathBuf>,
    request: Request<Body>,
) -> Result<Value, Refused> {
    let pool = serve_pool(services)?;
    let (parts, body) = request.into_parts();
    let form = form::read(&parts.headers, body).await?;
    let file = form
        .file
        .ok_or_else(|| Refused::detail(StatusCode::BAD_REQUEST, "file is required"))?;
    // One revision decides the whole upload.
    let limit = max_file_bytes(&services.config_epoch());
    let project_id = project(
        &pool,
        form.project_id.as_deref(),
        services.working_project(),
    )
    .await?;

    let mut filename = file.filename.replace('\0', "");
    if filename.is_empty() {
        DEFAULT_NAME.clone_into(&mut filename);
    }
    let mime = mime_type(file.content_type.as_deref(), &filename);
    let filename = safe_name(&filename);
    let (size, mut spool) = (file.size, file.spool);
    let (declared, name) = (mime.clone(), filename.clone());
    let (files, spool) = blocking(move || {
        let files = hold(root.as_deref())?;
        reserve(size.min(limit))?;
        if size > limit {
            return Err(Refused::Detail(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("Attachment exceeds configured {limit} byte limit"),
            ));
        }
        check_content(&mut spool, &declared, &name)?;
        Ok((files, spool))
    })
    .await?;

    let machine_id = services
        .hub_machine_id()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| Refused::Internal("the hub's machine id is unknown".into()))?;
    let new = NewAttachment {
        id: Uuid::new_v4(),
        machine_id,
        project_id,
        draft_id: form.draft_id,
        filename,
        mime_type: mime,
        size_bytes: i32::try_from(size)
            .map_err(|_| Refused::Internal("the attachment's size fits no row".into()))?,
        claim_token: Uuid::new_v4(),
        namespace: services.attachment_layout(),
    };
    // A client that disconnects drops this future, and the publication must still finish.
    tokio::spawn(publish(pool, files, spool, new))
        .await
        .unwrap_or_else(|error| Err(Refused::Internal(error.to_string())))
}

/// The requested project, which must be live. With none requested, the daemon's own project when
/// it is live, else the personal one.
async fn project(
    pool: &Pool,
    requested: Option<&str>,
    working: Option<Uuid>,
) -> Result<Uuid, Refused> {
    if let Some(requested) = requested.filter(|requested| !requested.is_empty()) {
        if let Ok(id) = Uuid::parse_str(requested)
            && repository::is_live_project(pool, id)
                .await
                .map_err(database)?
        {
            return Ok(id);
        }
        return Err(Refused::detail(
            StatusCode::BAD_REQUEST,
            "Unknown project_id",
        ));
    }
    if let Some(id) = working
        && repository::is_live_project(pool, id)
            .await
            .map_err(database)?
    {
        return Ok(id);
    }
    Uuid::parse_str(PERSONAL_PROJECT_ID).map_err(|error| Refused::Internal(error.to_string()))
}

fn hold(root: Option<&Path>) -> Result<FilesHome, Refused> {
    let Some(root) = root else {
        tracing::warn!("attachment upload refused: files_home is not configured");
        return Err(storage_unavailable());
    };
    FilesHome::hold(root).map_err(|error| {
        tracing::warn!(error_class = error.class(), "attachment upload refused");
        match error {
            FilesHomeError::Unsupported => {
                Refused::Detail(StatusCode::NOT_IMPLEMENTED, error.to_string())
            }
            _ => storage_unavailable(),
        }
    })
}

/// Refuses when the staging filesystem has fewer than `bytes` free.
fn reserve(bytes: u64) -> Result<(), Refused> {
    let free = free_bytes(&tempfile::env::temp_dir()).map_err(|error| {
        tracing::warn!(error_kind = ?error.kind(), "attachment staging space is unknown");
        storage_unavailable()
    })?;
    if free < bytes {
        return Err(Refused::detail(
            StatusCode::INSUFFICIENT_STORAGE,
            "Insufficient disk space for attachment",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn free_bytes(directory: &Path) -> io::Result<u64> {
    let status = rustix::fs::statvfs(directory)?;
    Ok(status.f_bavail.saturating_mul(status.f_frsize))
}

/// Not reached: `FilesHome::hold` refuses on this platform first.
#[cfg(not(unix))]
fn free_bytes(_directory: &Path) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Holds the spooled file to its declared type.
fn check_content(spool: &mut File, declared: &str, filename: &str) -> Result<(), Refused> {
    let failed = |error: io::Error| Refused::Internal(format!("attachment spool failed: {error}"));
    let mut sample = Vec::new();
    spool
        .by_ref()
        .take(SAMPLE_BYTES)
        .read_to_end(&mut sample)
        .map_err(failed)?;
    let sniffed = sniffed_type(&sample);
    if sniffed == Some("text/plain") || is_text(declared) {
        spool.rewind().map_err(failed)?;
        if !is_utf8(spool).map_err(failed)? {
            return Err(Refused::Detail(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("Uploaded file '{filename}' is not valid UTF-8 text"),
            ));
        }
    }
    match sniffed {
        Some(sniffed) if !matches_declared(declared, sniffed) => Err(Refused::Detail(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("Uploaded file content appears to be {sniffed}, not {declared}"),
        )),
        _ => Ok(()),
    }
}

fn is_utf8(source: &mut impl Read) -> io::Result<bool> {
    let mut buffer = vec![0; CHUNK];
    // The bytes of a character the last read cut.
    let mut held = 0;
    loop {
        let read = match source.read(&mut buffer[held..]) {
            Ok(0) => return Ok(held == 0),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let end = held + read;
        held = match std::str::from_utf8(&buffer[..end]) {
            Ok(_) => 0,
            Err(error) if error.error_len().is_some() => return Ok(false),
            Err(error) => {
                buffer.copy_within(error.valid_up_to()..end, 0);
                end - error.valid_up_to()
            }
        };
    }
}

/// Inserts the row, stores the bytes and publishes the row.
async fn publish(
    pool: Arc<Pool>,
    files: FilesHome,
    mut spool: File,
    new: NewAttachment,
) -> Result<Value, Refused> {
    let path = |path: String| {
        RelPath::new(&path).map_err(|error| Refused::Internal(format!("{path}: {error}")))
    };
    let (directory, locator) = (path(new.directory())?, path(new.locator())?);
    let files = Arc::new(files);
    let record = repository::insert(&pool, &new).await.map_err(database)?;

    let size = u64::from(new.size_bytes.unsigned_abs());
    let (writer, target) = (Arc::clone(&files), locator.clone());
    let written = blocking(move || {
        Ok(spool
            .rewind()
            .map_err(FilesHomeError::from)
            .and_then(|()| writer.ensure_dir(&directory))
            .and_then(|()| writer.write_stream(&target, spool, size, &Cancel::new())))
    })
    .await?;
    let stored = match written {
        Ok(Published {
            identity,
            durability: Durability::Complete,
        }) => Stored {
            files,
            locator,
            identity,
        },
        Ok(Published {
            identity,
            durability: Durability::Uncertain,
        }) => {
            let stored = Stored {
                files,
                locator,
                identity,
            };
            if stored.remove().await? {
                repository::delete(&pool, &new).await.map_err(database)?;
            }
            return Err(storage_unavailable());
        }
        Err(error) => {
            tracing::warn!(attachment_id = %new.id, error_class = error.class(), "attachment was not stored");
            // These two follow the rename, so the bytes may exist and the row stays.
            if !matches!(
                error,
                FilesHomeError::Replaced | FilesHomeError::Moved { .. }
            ) {
                repository::delete(&pool, &new).await.map_err(database)?;
            }
            return Err(storage_unavailable());
        }
    };

    match repository::mark_published(&pool, &new).await {
        Ok(true) => return parsed(&record),
        Ok(false) => tracing::warn!(attachment_id = %new.id, "attachment lost its upload claim"),
        Err(_) => tracing::warn!(attachment_id = %new.id, "attachment database publication failed"),
    }
    // The bytes are removed only once the row is known to be unpublished. The row stays for
    // whoever claimed it.
    if let Some(record) = repository::published_record(&pool, new.id)
        .await
        .map_err(database)?
    {
        return parsed(&record);
    }
    stored.remove().await?;
    Err(storage_unavailable())
}

/// The file an upload stored.
struct Stored {
    files: Arc<FilesHome>,
    locator: RelPath,
    identity: Identity,
}

impl Stored {
    /// Removes the file and no other. False when the name may still hold something.
    async fn remove(self) -> Result<bool, Refused> {
        blocking(move || {
            let outcome = self.files.unlink_if(&self.locator, self.identity);
            if matches!(outcome, Ok(Unlinked::Removed | Unlinked::Missing)) {
                return Ok(true);
            }
            super::warn_unlink_refused(&outcome);
            Ok(false)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns one byte for each read.
    struct Dribble<'a>(&'a [u8]);

    impl Read for Dribble<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let length = self.0.len().min(1);
            self.0.read(&mut buffer[..length])
        }
    }

    #[test]
    fn utf8_is_checked_across_reads() {
        let long = "\u{1f600}".repeat(CHUNK / 2);
        for (bytes, valid) in [
            (&b""[..], true),
            ("a\u{e9}\u{1f600}".as_bytes(), true),
            (long.as_bytes(), true),
            (&long.as_bytes()[1..], false),
            (b"a\xff", false),
            (b"a\xc3", false),
            (b"\xc3a", false),
        ] {
            assert_eq!(is_utf8(&mut &*bytes).unwrap(), valid);
            assert_eq!(is_utf8(&mut Dribble(bytes)).unwrap(), valid);
        }
    }

    #[test]
    fn content_that_contradicts_its_type_is_refused() {
        let check = |content: &[u8], declared: &str| {
            let mut spool = tempfile::tempfile().unwrap();
            io::Write::write_all(&mut spool, content).unwrap();
            spool.rewind().unwrap();
            check_content(&mut spool, declared, "a.txt")
        };
        let refused =
            |detail: &str| Err(Refused::detail(StatusCode::UNSUPPORTED_MEDIA_TYPE, detail));
        assert_eq!(check(b"", "text/plain"), Ok(()));
        assert_eq!(check(b"{}", "application/json"), Ok(()));
        assert_eq!(check(b"\x00\xff", "image/png"), Ok(()));
        assert_eq!(
            check(b"\x00\xff", "text/plain"),
            refused("Uploaded file 'a.txt' is not valid UTF-8 text")
        );
        assert_eq!(
            check(b"plain", "image/png"),
            refused("Uploaded file content appears to be text/plain, not image/png")
        );
    }
}
