//! Compare mode's leg of the route table: answers one claimed request and records the outcome.

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::response::Parts as ResponseParts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use bytes::Bytes;
use futures_util::FutureExt;
use gobby_agents::attention_family;
use gobby_core::admission::{Admission, Refusal, SignedOperation};
use gobby_core::route_family::ProxiedCheck;
use http_body_util::BodyExt;
use serde_json::Value;

use crate::admin_lifecycle::admission::MAX_MANAGED_BODY;
use crate::front_door::FrontDoorState;
use crate::front_door::admission::signed_body;
use crate::front_door::compare::{self, NativeFailure, Outcome, Record, WaiverRef};
use crate::front_door::internal_call::VerifiedCredential;
use crate::front_door::proxy::{self, ForwardError};
use crate::front_door::request_path;

use super::{Entry, call};

/// The one surface whose answer may carry properties that Python's registry lacks.
const CONFIG_SCHEMA_PATH: &str = "/api/config/schema";
const CONFIG_SCHEMA_WAIVER: &str = "runtime.config-schema.native-only-keys";
const CONFIG_SCHEMA_DECISION: &str = "#27712";
/// The public keys that only the Rust registry has. Any other added key stays a difference.
const CONFIG_SCHEMA_NATIVE_ONLY_KEYS: [&str; 6] = [
    "gobby-daemon.node_release_manifest_max_bytes",
    "mcp_discovery.failure_suggestion_timeout_ms",
    "mcp_discovery.vector_page_size",
    "node.enrollment_max_response_bytes",
    "node.service_command_timeout_seconds",
    "python_worker.place_wait_ms",
];

/// Compare mode for a claimed request; the caller always receives the proxied
/// response and every outcome is recorded. GET and HEAD run both legs and compare
/// them. Any other method proxies once and runs the family's `check_proxied`, so a
/// write never runs twice. Only this mode buffers bodies.
///
/// The admission reaches the native leg only. A GET or HEAD whose admission was refused
/// runs no native leg: its observed native answer is the rendered `refusal`. A write is
/// proxied once whatever its admission. Only an admitted GET or HEAD with no refusal
/// reaches the family's read-point probe (`compare::paired`).
///
/// The buffer is bounded by [`MAX_MANAGED_BODY`] and the pre-proof deadline. A body the
/// bounded read does not hold (over the bound, cut by the deadline, or failed) is proxied
/// once as it arrived, every byte or its error, with no native leg, probe or check, and is
/// recorded `skipped` with detail `body_limit`.
pub(super) async fn compare(
    entry: &Entry,
    state: &FrontDoorState,
    request: Request,
    refusal: Option<Refusal>,
) -> Response<Body> {
    let (parts, mut body) = request.into_parts();
    let Some(body) = signed_body::read_bounded(&mut body, MAX_MANAGED_BODY).await else {
        return unbounded(entry, state, &parts, body).await;
    };
    let proxied_request = proxied_request(&parts, body.clone());

    if parts.method == Method::GET || parts.method == Method::HEAD {
        let mut native_request = copy_request(&parts, body);
        if let Some(admission) = parts.extensions.get::<Admission>() {
            native_request.extensions_mut().insert(admission.clone());
        }
        if let Some(credential) = parts.extensions.get::<VerifiedCredential>() {
            native_request.extensions_mut().insert(credential.clone());
        }
        if let Some(operation) = parts.extensions.get::<SignedOperation>() {
            native_request.extensions_mut().insert(*operation);
        }
        // Only an admitted caller with no scope refusal reaches the read-point probe.
        let admitted = matches!(gobby_core::admission::of(&parts), Admission::Admitted(_));
        let probe = (admitted && refusal.is_none()).then_some((entry.family, &parts));
        let legs = async {
            tokio::join!(
                native_leg(&entry.router, native_request, refusal),
                proxied_leg(state, proxied_request)
            )
        };
        let compare_attention_roster = parts.method == Method::GET
            && entry.family.name() == attention_family::FAMILY_NAME
            && parts.uri.path() == attention_family::ROSTER_PATH;
        let config_schema = parts.method == Method::GET && parts.uri.path() == CONFIG_SCHEMA_PATH;
        let mut waived = false;
        let paired = compare::paired(probe, legs, |native, native_body, proxied, proxied_body| {
            let detail = difference(
                native,
                native_body,
                proxied,
                proxied_body,
                compare_attention_roster,
            );
            // A JSON pointer means that status and headers agree and only the bodies differ.
            waived = config_schema
                && detail.as_ref().is_some_and(|at| at.starts_with('/'))
                && adds_only_native_keys(native_body, proxied_body);
            detail
        })
        .await;
        let (pair, (proxied_parts, proxied_body)) = match paired {
            Ok(paired) => paired,
            Err(error) => return unanswered(entry, state, &parts, error).await,
        };
        let proxied_status = Some(proxied_parts.status);
        let outcome = if waived {
            Outcome::Waived
        } else {
            pair.outcome
        };
        record(
            entry,
            state,
            &parts,
            outcome,
            pair.native_status,
            proxied_status,
            pair.detail,
        )
        .await;
        return Response::from_parts(proxied_parts, Body::from(proxied_body));
    }

    // Any other method may write: proxy once and let the family check Python's
    // answer against the request bytes.
    let (proxied_parts, proxied_body) = match proxied_leg(state, proxied_request).await {
        Ok(proxied) => proxied,
        Err(error) => return unanswered(entry, state, &parts, error).await,
    };
    let check = entry
        .family
        .check_proxied(&parts, &body, proxied_parts.status, &proxied_body)
        .await;
    let (outcome, detail) = match check {
        ProxiedCheck::Skipped => (Outcome::Skipped, None),
        ProxiedCheck::Verified => (Outcome::Verified, None),
        ProxiedCheck::Mismatch(detail) => (Outcome::Mismatch, Some(detail)),
    };
    let proxied_status = Some(proxied_parts.status);
    record(entry, state, &parts, outcome, None, proxied_status, detail).await;
    Response::from_parts(proxied_parts, Body::from(proxied_body))
}

/// Proxies a request whose body the bounded read left unheld, and records it skipped.
async fn unbounded(
    entry: &Entry,
    state: &FrontDoorState,
    parts: &Parts,
    body: Body,
) -> Response<Body> {
    let request = proxied_request(parts, body);
    let (proxied_parts, proxied_body) = match proxied_leg(state, request).await {
        Ok(proxied) => proxied,
        Err(error) => return unanswered(entry, state, parts, error).await,
    };
    let proxied_status = Some(proxied_parts.status);
    let detail = Some("body_limit".to_owned());
    record(
        entry,
        state,
        parts,
        Outcome::Skipped,
        None,
        proxied_status,
        detail,
    )
    .await;
    Response::from_parts(proxied_parts, Body::from(proxied_body))
}

/// The request Python receives: the client's target as it arrived, raw when recorded.
fn proxied_request(parts: &Parts, body: impl Into<Body>) -> Request {
    let mut request = copy_request(parts, body);
    if let Some(raw) = request_path::raw_target(&parts.extensions) {
        *request.uri_mut() = raw.clone();
    }
    request
}

/// A request with `parts`' method, URI, version and headers over `body`.
fn copy_request(parts: &Parts, body: impl Into<Body>) -> Request {
    let mut request = Request::new(body.into());
    *request.method_mut() = parts.method.clone();
    *request.uri_mut() = parts.uri.clone();
    *request.version_mut() = parts.version;
    *request.headers_mut() = parts.headers.clone();
    request
}

/// Runs the native leg to a collected body, or renders `refusal` in its place. A panic
/// stays inside this leg, so the caller still receives the proxied response.
async fn native_leg(
    router: &Router,
    request: Request,
    refusal: Option<Refusal>,
) -> Result<(ResponseParts, Bytes), NativeFailure> {
    let leg = async {
        let response = match refusal {
            Some(refusal) => refusal.into_response(),
            None => call(router, request).await,
        };
        let (parts, body) = response.into_parts();
        match body.collect().await {
            Ok(collected) => Ok((parts, collected.to_bytes())),
            Err(_) => Err(NativeFailure::Body(parts.status)),
        }
    };
    AssertUnwindSafe(leg)
        .catch_unwind()
        .await
        .unwrap_or(Err(NativeFailure::Panic))
}

/// Forwards to Python and collects its answer.
async fn proxied_leg(
    state: &FrontDoorState,
    request: Request,
) -> Result<(ResponseParts, Bytes), ForwardError> {
    let (parts, body) = proxy::try_forward(state, request).await?.into_parts();
    let body = body
        .collect()
        .await
        .map_err(|error| ForwardError::BadGateway(error.into()))?;
    Ok((parts, body.to_bytes()))
}

/// Python gave no answer to compare: record `skipped` and return the response
/// `proxy::forward` builds for the same failure.
async fn unanswered(
    entry: &Entry,
    state: &FrontDoorState,
    parts: &Parts,
    error: ForwardError,
) -> Response<Body> {
    let detail = match error {
        ForwardError::Unavailable => "backend_unavailable",
        ForwardError::BadGateway(_) => "bad_gateway",
    };
    record(
        entry,
        state,
        parts,
        Outcome::Skipped,
        None,
        None,
        Some(detail.to_owned()),
    )
    .await;
    error.into_response(state)
}

/// The first way the native response differs from the proxied one: `status`,
/// `header:<name>`, the first differing JSON pointer when both bodies are JSON, or
/// `bytes`. `None` when they match.
fn difference(
    native: &ResponseParts,
    native_body: &[u8],
    proxied: &ResponseParts,
    proxied_body: &[u8],
    compare_attention_roster: bool,
) -> Option<String> {
    if native.status != proxied.status {
        return Some("status".to_owned());
    }
    for name in [CONTENT_TYPE, CACHE_CONTROL] {
        if !native
            .headers
            .get_all(&name)
            .iter()
            .eq(proxied.headers.get_all(&name))
        {
            return Some(format!("header:{name}"));
        }
    }
    if is_json(&proxied.headers)
        && let (Ok(mut native_json), Ok(mut proxied_json)) = (
            serde_json::from_slice::<Value>(native_body),
            serde_json::from_slice::<Value>(proxied_body),
        )
    {
        if compare_attention_roster && proxied.status.is_success() {
            attention_family::normalize_roster_comparison(&mut native_json);
            attention_family::normalize_roster_comparison(&mut proxied_json);
        }
        return first_difference(&native_json, &proxied_json, String::new());
    }
    (native_body != proxied_body).then(|| "bytes".to_owned())
}

/// Whether the native schema is Python's plus exactly the listed native-only properties.
fn adds_only_native_keys(native_body: &[u8], proxied_body: &[u8]) -> bool {
    let (Ok(mut native), Ok(proxied)) = (
        serde_json::from_slice::<Value>(native_body),
        serde_json::from_slice::<Value>(proxied_body),
    ) else {
        return false;
    };
    let (Some(added), Some(common)) = (
        native.get_mut("properties").and_then(Value::as_object_mut),
        proxied.get("properties").and_then(Value::as_object),
    ) else {
        return false;
    };
    CONFIG_SCHEMA_NATIVE_ONLY_KEYS
        .iter()
        .all(|key| !common.contains_key(*key) && added.remove(*key).is_some())
        && first_difference(&native, &proxied, String::new()).is_none()
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// The JSON pointer of the first difference, visiting object keys in sorted order.
fn first_difference(native: &Value, proxied: &Value, pointer: String) -> Option<String> {
    match (native, proxied) {
        (Value::Object(native), Value::Object(proxied)) => {
            let keys: BTreeSet<&String> = native.keys().chain(proxied.keys()).collect();
            keys.into_iter().find_map(|key| {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let pointer = format!("{pointer}/{escaped}");
                match (native.get(key), proxied.get(key)) {
                    (Some(native), Some(proxied)) => first_difference(native, proxied, pointer),
                    _ => Some(pointer),
                }
            })
        }
        (Value::Array(native), Value::Array(proxied)) => (0..native.len().max(proxied.len()))
            .find_map(|index| {
                let pointer = format!("{pointer}/{index}");
                match (native.get(index), proxied.get(index)) {
                    (Some(native), Some(proxied)) => first_difference(native, proxied, pointer),
                    _ => Some(pointer),
                }
            }),
        _ => (native != proxied).then_some(pointer),
    }
}

/// Appends one compare record on the blocking pool; the path drops its query and no body
/// value is kept.
async fn record(
    entry: &Entry,
    state: &FrontDoorState,
    parts: &Parts,
    outcome: Outcome,
    native_status: Option<StatusCode>,
    proxied_status: Option<StatusCode>,
    detail: Option<String>,
) {
    let Some(log) = &state.compare_log else {
        return;
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        });
    log.write(Record {
        ts,
        family: entry.family.name().to_owned(),
        method: parts.method.to_string(),
        path: parts.uri.path().to_owned(),
        outcome,
        native_status: native_status.map(|status| status.as_u16()),
        proxied_status: proxied_status.map(|status| status.as_u16()),
        detail,
        waiver: (outcome == Outcome::Waived).then(|| WaiverRef {
            id: CONFIG_SCHEMA_WAIVER.to_owned(),
            decision: CONFIG_SCHEMA_DECISION.to_owned(),
        }),
        ledger_key: None,
    })
    .await;
}
