//! Checks Python's answer to a claimed prompt write against the override it left (D3).
//! Every check reads only. A reason is a pointer, never a value. A failed read is
//! skipped rather than reported as a mismatch.

use axum::body::to_bytes;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use gobby_core::route_family::ProxiedCheck;
use serde_json::Value;

use super::{
    Accepted, DETAIL_PREFIX, Failure, Record, RecordSource, accept, override_record, prompt_name,
    prompt_variables,
};
use crate::RuntimeState;

/// Whether the request is a prompt save or reset.
pub(crate) fn is_write(parts: &Parts) -> bool {
    (parts.method == Method::PUT || parts.method == Method::DELETE)
        && parts.uri.path().starts_with(DETAIL_PREFIX)
}

fn mismatch(pointer: &str) -> ProxiedCheck {
    ProxiedCheck::Mismatch(pointer.to_owned())
}

/// A saved field must be stored as sent, with content stripped; a refused save must be
/// refused natively with the same status and body; a reset must leave no override. Any
/// other status is not checked.
pub(crate) async fn check_proxied(
    state: &RuntimeState,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    let saving = parts.method == Method::PUT;
    match status {
        StatusCode::OK if saving => check_saved(state, parts, request).await,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY if saving => {
            check_refused(parts, request, status, response).await
        }
        StatusCode::OK | StatusCode::NOT_FOUND if !saving => {
            check_reset(state, parts, status).await
        }
        _ => ProxiedCheck::Skipped,
    }
}

/// Each field the request sets must equal the stored override's. Omitted fields are not
/// checked, since the write overwrote their source. A body native refuses cannot have
/// been saved.
async fn check_saved(state: &RuntimeState, parts: &Parts, request: &[u8]) -> ProxiedCheck {
    let Ok(accepted) = accept(&parts.uri, &parts.headers, request) else {
        return mismatch("/ok");
    };
    // The text a correct save stores, compared as jsonb so key order and spacing do
    // not count.
    let variables = match &accepted.members.variables {
        Some(variables) => match prompt_variables::stored(variables.as_ref()) {
            Ok(text) => Some(text),
            Err(_) => return ProxiedCheck::Skipped,
        },
        None => None,
    };
    let Ok(found) = stored_override(state, &accepted, variables.as_ref()).await else {
        return ProxiedCheck::Skipped;
    };
    let Some((record, variables_match)) = found else {
        return mismatch("/content");
    };
    let members = &accepted.members;
    // `Record` reads an empty version as "1.0".
    let version = members
        .version
        .as_deref()
        .map(|version| if version.is_empty() { "1.0" } else { version });
    if record.content != accepted.content {
        mismatch("/content")
    } else if members
        .description
        .as_ref()
        .is_some_and(|description| *description != record.description)
    {
        mismatch("/description")
    } else if version.is_some_and(|version| version != record.version) {
        mismatch("/version")
    } else if !variables_match {
        mismatch("/variables")
    } else {
        ProxiedCheck::Verified
    }
}

/// The override the save addressed, and whether its variables equal `variables` when the
/// request set them. Both reads share one snapshot, so they observe the same row.
async fn stored_override(
    state: &RuntimeState,
    accepted: &Accepted,
    variables: Option<&Option<String>>,
) -> Result<Option<(Record, bool)>, Failure> {
    let project = state.project.as_ref();
    state
        .hub()?
        .read_snapshot(async |tx| {
            let Some(record) = override_record(tx, &accepted.name, project).await? else {
                return Ok(None);
            };
            let variables_match = match variables {
                None => true,
                Some(text) => match RecordSource::query_opt(
                    tx,
                    "SELECT variables IS NOT DISTINCT FROM $1::text::jsonb \
                     FROM prompts WHERE id = $2::text::uuid",
                    &[text, &record.id],
                )
                .await?
                {
                    Some(row) => row.try_get(0)?,
                    None => false,
                },
            };
            Ok(Some((record, variables_match)))
        })
        .await
}

/// Native must refuse the same body with the same status and body.
async fn check_refused(
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    let Err(native) = accept(&parts.uri, &parts.headers, request) else {
        return mismatch("/detail");
    };
    if native.status() != status {
        return mismatch("/detail");
    }
    let Ok(body) = to_bytes((*native).into_body(), usize::MAX).await else {
        return ProxiedCheck::Skipped;
    };
    match (
        serde_json::from_slice::<Value>(&body),
        serde_json::from_slice::<Value>(response),
    ) {
        (Ok(native), Ok(proxied)) if native == proxied => ProxiedCheck::Verified,
        _ => mismatch("/detail"),
    }
}

/// No override may remain for the path. A reset deletes only the first override in
/// precedence, so after a 200 with a daemon project a remaining global override may be
/// the correct result of deleting the project one: that case is not checked.
async fn check_reset(state: &RuntimeState, parts: &Parts, status: StatusCode) -> ProxiedCheck {
    let name = prompt_name(&parts.uri);
    let project = state.project.as_ref();
    let Ok(pool) = state.hub() else {
        return ProxiedCheck::Skipped;
    };
    let found = pool
        .transaction(None, async |tx| override_record(tx, &name, project).await)
        .await;
    match found {
        Ok(None) => ProxiedCheck::Verified,
        Ok(Some(record))
            if status == StatusCode::OK && project.is_some() && record.scope == "global" =>
        {
            ProxiedCheck::Skipped
        }
        Ok(Some(_)) if status == StatusCode::OK => mismatch("/ok"),
        Ok(Some(_)) => mismatch("/detail"),
        Err(_) => ProxiedCheck::Skipped,
    }
}
