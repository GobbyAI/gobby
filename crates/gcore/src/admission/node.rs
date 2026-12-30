//! The node-admission contract `POST /api/nodes/admission` carries between a node and the
//! hub: the question a node asks for one credential and one node-local operation, the
//! hub's scoped answer, and the transport a node sends the question through.
//!
//! The answer carries no file content and no identity the hub did not derive from the
//! verified credential. Both sides of the contract use these types.

use std::{fmt, num::NonZeroU32, path::PathBuf};

use axum::body::Bytes;
use axum::http::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::route_family::BoxFut;

/// The kind of credential a node asks the hub to check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeCredentialKind {
    /// A hub-issued API key.
    ApiKey,
    /// A class A `gobby_session` cookie.
    SessionCookie,
    /// A class B browser-testing cookie.
    BrowserTestingCookie,
}

/// The credential a node asks the hub to check: its kind and the SHA-256 of its value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeCredential {
    /// The kind of credential.
    pub kind: NodeCredentialKind,
    /// The hex SHA-256 of the credential's value. The value itself never travels.
    pub sha256: String,
}

/// The question a node asks the hub: whether `credential` admits `operation` on
/// `project_id`. Any other field is refused, so a request cannot name a machine, a
/// session, or a method or path of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeAdmissionRequest {
    /// The credential to check.
    pub credential: NodeCredential,
    /// The id of a node-local operation.
    pub operation: String,
    /// The project the operation would act on.
    pub project_id: String,
}

/// An admitted check's result. The hub derives every field from the verified credential,
/// and the node checks `machine_id` and `project_id` before any local I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeAdmitted {
    /// The caller's class.
    pub class: String,
    /// The user the credential belongs to, or `None` when it belongs to no user.
    pub user_id: Option<String>,
    /// The project the credential was checked for.
    pub project_id: String,
    /// The session the credential is bound to, or `None` when it is not bound.
    pub session_id: Option<String>,
    /// The machine the hub names. It must be the node's own.
    pub machine_id: String,
    /// The registered root for an admitted checkout read, on the authenticated node hop.
    pub checkout: Option<NodeCheckoutBinding>,
}

/// Checkout metadata scoped by the project's and machine's identities in the reply.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeCheckoutBinding {
    pub root_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_max_bytes: Option<NonZeroU32>,
}

pub const CHECKOUT_MARKER_LIMIT_KEY: &str = "node_checkouts.marker_max_bytes";
const MAX_CHECKOUT_MARKER_BYTES: u32 = 8 * 1024 * 1024;

fn within_checkout_marker_limit(limit: &NonZeroU32) -> bool {
    limit.get() <= MAX_CHECKOUT_MARKER_BYTES
}

pub fn checkout_marker_limit(value: &Value) -> Option<NonZeroU32> {
    NonZeroU32::new(u32::try_from(value.as_u64()?).ok()?).filter(within_checkout_marker_limit)
}

impl NodeCheckoutBinding {
    pub fn marker_limit(&self) -> Option<NonZeroU32> {
        match self.marker_max_bytes {
            Some(limit) => Some(limit).filter(within_checkout_marker_limit),
            None => crate::config::exact_key_default(CHECKOUT_MARKER_LIMIT_KEY)
                .and_then(checkout_marker_limit),
        }
    }
}

impl fmt::Debug for NodeCheckoutBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeCheckoutBinding")
            .finish_non_exhaustive()
    }
}

/// The hub's answer, decoded and validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeAdmissionReply {
    /// The credential is not admitted. The body's other fields are ignored.
    Refused,
    /// The credential is admitted with this result.
    Admitted(NodeAdmitted),
}

impl NodeAdmissionReply {
    /// Decodes a hub body as raw JSON, then validates it. With `admitted` false the body
    /// is a refusal, whatever else it holds. With `admitted` true it must hold exactly
    /// the five result fields, each of its type, and nothing else. Any other body, one
    /// with no boolean `admitted` included, is malformed, so `None`.
    pub fn decode(body: &[u8]) -> Option<Self> {
        let Value::Object(mut fields) = serde_json::from_slice::<Value>(body).ok()? else {
            return None;
        };
        match fields.remove("admitted")? {
            Value::Bool(false) => Some(Self::Refused),
            Value::Bool(true) => admitted_fields(fields).map(Self::Admitted),
            _ => None,
        }
    }
}

/// The result fields of an admitted body, which must be the only fields it holds.
fn admitted_fields(mut fields: Map<String, Value>) -> Option<NodeAdmitted> {
    let class = take_text(&mut fields, "class")?;
    let user_id = take_nullable_text(&mut fields, "user_id")?;
    let project_id = take_text(&mut fields, "project_id")?;
    let session_id = take_nullable_text(&mut fields, "session_id")?;
    let machine_id = take_text(&mut fields, "machine_id")?;
    let checkout: Option<NodeCheckoutBinding> = match fields.remove("checkout") {
        Some(binding) => Some(serde_json::from_value(binding).ok()?),
        None => None,
    };
    if checkout
        .as_ref()
        .is_some_and(|binding| !binding.root_path.is_absolute() || binding.marker_limit().is_none())
    {
        return None;
    }
    fields.is_empty().then_some(NodeAdmitted {
        class,
        user_id,
        project_id,
        session_id,
        machine_id,
        checkout,
    })
}

/// A required string field, removed from `fields`.
fn take_text(fields: &mut Map<String, Value>, key: &str) -> Option<String> {
    match fields.remove(key)? {
        Value::String(text) => Some(text),
        _ => None,
    }
}

/// A required field that is a string or null, removed from `fields`. The outer `Option`
/// is the field's presence; the inner one is its value.
fn take_nullable_text(fields: &mut Map<String, Value>, key: &str) -> Option<Option<String>> {
    match fields.remove(key)? {
        Value::String(text) => Some(Some(text)),
        Value::Null => Some(None),
        _ => None,
    }
}

/// Why a node got no answer from the hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeTransportError {
    /// The hub could not be reached.
    Unavailable,
    /// The hub did not answer in time.
    Timeout,
    /// Any other failure to send the request or read the answer.
    Other(String),
}

/// The path a node sends its [`NodeAdmissionRequest`]s to the hub on, under the node's
/// own authenticated hub credential. It returns the hub's status and body unchanged.
pub trait NodeAdmissionTransport: Send + Sync {
    /// Sends `request` to the hub and returns the status and body the hub answered.
    fn admit<'a>(
        &'a self,
        request: &'a NodeAdmissionRequest,
    ) -> BoxFut<'a, Result<(StatusCode, Bytes), NodeTransportError>>;
}

/// The path a node asks the hub on: `POST /api/nodes/admission`.
pub const NODE_ADMISSION_PATH: &str = "/api/nodes/admission";

/// The user and machine a hub API key belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiKeyIdentity {
    /// The user the key belongs to.
    pub user_id: String,
    /// The machine the key is bound to.
    pub machine_id: String,
}

/// A hub lookup that could not be made, so no admission is decided from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthorityUnavailable;

/// The hub's decision for a class B browser-testing credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassBLookup {
    /// Python owns class B, so the hub does not decide it.
    OwnerPython,
    /// A live session, bound to one project and one session of its user.
    Live {
        /// The user the session was minted for.
        user_id: String,
        /// The project the session is confined to.
        project_id: String,
        /// The session the capability backs.
        session_id: String,
    },
    /// Unknown, expired, revoked, or backed by a capability that is not live.
    NotLive,
}

/// The hub's lookups for the node-admission endpoint. The endpoint's rules live in the
/// family that claims the route; the authority answers each lookup and nothing else.
pub trait NodeAdmissionAuthority: Send + Sync {
    /// The identity of the hub API key whose SHA-256 is `sha256`, or `None` when no live
    /// key has it.
    fn resolve_api_key<'a>(
        &'a self,
        sha256: &'a str,
    ) -> BoxFut<'a, Result<Option<ApiKeyIdentity>, AuthorityUnavailable>>;
    /// The user of the live class A session whose token hash is `sha256`, or `None`.
    fn class_a_session<'a>(
        &'a self,
        sha256: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>>;
    /// The hub's decision for the class B credential whose token hash is `sha256`.
    fn class_b<'a>(&'a self, sha256: &'a str) -> BoxFut<'a, ClassBLookup>;
    /// Whether `project_id` names a live project.
    fn project_live<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>>;
}

/// Python's `browser_route_allowed`: whether a class B session may reach `method` `path`.
pub fn browser_route_allowed(method: &Method, path: &str) -> bool {
    if path.starts_with("/api/auth/") {
        return (*method == Method::GET && path == "/api/auth/status")
            || (*method == Method::POST && path == "/api/auth/logout");
    }
    if path == "/api/users" || path.starts_with("/api/users/") {
        return false;
    }
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}
