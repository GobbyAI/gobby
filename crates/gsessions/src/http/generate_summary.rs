//! `POST /api/sessions/{session_id}/generate-summary`, ported from Python's
//! `generate_session_summary` (routes/sessions/analytics.py). Python's route takes no body,
//! and a request without one is answered as Python answers it. The optional body
//! `{notes, fallback, persist}` is the native extension `summary_options` describes.

use std::time::Instant;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use axum::routing::post;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::machine::read_machine_id_from_home;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::mutations::{PREFIX, body_value, unavailable, unprocessable};
use super::{admit, detail, internal_error, json_response};
use crate::family::{SessionServices, SessionsHost};
use crate::model::SessionRow;
use crate::owner::{OwnerSummary, http_answer, remote_owned};
use crate::refs::python_uuid;
use crate::rendered::require_local;
use crate::summaries::{CoreResult, INVALID_SUMMARY, SummaryDeps, SummaryFlights};
use crate::summary_options::{
    FinalSource, SummaryOptions, append_notes, code_context, reply_extras, store_final_summary,
    summary_options,
};
use crate::transcript_store::literal_row;

const ACTION: &str = "generate-summary";
/// The most body bytes the route reads. The options `{notes, fallback, persist}` need far
/// less; a longer body is refused before any lookup.
pub const BODY_LIMIT: usize = 1024 * 1024;

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new().route(
        "/api/sessions/{session_id}/generate-summary",
        post(generate::<S>),
    )
}

pub(super) fn claims(parts: &Parts) -> bool {
    let action = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'));
    parts.method == Method::POST && matches!(action, Some((id, ACTION)) if !id.is_empty())
}

async fn generate<S: SessionsHost>(
    State(host): State<S>,
    Path(session_id): Path<String>,
    request: Request,
) -> Response<Body> {
    let start = Instant::now();
    let (parts, body) = request.into_parts();
    let admission = admission::of(&parts);
    // The door refuses a confined browser before dispatch; the route refuses it too.
    if matches!(admission, Admission::Admitted(Caller::BrowserConfined(_))) {
        return Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"))
            .into_response();
    }
    if let Err(refusal) = admit(admission) {
        return refusal.into_response();
    }
    // The read stops at the cap, so a failed read is a body past it or a broken connection.
    let Ok(bytes) = to_bytes(body, BODY_LIMIT).await else {
        return Refusal::new(StatusCode::PAYLOAD_TOO_LARGE, Some("payload_too_large"))
            .into_response();
    };
    let options = match body_value(&parts.headers, &bytes)
        .and_then(|body| summary_options(body).map_err(unprocessable))
    {
        Ok(options) => options,
        Err((status, refusal)) => return json_response(status, &refusal),
    };
    let Some(services) = host.session_services() else {
        return unavailable();
    };
    // Python answers a missing model before anything else; a remote owner's request needs
    // none here, so the session is read first and every local answer keeps Python's order.
    let model = services.summary_model();
    let read = match Uuid::try_parse(&session_id) {
        Ok(id) => literal_row(services.pool(), id).await,
        Err(_) => Ok(None),
    };
    let session = match (read, model.is_some()) {
        (Ok(Some(session)), _) => session,
        (_, false) => return no_model(),
        (Ok(None), true) => return not_found(),
        (Err(_), true) => return internal_error(),
    };
    let local = home_machine(&services);
    if remote_owned(&session, local) {
        return forward(&services, &session, &parts, &bytes).await;
    }
    let Some(model) = model else {
        return no_model();
    };
    if let Err(remote) = require_local(&session, local) {
        return detail(StatusCode::FORBIDDEN, &remote);
    }
    let id = session.id;
    let deps = SummaryDeps {
        pool: services.pool_handle(),
        transcripts: services.transcripts(),
        config: services.config_epoch(),
        model,
        sink: services.sink(),
        persist: options.as_ref().is_none_or(|options| options.persist),
    };
    let generated = if deps.persist {
        let join = services.summary_join();
        services
            .summary_flights()
            .generate(deps.clone(), session.clone(), join.as_deref())
            .await
    } else {
        SummaryFlights::generate_unshared(deps.clone(), session.clone()).await
    };
    let Ok(core) = generated else {
        return internal_error();
    };
    let Some(options) = options else {
        return python_reply(&services, id, core, start).await;
    };
    options_reply(&deps, &session, options, core, start).await
}

/// Python's answer: 422 with the result's error, else the stored summary.
async fn python_reply(
    services: &SessionServices,
    id: Uuid,
    core: CoreResult,
    start: Instant,
) -> Response<Body> {
    if let Some(error) = core
        .result
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
    {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, error);
    }
    let summary_markdown = match literal_row(services.pool(), id).await {
        Ok(row) => row.and_then(|row| row.summary_markdown),
        Err(_) => return internal_error(),
    };
    success(
        summary_markdown.map_or(Value::Null, Value::String),
        core,
        start,
    )
}

/// The CLI's run: the generated summary, else the code-only one when the body asks for it,
/// with the notes appended and stored unless the body says not to.
async fn options_reply(
    deps: &SummaryDeps,
    session: &SessionRow,
    options: SummaryOptions,
    core: CoreResult,
    start: Instant,
) -> Response<Body> {
    let code = code_context(deps, session).await;
    let error = core
        .result
        .get("error")
        .and_then(Value::as_str)
        .filter(|error| !error.is_empty())
        .map(str::to_owned);
    let generated =
        core.result.get("success") == Some(&Value::Bool(true)) && !core.markdown.is_empty();
    let (markdown, warning, source) = if generated {
        (core.markdown.clone(), None, FinalSource::Generated)
    } else if let (true, Some(code)) = (options.code_fallback, code.as_ref()) {
        let reason = error.as_deref().unwrap_or("unknown");
        let warning = format!("LLM summary failed ({reason}), using code-only fallback");
        (code.markdown(), Some(warning), FinalSource::CodeOnly)
    } else {
        let error = error.as_deref().unwrap_or(INVALID_SUMMARY);
        return detail(StatusCode::UNPROCESSABLE_ENTITY, error);
    };
    // The CLI appended notes and stored only a non-empty summary.
    let markdown = if markdown.is_empty() {
        markdown
    } else {
        append_notes(&markdown, options.notes.as_deref())
    };
    // A row changed since the state this write follows keeps its change: nothing is written
    // and the reply says `persisted: false`.
    let persisted = if options.persist && !markdown.is_empty() {
        match store_final_summary(deps, session, &core, source, &markdown).await {
            Ok(stored) => stored,
            Err(_) => return internal_error(),
        }
    } else {
        false
    };
    let mut reply = success_body(Value::String(markdown), core, start);
    reply_extras(&mut reply, warning, code.as_ref(), persisted);
    json_response(StatusCode::OK, &Value::Object(reply))
}

fn success(summary_markdown: Value, core: CoreResult, start: Instant) -> Response<Body> {
    let reply = success_body(summary_markdown, core, start);
    json_response(StatusCode::OK, &Value::Object(reply))
}

fn success_body(summary_markdown: Value, core: CoreResult, start: Instant) -> Map<String, Value> {
    let elapsed = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut reply = Map::new();
    reply.insert("status".into(), json!("success"));
    reply.insert("summary_markdown".into(), summary_markdown);
    reply.insert("result".into(), Value::Object(core.result));
    reply.insert("response_time_ms".into(), json!(elapsed));
    reply
}

fn not_found() -> Response<Body> {
    detail(StatusCode::NOT_FOUND, "Session not found")
}

fn no_model() -> Response<Body> {
    detail(StatusCode::SERVICE_UNAVAILABLE, "LLM service not available")
}

/// This machine's identity; a nil one reads as unknown, so the refusal says `unavailable`.
fn home_machine(services: &SessionServices) -> Option<Uuid> {
    read_machine_id_from_home(services.home())
        .ok()
        .and_then(|machine| python_uuid(machine.trim()))
        .filter(|machine| !machine.is_nil())
}

/// The owning machine answers for its session. Nothing is read, generated or written here.
async fn forward(
    services: &SessionServices,
    session: &SessionRow,
    parts: &Parts,
    body: &[u8],
) -> Response<Body> {
    let request = OwnerSummary {
        machine_id: session.machine_id,
        session_id: session.id,
        body: body.to_vec(),
        content_type: parts
            .headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    };
    let reply = match services.owner_channel() {
        Some(channel) => Some(channel.generate_summary(request).await),
        None => None,
    };
    let (status, body) = http_answer(reply, session);
    json_response(status, &body)
}
