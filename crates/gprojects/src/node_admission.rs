//! The node side of the node-admission contract: the table of node-local file operations
//! the hub admits for a node, and the checker a node runs on the hub's answer before any
//! local I/O.
//!
//! The checker holds no cache and no fallback. A hub that cannot answer refuses the
//! request, so no earlier admission is reused and no anonymous request continues.

use std::borrow::Cow;
use std::time::Duration;

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use gobby_core::admission::{
    NodeAdmissionReply, NodeAdmissionRequest, NodeAdmissionTransport, NodeAdmitted, Refusal,
    RepeatedJson, json_media_type, json_text, query_pairs,
};
use serde_json::Value;

/// How a node-local operation touches the files it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Reads files and changes nothing.
    Read,
    /// Writes a file.
    Write,
}

/// A node-local file operation the hub admits for a node. Its `method` and `path` are one
/// row of the family's inventory, which a test pins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeOperation {
    /// The id a node names in its request.
    pub id: &'static str,
    /// The HTTP method.
    pub method: &'static str,
    /// The route path, in the inventory's spelling.
    pub path: &'static str,
    /// Whether the operation reads or writes.
    pub access: Access,
}

/// The node-local file operations: the tree, text, image and git reads, and the file
/// write. The user document, the cross-project listing and the hub-side rows stay on the
/// hub and are not here.
pub const NODE_ADMISSION_OPERATIONS: &[NodeOperation] = &[
    NodeOperation {
        id: "files.tree",
        method: "GET",
        path: "/api/files/tree",
        access: Access::Read,
    },
    NodeOperation {
        id: "files.read",
        method: "GET",
        path: "/api/files/read",
        access: Access::Read,
    },
    NodeOperation {
        id: "files.image",
        method: "GET",
        path: "/api/files/image",
        access: Access::Read,
    },
    NodeOperation {
        id: "files.git_status",
        method: "GET",
        path: "/api/files/git-status",
        access: Access::Read,
    },
    NodeOperation {
        id: "files.git_diff",
        method: "GET",
        path: "/api/files/git-diff",
        access: Access::Read,
    },
    NodeOperation {
        id: "files.write",
        method: "POST",
        path: "/api/files/write",
        access: Access::Write,
    },
];

/// The operation with `id`, or `None` when the table has no such operation.
pub fn operation(id: &str) -> Option<&'static NodeOperation> {
    NODE_ADMISSION_OPERATIONS.iter().find(|op| op.id == id)
}

/// The admitted node operations that may receive a registered checkout root.
pub fn checkout_read(path: &str) -> Option<&'static NodeOperation> {
    NODE_ADMISSION_OPERATIONS
        .iter()
        .find(|op| op.path == path && matches!(op.id, "files.tree" | "files.read" | "files.image"))
}

/// How long the checker waits for the hub's answer before it refuses.
pub const HUB_TIMEOUT: Duration = Duration::from_secs(10);

/// The class the hub names for a class B browser-testing cookie.
const BROWSER_TESTING_CLASS: &str = "browser_testing";

/// The header a request names its session by.
const SESSION_HEADER: &str = "x-gobby-session-id";

/// The headers a request names its project by.
const PROJECT_HEADERS: [&str; 2] = ["x-gobby-project-id", "x-gobby-caller-project-id"];

/// The query keys that name a project.
const PROJECT_KEYS: [&str; 2] = ["project_id", "projectId"];

/// The query keys that name a session. The body's session keys are checked by
/// [`RepeatedJson::selectors_match`], which reads every occurrence at every depth.
const SESSION_KEYS: [&str; 3] = ["session_id", "sessionId", "conversation_id"];

/// The refusal codes the hub sends that the node passes through. A refusal's code is a
/// static string, so each code is named here, and a code outside this table makes the
/// hub's refusal undecodable.
const HUB_CODES: [&str; 13] = [
    "browser_authority_refused",
    "browser_route_forbidden",
    "invalid_request",
    "invalid_token",
    "missing_auth",
    "missing_grant",
    "node_credential_required",
    "payload_too_large",
    "project_not_found",
    "session_invalid",
    "session_requires_bound_credential",
    "unknown_field",
    "unknown_operation",
];

/// The node's inbound request, as far as the selector checks read it.
pub struct NodeInbound<'a> {
    /// The request headers.
    pub headers: &'a HeaderMap,
    /// The raw query string, without the `?`.
    pub query: Option<&'a str>,
    /// The request body as received, empty when there is none. The checker parses it
    /// itself, so a repeated member is seen in every occurrence.
    pub body: &'a [u8],
}

/// Checks the hub's answer to `request` before any local I/O. The request is admitted only
/// when the hub admits it and every check of the node checker holds, and then the scoped
/// result is returned. Every other outcome is the refusal the node answers with.
///
/// The hub's status and body are read as the checker matrix (R29) orders them: a transport
/// failure, a hub 5xx, or an answer that is not a valid reply is unavailable; a hub 4xx is
/// passed through; a refused reply is `node_admission_refused`; and a result that names
/// another machine or project, or a session the request does not carry, is a mismatch.
pub async fn check(
    transport: &dyn NodeAdmissionTransport,
    own_machine_id: &str,
    inbound: &NodeInbound<'_>,
    request: &NodeAdmissionRequest,
) -> Result<NodeAdmitted, Refusal> {
    let (status, body) = match tokio::time::timeout(HUB_TIMEOUT, transport.admit(request)).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(_)) | Err(_) => return Err(hub_unavailable()),
    };
    if status.is_client_error() {
        return Err(hub_refusal(status, &body));
    }
    if !status.is_success() {
        return Err(hub_unavailable());
    }
    let admitted = match NodeAdmissionReply::decode(&body) {
        Some(NodeAdmissionReply::Admitted(admitted)) => admitted,
        Some(NodeAdmissionReply::Refused) => {
            return Err(Refusal::new(
                StatusCode::FORBIDDEN,
                Some("node_admission_refused"),
            ));
        }
        None => return Err(hub_unavailable()),
    };
    if admitted.machine_id != own_machine_id || admitted.project_id != request.project_id {
        return Err(mismatch());
    }
    let refused = match admitted.session_id.as_deref() {
        Some(session) => !selectors_hold(inbound, &request.project_id, Some(session)),
        None => {
            admitted.class == BROWSER_TESTING_CLASS
                || !selectors_hold(inbound, &request.project_id, None)
        }
    };
    if refused {
        return Err(mismatch());
    }
    Ok(admitted)
}

/// The selector checks of the node's inbound request. Every project selector the request
/// names, in a project header, the query or the body, must equal `project_id`, for every
/// admitted result. A session-bound result adds its session: every session header and
/// session selector must equal `session_id`. A repeated header, query key or body member
/// passes only when every value is equal. A non-empty body that is not JSON cannot be
/// checked, so it never passes; for a session-bound result it must also be a JSON object
/// with a JSON media type, R20's body rule.
fn selectors_hold(inbound: &NodeInbound<'_>, project_id: &str, session_id: Option<&str>) -> bool {
    let header_is = |name: &str, want: &str| {
        inbound
            .headers
            .get_all(name)
            .iter()
            .all(|value| value.as_bytes() == want.as_bytes())
    };
    let headers = PROJECT_HEADERS
        .into_iter()
        .all(|name| header_is(name, project_id))
        && session_id.is_none_or(|session| header_is(SESSION_HEADER, session));
    let query = inbound.query.is_none_or(|query| {
        query_pairs(query).iter().all(|(key, value)| {
            if PROJECT_KEYS.contains(&key.as_str()) {
                value == project_id
            } else {
                match session_id {
                    Some(session) if SESSION_KEYS.contains(&key.as_str()) => value == session,
                    _ => true,
                }
            }
        })
    });
    let body = inbound.body.is_empty() || body_holds(inbound, project_id, session_id);
    headers && query && body
}

/// The checks of a non-empty body: it parses as `json.loads` decodes and parses it, and
/// every selector in every occurrence matches. A session-bound result also needs a JSON
/// media type and a JSON object.
fn body_holds(inbound: &NodeInbound<'_>, project_id: &str, session_id: Option<&str>) -> bool {
    if session_id.is_some() {
        let content_type = inbound
            .headers
            .get(CONTENT_TYPE)
            .map(|value| value.as_bytes())
            .unwrap_or_default();
        if !json_media_type(content_type) {
            return false;
        }
    }
    let Some(parsed) = json_text(inbound.body).and_then(|text| RepeatedJson::parse(&text)) else {
        return false;
    };
    (session_id.is_none() || parsed.value.is_object())
        && parsed.selectors_match(project_id, session_id)
}

/// The hub's own 4xx answer, passed through with its status and code. A body that is not
/// a refusal, or a refusal whose code the node does not name, is unavailable.
fn hub_refusal(status: StatusCode, body: &[u8]) -> Refusal {
    match hub_answer(body) {
        Some((code, message)) => Refusal {
            status,
            code,
            message,
        },
        None => hub_unavailable(),
    }
}

/// The code and message of a hub refusal body: `error` with an optional `code`, or
/// FastAPI's `detail`. `None` when the body holds neither, or its code is not in
/// [`HUB_CODES`].
fn hub_answer(body: &[u8]) -> Option<(Option<&'static str>, Cow<'static, str>)> {
    let Value::Object(fields) = serde_json::from_slice::<Value>(body).ok()? else {
        return None;
    };
    let code = match fields.get("code") {
        None | Some(Value::Null) => None,
        Some(Value::String(code)) => Some(hub_code(code)?),
        Some(_) => return None,
    };
    let text = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .map(|text| Cow::Owned(text.to_owned()))
    };
    let message = text("error").or_else(|| text("detail"))?;
    Some((code, message))
}

/// The static spelling of a code in [`HUB_CODES`].
fn hub_code(code: &str) -> Option<&'static str> {
    HUB_CODES.into_iter().find(|known| *known == code)
}

/// The node's refusal when the hub's answer is missing, unreadable or unreachable.
fn hub_unavailable() -> Refusal {
    Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some("hub_unavailable"))
}

/// The node's refusal when the hub's result does not match this node's request.
fn mismatch() -> Refusal {
    Refusal::new(StatusCode::FORBIDDEN, Some("node_admission_mismatch"))
}
