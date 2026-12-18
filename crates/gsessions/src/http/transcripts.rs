//! The native transcript routes, ported from Python's `routes/sessions/messages.py`
//! `transcript/status`, `transcript` and `restore-transcript`.
//!
//! Each route reads the literal session row and proves this machine owns it before any
//! stat, open or write. A session another machine owns, or any session while this
//! machine's identity is unknown, gets 500 from status and 403 from the raw download and
//! restore. Error replies carry no path or database text.
//!
//! The raw download also takes `source=archive`, which Python's route lacks: it serves only
//! the gunzipped archive, marked as such, for `gobby sessions restore --path`.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response, StatusCode};
use axum::routing::{get, post};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::family::ConfigEpoch;
use serde_json::json;

use super::mutations::{PREFIX, unavailable};
use super::{admit, detail, internal_error, json_response, transcript_bodies};
use crate::family::SessionsHost;
use crate::refs::python_uuid;
use crate::transcript_service::{Owned, TranscriptHost, rich_status};
use crate::transcript_store::{literal_row, reset_processing};
use crate::transcripts::raw_read::{TranscriptReferenceError, open_regular};

const FOREIGN: &str = "Session belongs to another machine";

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new()
        .route(
            "/api/sessions/{session_id}/transcript/status",
            get(status::<S>),
        )
        .route("/api/sessions/{session_id}/transcript", get(raw::<S>))
        .route(
            "/api/sessions/{session_id}/restore-transcript",
            post(restore::<S>),
        )
}

pub(super) fn claims(parts: &Parts) -> bool {
    let Some((_, action)) = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let routed = match action {
        "transcript/status" | "transcript" => parts.method == Method::GET,
        "restore-transcript" => parts.method == Method::POST,
        _ => false,
    };
    // Python serves a confined browser through its own route list.
    routed
        && !matches!(
            admission::of(parts),
            Admission::Admitted(Caller::BrowserConfined(_))
        )
}

type Refused = Box<Response<Body>>;

/// The admitted caller's transcript host and configuration.
fn transcript_host<S: SessionsHost>(
    host: &S,
    parts: &Parts,
) -> Result<(Arc<TranscriptHost>, ConfigEpoch), Refused> {
    admit(admission::of(parts)).map_err(Refusal::into_response)?;
    let services = host.session_services().ok_or_else(unavailable)?;
    let transcripts = services.transcripts().ok_or_else(unavailable)?;
    Ok((transcripts, services.config_epoch()))
}

/// The literal row this machine owns: 500 for a reference that is no UUID or a failed
/// read, 404 for no row, 403 for another machine's session.
async fn owned_row(
    host: &TranscriptHost,
    config: &ConfigEpoch,
    reference: &str,
) -> Result<Owned, Refused> {
    let id = python_uuid(reference).ok_or_else(internal_error)?;
    let row = literal_row(host.pool(), id)
        .await
        .map_err(|_| internal_error())?
        .ok_or_else(|| detail(StatusCode::NOT_FOUND, "Session not found"))?;
    host.owned(row, Some(config))
        .map_err(|_| Box::new(detail(StatusCode::FORBIDDEN, FOREIGN)))
}

async fn status<S: SessionsHost>(
    State(host): State<S>,
    Path(reference): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    let (transcripts, config) = match transcript_host(&host, &parts) {
        Ok(found) => found,
        Err(refused) => return *refused,
    };
    match rich_status(&transcripts, Some(&config), &reference).await {
        Ok(body) => json_response(StatusCode::OK, &body),
        Err(_) => internal_error(),
    }
}

async fn raw<S: SessionsHost>(
    State(host): State<S>,
    Path(reference): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    raw_answer(&host, &reference, &parts)
        .await
        .unwrap_or_else(|refused| *refused)
}

/// Which file the raw download serves.
enum Source {
    Live(std::fs::File, std::fs::Metadata),
    Archive(std::fs::File),
    Neither,
}

/// Marks an answer to `source=archive`, so a route that ignores the selector cannot pass a
/// live file off as the archive.
const ARCHIVE_SOURCE: &str = "x-gobby-transcript-source";

async fn raw_answer<S: SessionsHost>(
    host: &S,
    reference: &str,
    parts: &Parts,
) -> Result<Response<Body>, Refused> {
    let (transcripts, config) = transcript_host(host, parts)?;
    let archive_only = archive_only(parts)?;
    let owned = owned_row(&transcripts, &config, reference).await?;
    let source = transcripts
        .blocking(move || find_source(&owned, archive_only))
        .await
        .and_then(|found| found)
        .map_err(|_| internal_error())?;
    let disposition = HeaderValue::try_from(format!("attachment; filename=\"{reference}.jsonl\""))
        .map_err(|_| internal_error())?;
    let permits = Arc::clone(transcripts.permits());
    Ok(match source {
        Source::Live(file, metadata) => {
            transcript_bodies::live(file, &metadata, &parts.headers, disposition, permits)
        }
        Source::Archive(file) => {
            let mut response = transcript_bodies::archive(file, disposition, permits);
            if archive_only {
                response
                    .headers_mut()
                    .insert(ARCHIVE_SOURCE, HeaderValue::from_static("archive"));
            }
            response
        }
        Source::Neither if archive_only => {
            detail(StatusCode::NOT_FOUND, "No transcript archive found")
        }
        Source::Neither => detail(StatusCode::NOT_FOUND, "No transcript found"),
    })
}

/// Whether the query selects the archive alone: no `source` serves either file, and any
/// value but `archive` is refused.
fn archive_only(parts: &Parts) -> Result<bool, Refused> {
    let pairs = admission::query_pairs(parts.uri.query().unwrap_or_default());
    match pairs.iter().find(|(name, _)| name == "source") {
        None => Ok(false),
        Some((_, value)) if value == "archive" => Ok(true),
        Some(_) => Err(Box::new(detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid transcript source",
        ))),
    }
}

/// Python's `os.path.isfile` on the live path, then on the archive: a missing or
/// non-regular file falls through, and any other failure is an error. A live path outside
/// the transcript folders falls through too. `archive_only` skips the live path.
fn find_source(owned: &Owned, archive_only: bool) -> std::io::Result<Source> {
    let live = owned
        .row
        .transcript_path
        .as_deref()
        .filter(|path| !path.is_empty() && !archive_only);
    if let Some(path) = live
        && let Some(file) = regular(
            owned
                .confine(std::path::Path::new(path))
                .and_then(|live| live.open()),
        )?
    {
        let metadata = file.metadata()?;
        return Ok(Source::Live(file, metadata));
    }
    if let Some(archive) = owned.archive_file()
        && let Some(file) = regular(open_regular(&archive))?
    {
        return Ok(Source::Archive(file));
    }
    Ok(Source::Neither)
}

fn regular(
    opened: Result<std::fs::File, TranscriptReferenceError>,
) -> std::io::Result<Option<std::fs::File>> {
    match opened {
        Ok(file) => Ok(Some(file)),
        Err(TranscriptReferenceError::Missing) => Ok(None),
        Err(TranscriptReferenceError::Unreadable(error))
            if error.kind() == std::io::ErrorKind::InvalidInput =>
        {
            Ok(None)
        }
        Err(TranscriptReferenceError::Unreadable(error)) => Err(error),
        Err(
            TranscriptReferenceError::NoTranscript
            | TranscriptReferenceError::OutsideRoots
            | TranscriptReferenceError::ForeignMachine,
        ) => Ok(None),
    }
}

async fn restore<S: SessionsHost>(
    State(host): State<S>,
    Path(reference): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    restore_answer(&host, &reference, &parts)
        .await
        .unwrap_or_else(|refused| *refused)
}

async fn restore_answer<S: SessionsHost>(
    host: &S,
    reference: &str,
    parts: &Parts,
) -> Result<Response<Body>, Refused> {
    let (transcripts, config) = transcript_host(host, parts)?;
    let owned = owned_row(&transcripts, &config, reference).await?;
    let (id, machine_id) = (owned.row.id, owned.row.machine_id);
    let destination = owned
        .row
        .transcript_path
        .clone()
        .filter(|path| !path.is_empty() && !owned.row.external_id.is_empty())
        .ok_or_else(|| {
            detail(
                StatusCode::NOT_FOUND,
                "Session missing external_id/transcript_path",
            )
        })?;
    let outcome = owned
        .restore_recorded(&transcripts, PathBuf::from(&destination))
        .await
        .map_err(|_| {
            detail(
                StatusCode::NOT_FOUND,
                "No transcript archive found or original still exists",
            )
        })?;
    match reset_processing(transcripts.pool(), id, machine_id).await {
        Ok(true) => Ok(json_response(
            StatusCode::OK,
            &json!({
                "status": "restored",
                "session_id": reference,
                "path": destination,
                "size": outcome.bytes,
            }),
        )),
        Ok(false) | Err(_) => {
            tracing::error!(
                target: "gobby.sessions",
                session_id = %id,
                "restored transcript, but its processing state was not reset"
            );
            Err(Box::new(internal_error()))
        }
    }
}
