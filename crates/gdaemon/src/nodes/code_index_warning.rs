//! Dormant hub handling of remote code-index preflight warnings.

use std::collections::BTreeMap;

use axum::Json;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_core::admission::{self, Admission, Caller, json_text};
use gobby_core::degradation::redact_terminal_output;
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::merge_variables_in;
use http_body_util::BodyExt;
use serde_json::value::RawValue;
use serde_json::{Map, json};
use uuid::Uuid;

use crate::node_commands::{CONTRACT_VERSION, CodeIndexWarning, CodeIndexWarningBody};

/// The hub front door binds admission before calling this handler.
pub async fn serve(request: Request<Body>, hub_machine: &str, pool: Option<&Pool>) -> Response {
    let (parts, body) = request.into_parts();
    let Admission::Admitted(Caller::ApiKey { machine_id, .. }) = admission::of(&parts) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    let Ok(machine) = Uuid::parse_str(machine_id) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    if machine_id == hub_machine {
        return detail(StatusCode::FORBIDDEN, "machine_is_local");
    }

    let body = match read_warning(body).await {
        Ok(body) => body,
        Err(code) => return detail(StatusCode::UNPROCESSABLE_ENTITY, code),
    };
    let Ok(run) = Uuid::parse_str(&body.run_id) else {
        return detail(StatusCode::NOT_FOUND, "run_not_found");
    };
    let Some(pool) = pool else {
        return internal_error();
    };

    match append_warning(pool, machine, run, body).await {
        Ok(Some(prompt)) => Json(json!({ "prompt": prompt })).into_response(),
        Ok(None) => detail(StatusCode::NOT_FOUND, "run_not_found"),
        Err(_) => internal_error(),
    }
}

async fn read_warning(body: Body) -> Result<CodeIndexWarningBody, &'static str> {
    const INVALID_BODY: &str = "invalid_body";
    let bytes = body.collect().await.map_err(|_| INVALID_BODY)?.to_bytes();
    let text = json_text(&bytes).ok_or(INVALID_BODY)?;
    let members: BTreeMap<String, &RawValue> =
        serde_json::from_str(&text).map_err(|_| INVALID_BODY)?;
    let version = members.get("v").ok_or(INVALID_BODY)?.get();
    // Gate integral versions before decoding the closed request model.
    let digits = version.strip_prefix('-').unwrap_or(version);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(INVALID_BODY);
    }
    if version.parse::<u64>().ok() != Some(CONTRACT_VERSION) {
        return Err("unsupported_version");
    }
    // Decode through a JSON object to retain the last value of repeated keys.
    let value = serde_json::from_str(&text).map_err(|_| INVALID_BODY)?;
    serde_json::from_value(value).map_err(|_| INVALID_BODY)
}

pub(crate) async fn append_warning(
    pool: &Pool,
    machine: Uuid,
    run: Uuid,
    body: CodeIndexWarningBody,
) -> anyhow::Result<Option<String>> {
    pool.transaction(None, async |tx| {
        let Some(row) = tx
            .query_opt(
                "SELECT child_session_id FROM agent_runs WHERE id = $1 AND machine_id = $2",
                &[&run, &machine],
            )
            .await?
        else {
            return Ok(None);
        };
        let child: Option<Uuid> = row.try_get(0)?;
        let warning = CodeIndexWarning {
            preflight: "code_index".to_owned(),
            cwd: redact_terminal_output(&body.warning.cwd),
            message: redact_terminal_output(&body.warning.message),
        };
        let prompt = warning_prompt(&body.prompt, &warning.message);
        if let Some(child) = child {
            let mut updates = Map::new();
            updates.insert("code_index_preflight_warning".into(), json!(warning));
            updates.insert("prompt".into(), json!(prompt));
            merge_variables_in(tx, child, &updates).await?;
        }
        Ok(Some(prompt))
    })
    .await
}

pub(crate) fn warning_prompt(prompt: &str, message: &str) -> String {
    format!(
        "{prompt}\n\n---\n\n## Code Index\n\
         Use standard file search and read tools for code navigation in this isolated \
         workspace. Code-index preflight failed: {message}"
    )
}

fn detail(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "detail": code }))).into_response()
}

fn internal_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
