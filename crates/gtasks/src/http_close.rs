//! The native `POST /api/tasks/{id}/close` (`tasks_lifecycle_routes.py:189-228`).
//!
//! The route is dormant. As in Python, the session the body names selects the policy and the
//! attribution without proof, and no task protection or claim gate applies. One condition holds
//! before it serves a caller: the front door establishes operator authority without the body,
//! also when the body names no session. An agent's own credential must not reach this route.
//! The check here cannot stand in for that: of the admitted callers it refuses a confined
//! browser, an agent renewal and a runtime grant, and lets `ApiKey`, `BreakGlass`, `Browser`,
//! `Agent`, `Internal` and `DaemonOwned` through. The front door owes one test row for each
//! caller class it refuses.
//!
//! Native answers Python does not give: 503 when the policy gives no decision, with nothing
//! written; 400 when the task changes under the close, where Python waits for the row lock; and
//! 400 for a commit on a checkout-free project, which Python looks up in its own directory.

use std::path::Path as FsPath;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use chrono::DateTime;
use gobby_core::admission::{Admission, Caller, Refusal, of, py_strip};
use gobby_core::daemon_git::DaemonGit;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::route_family::ProxiedCheck;
use gobby_core::session_ref::{SessionRefError, resolve_reference};
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    Failure, Handles, Reads, admitted_task, answer, body, confined, connect, internal, lifecycle,
    request_project,
};
use crate::close::envelope::archive_closed_plans;
use crate::close::plain::{ClosingCommit, close_plain};
use crate::close::{CloseRefusal, CloseRequest};
use crate::commits::normalize_commit_sha;
use crate::git::{RootError, require_root};
use crate::write::{WriteError, task_json};

const MAX_REASON_CHARS: usize = 120;

/// Observe Python's single successful plain close after it answered. A concurrent update
/// between that answer and this read can register a mismatch.
/// Repeated closes preserve the first close's reason, session and commit. A repeat can
/// register a mismatch against the new request even though its original close is intact.
pub(crate) async fn check_proxied_close(
    pool: Reads,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    let admitted = matches!(
        of(parts),
        Admission::Admitted(caller) if !matches!(caller, Caller::BrowserConfined(_))
    );
    if parts.method != Method::POST || status != StatusCode::OK || !admitted {
        return ProxiedCheck::Skipped;
    }
    let Some(reference) = parts
        .uri
        .path()
        .strip_prefix("/api/tasks/")
        .and_then(|path| path.strip_suffix("/close"))
        .filter(|reference| !reference.is_empty() && !reference.contains('/'))
    else {
        return ProxiedCheck::Skipped;
    };
    let Ok(input) = decode(&parts.headers, request) else {
        return ProxiedCheck::Mismatch("/request".into());
    };
    if input.commit_sha.is_some() || input.session_id.is_some() {
        return ProxiedCheck::Skipped;
    }

    let Ok(answer) = serde_json::from_slice(response) else {
        return ProxiedCheck::Mismatch("/response".into());
    };
    let Ok(reference) = percent_decode_str(reference).decode_utf8() else {
        return ProxiedCheck::Mismatch("/task".into());
    };
    let check = async {
        let client = connect(&pool).await.map_err(|_| "read_unavailable")?;
        let task = admitted_task(&client, parts, &reference, StatusCode::BAD_REQUEST)
            .await
            .map_err(|failure| match failure {
                Failure::Internal | Failure::Unavailable => "read_unavailable",
                _ => "/task",
            })?;
        let project = request_project(&client, &parts.headers)
            .await
            .map_err(|_| "read_unavailable")?;
        if let Some(project) = project {
            let actual = task["project_id"]
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok());
            if actual.is_none() || actual != Uuid::parse_str(&project).ok() {
                return Err("/project_id");
            }
        }
        compare_plain_close(&task, &answer, &input.reason)
    }
    .await;
    match check {
        Ok(()) => ProxiedCheck::Verified,
        Err(detail) => ProxiedCheck::Mismatch(detail.into()),
    }
}

fn compare_plain_close(task: &Value, answer: &Value, reason: &str) -> Result<(), &'static str> {
    if task["state"]["is_closed"].as_bool() != Some(true) {
        return Err("/state/is_closed");
    }
    if task["closed_reason"].as_str() != Some(reason) {
        return Err("/closed_reason");
    }
    if task["state"]["is_claimed"].as_bool() != Some(false) {
        return Err("/state/is_claimed");
    }
    let empty = Some(&Value::Null);
    for field in [
        "/claimed_by_session_id",
        "/state/owner_session_id",
        "/closed_in_session_id",
        "/closed_commit_sha",
    ] {
        if task.pointer(field) != empty || answer.pointer(field) != empty {
            return Err(field);
        }
    }
    for field in [
        "/id",
        "/project_id",
        "/state/name",
        "/state/is_closed",
        "/state/is_claimed",
        "/closed_reason",
        "/state/closed_reason",
        "/state/closed_in_session_id",
        "/state/closed_commit_sha",
    ] {
        let actual = task.pointer(field);
        if actual.is_none() || answer.pointer(field) != actual {
            return Err(field);
        }
    }
    let stamp = |value: &Value, field| {
        value
            .pointer(field)?
            .as_str()
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
    };
    for field in ["/closed_at", "/state/closed_at", "/updated_at"] {
        let actual = stamp(task, field);
        if actual.is_none() || stamp(answer, field) != actual {
            return Err(field);
        }
    }
    Ok(())
}

pub(super) async fn close(
    State(handles): State<Handles>,
    Path(reference): Path<String>,
    parts: Parts,
    bytes: Bytes,
) -> Response<Body> {
    answer(close_inner(&handles, &reference, &parts, &bytes).await)
}

async fn close_inner(
    handles: &Handles,
    reference: &str,
    parts: &Parts,
    bytes: &[u8],
) -> Result<Value, Failure> {
    // The route has no browser scope; the front door refuses a confined cookie first.
    if confined(parts)?.is_some() {
        return Err(Failure::Refused(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("route_not_permitted"),
        )));
    }
    let input = decode(&parts.headers, bytes)?;
    // Each client goes back to the pool before the next step takes its own.
    let (task_id, session_id, root) = {
        let client = connect(&handles.pool).await?;
        let task = admitted_task(&client, parts, reference, StatusCode::BAD_REQUEST).await?;
        let project = task["project_id"].as_str().unwrap_or_default();
        let session_id = match &input.session_id {
            None => None,
            Some(session) => Some(
                resolve_reference(&client, session, Some(project))
                    .await
                    .map_err(|error| match error {
                        SessionRefError::Query(_) => internal("session lookup failed"),
                        other => bad_request(other.to_string()),
                    })?,
            ),
        };
        let root = match &input.commit_sha {
            None => None,
            Some(given) => Some(checkout(handles, &client, project, given).await?),
        };
        (super::id(&task).to_owned(), session_id, root)
    };
    let pool = handles.pool.as_ref().ok_or(Failure::Unavailable)?;
    let evaluator = handles.closure.as_deref().ok_or(Failure::Unavailable)?;
    // The SHA is checked first, for a closed task too.
    let short = match (&input.commit_sha, &root) {
        (Some(given), Some((root, _))) => {
            normalize_commit_sha(&DaemonGit::new(), FsPath::new(root), given)
                .await
                .map_err(|_| unresolved(given))?
        }
        _ => String::new(),
    };
    let commit =
        input
            .commit_sha
            .as_deref()
            .zip(root.as_ref())
            .map(|(given, (root, machine_id))| ClosingCommit {
                given,
                short: &short,
                root: FsPath::new(root),
                machine_id,
            });
    let request = CloseRequest {
        task_id: task_id.clone(),
        session_id,
        reason: input.reason,
        facts: Map::new(),
        prospective_commits: None,
        expected_closure_revision: None,
    };
    let committed = close_plain(pool, request, commit, evaluator)
        .await
        .map_err(|error| refusal(&error, input.commit_sha.as_deref()))?;
    // As in Python, the plan of the task the request names stays as it is.
    if let Some((closed, stamp)) = committed
        && !closed.closed_ancestors.is_empty()
    {
        match handles.home.as_deref().map(read_machine_id_from_home) {
            Some(Ok(machine)) => {
                archive_closed_plans(Arc::clone(pool), closed.closed_ancestors, stamp, machine)
                    .await;
            }
            _ => tracing::warn!(
                target: "gobby.tasks",
                task = %task_id,
                "no machine id; the plans of closed ancestors were not archived"
            ),
        }
    }
    // The close has committed, so a failed read is a 500; 503 means nothing was written.
    let task = pool
        .transaction(None, async |tx| task_json(tx, &task_id).await)
        .await
        .map_err(|_: WriteError| internal("the closed task could not be read"))?;
    Ok(lifecycle::announced(handles, "task_closed", task).await)
}

fn bad_request(message: String) -> Failure {
    Failure::value_error(StatusCode::BAD_REQUEST, message)
}

fn unresolved(given: &str) -> Failure {
    bad_request(format!("Invalid or unresolved commit SHA: {given}"))
}

/// The root of `project`'s checkout on this machine (`_resolve_project`).
async fn checkout(
    handles: &Handles,
    client: &tokio_postgres::Client,
    project: &str,
    given: &str,
) -> Result<(String, String), Failure> {
    let home = handles.home.as_deref().ok_or(Failure::Unavailable)?;
    let machine = read_machine_id_from_home(home).map_err(internal)?;
    match require_root(client, project, &machine).await {
        Ok(Ok(root)) => Ok((root, machine)),
        Ok(Err(RootError::Sentinel(_))) => Err(unresolved(given)),
        Ok(Err(missing @ RootError::NotFound)) => Err(Failure::Detail(
            StatusCode::CONFLICT,
            json!({
                "error": "CheckoutNotFoundError",
                "message": missing.message(project, &machine),
            }),
        )),
        Err(_) => Err(internal("checkout lookup failed")),
    }
}

/// Python's `ValueError`s answer 400 with their text. A storage failure's text can name the
/// hub's endpoint, so the log line does not quote it.
fn refusal(error: &CloseRefusal, given: Option<&str>) -> Failure {
    match error {
        CloseRefusal::Unevaluated => Failure::Unavailable,
        CloseRefusal::Transaction(_) | CloseRefusal::ProtectionPolicyUnavailable(_) => {
            internal("task close storage failed")
        }
        // `CrossProjectTaskForbidden`'s text.
        CloseRefusal::CrossProject => bad_request("task_not_found".to_owned()),
        CloseRefusal::InvalidCommit => unresolved(given.unwrap_or_default()),
        other => bad_request(other.to_string()),
    }
}

/// `TaskCloseRequest`.
struct CloseBody {
    reason: String,
    commit_sha: Option<String>,
    session_id: Option<String>,
}

fn decode(headers: &HeaderMap, bytes: &[u8]) -> Result<CloseBody, Failure> {
    let fields = body::optional(headers, bytes)?.unwrap_or_default();
    let mut errors = Vec::new();
    let mut refuse = |kind: &str, name: &str, message: &str, input: &Value, ctx: Option<Value>| {
        let mut error =
            json!({"type": kind, "loc": ["body", name], "msg": message, "input": input});
        if let Some(ctx) = ctx {
            error["ctx"] = ctx;
        }
        errors.push(error);
    };
    let mut text = |name: &str, nullable: bool, strip: bool, least: usize, most: usize| {
        let input = fields.get(name)?;
        let text = match input {
            Value::String(text) if strip => py_strip(text),
            Value::String(text) => text.as_str(),
            Value::Null if nullable => return None,
            _ => {
                refuse(
                    "string_type",
                    name,
                    "Input should be a valid string",
                    input,
                    None,
                );
                return None;
            }
        };
        let length = text.chars().count();
        if length < least {
            refuse(
                "string_too_short",
                name,
                "String should have at least 1 character",
                input,
                Some(json!({"min_length": least})),
            );
        } else if length > most {
            refuse(
                "string_too_long",
                name,
                &format!("String should have at most {most} characters"),
                input,
                Some(json!({"max_length": most})),
            );
        }
        Some(text.to_owned())
    };
    let reason = text("reason", false, false, 1, MAX_REASON_CHARS);
    let commit_sha = text("commit_sha", true, true, 1, usize::MAX);
    let session_id = text("session_id", true, false, 0, usize::MAX);
    if !errors.is_empty() {
        return Err(body::invalid(errors));
    }
    Ok(CloseBody {
        reason: reason.unwrap_or_else(|| "done".to_owned()),
        commit_sha,
        session_id,
    })
}
