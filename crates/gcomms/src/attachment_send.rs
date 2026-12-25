//! The outbound attachment surface of `gobby-communications`: a port of Python's
//! `send_attachment` (`src/gobby/mcp_proxy/tools/communications.py`), its
//! `send_operator_attachment` (`src/gobby/mcp_proxy/tools/communications_reports.py`) and the
//! `POST /api/comms/attachment` route (`src/gobby/servers/routes/communications.py`).
//!
//! Python's communications manager owns every adapter connection, the outbound rows, the
//! per-platform size limits, the rate limiter and the `comms.attachment_sent` event until
//! COMMS-2 activates, so the send itself goes through [`AttachmentSend`], a seam the daemon's
//! native delivery implements, over admitted bytes only. The tools
//! ([`tools::SendAttachmentTools`]) and the route
//! ([`http::attachment_router`]) are dormant: no registry builds the tools and the family does
//! not mount the route.
//!
//! What this module owns natively is everything Python decides before the manager runs: the
//! path a caller names, resolved as Python resolves it ([`expand_requested`],
//! [`resolve_strict`]) and confined to the project checkout, the project's registered
//! worktrees on this machine and the caller's own agent workspace ([`roots`]); the calling
//! session the send is bound to ([`outbound_session`]); the content type
//! ([`guess_content_type`]); and the operator gate ([`operator`]).

pub mod http;
mod mime;
pub mod operator;
mod paths;
pub mod roots;
pub mod tools;

use gobby_core::config::exact_key_default;
use gobby_core::family::ConfigEpoch;
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::session_ref::{SessionRefError, resolve_reference};
use serde_json::{Map, Value, json};

pub use crate::send::SendError;
pub use paths::{ResolveFailure, expand_requested, failure_text, resolve_strict, within};

/// The config key the route's content cap is read from. Its default comes from the runtime
/// config contract (`CommunicationsConfig.attachment_max_bytes`), never from a Rust literal.
pub const ATTACHMENT_CAP_KEY: &str = "communications.attachment_max_bytes";

/// Python's answer when no communications manager serves the send: the route's 503 detail,
/// and the tools' error when the seam reports [`SendError::Unavailable`].
pub const MANAGER_UNAVAILABLE: &str = "Communications manager not available";

/// The answer to a send whose outcome the seam could not learn ([`SendError::Unknown`]).
/// Python has no such outcome; the text is fixed so no transport detail reaches the caller.
pub const OUTCOME_UNKNOWN: &str = "Attachment delivery outcome is unknown";

/// Python's `_outbound_session_id` refusal (#24193): an explicit `session_id` that is not the
/// authenticated caller, or one given by a call with no calling session.
pub const SESSION_MISMATCH: &str =
    "Outbound session_id must identify the authenticated calling session";

/// The answer to a path admission whose checkout, worktree or workspace lookup failed. Fixed
/// text: a store error's own text can carry driver detail, so it is never answered.
pub const WORKSPACE_STORE_UNAVAILABLE: &str = "Attachment workspace storage is unavailable";

/// The answer to a session reference whose lookup failed. Fixed text, for the same reason.
pub const SESSION_STORE_UNAVAILABLE: &str = "Session reference storage is unavailable";

/// The public refusal for an attachment that is not delivered, and the tools' answer when the
/// send owner reports no cap ([`AttachmentSend::max_bytes`]). Fixed text, so no path, digest
/// or provider detail reaches the caller.
pub const ATTACHMENT_UNAVAILABLE: &str = "Attachment is unavailable";

/// One attachment send, as Python's `CommunicationsManager.send_attachment` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachmentSendRequest {
    pub channel_name: String,
    /// The admitted file's bytes, read once through a held handle within the cap. Nothing
    /// downstream reopens the caller's path.
    pub bytes: Vec<u8>,
    /// The admitted file's own name, which Python's manager sends when `filename` is none
    /// (`filename or file_path.name`).
    pub source_name: String,
    pub filename: Option<String>,
    pub content_type: String,
    /// The message text sent with the file (Python's `content=caption`).
    pub caption: String,
    /// The calling session the send is bound to, or none.
    pub session_id: Option<String>,
    pub metadata: Option<Map<String, Value>>,
}

/// The owner's answer to an attachment send that ran.
#[derive(Debug, Clone, PartialEq)]
pub enum AttachmentOutcome {
    /// The stored message's status is `sent`: the message and attachment rows, each as
    /// Python's `asdict` gives it.
    Sent {
        message: Map<String, Value>,
        attachment: Map<String, Value>,
    },
    /// The rows were stored but the message's status is not `sent`; `error` is the message's
    /// error.
    Failed {
        message: Map<String, Value>,
        attachment: Map<String, Value>,
        error: Option<String>,
    },
    /// The manager raised `ChannelNotFoundError`, with its text.
    NotFound(String),
    /// The manager raised another `ValueError`: its text and its class name.
    Invalid { error: String, error_type: String },
}

/// An attachment send call.
pub type AttachmentCall<'a> = BoxFut<'a, Result<AttachmentOutcome, SendError>>;

/// The owner of attachment sends. The request carries the admitted bytes, read through a held
/// handle ([`roots::open_admitted`]), so no implementer reopens a caller's path.
pub trait AttachmentSend: Send + Sync {
    fn send_attachment<'a>(&'a self, request: &'a AttachmentSendRequest) -> AttachmentCall<'a>;

    /// The most bytes one attachment may carry, read before any send; `None` when the owner
    /// has no cap, which refuses every send with [`ATTACHMENT_UNAVAILABLE`] (L14).
    fn max_bytes(&self) -> Option<u64>;
}

/// Why a caller-named path is not admitted, in Python's check order. No refusal's text names
/// any of the caller's path (L11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathRefusal {
    /// Resolution failed: the [`failure_text`], e.g. `[Errno 2] No such file or directory`.
    Invalid(String),
    /// The resolved path is not a regular file, the request names a `..` component, or the
    /// held no-follow walk of its components refused it (a symlink, a special file).
    NotAFile,
    /// The file holds more than the cap (L14); the route's own 413 text.
    TooLarge(u64),
    /// The read could not run or failed with no errno; [`ATTACHMENT_UNAVAILABLE`].
    Unavailable,
    /// The call's project has no checkout on this machine.
    WorkspaceUnavailable,
    /// The resolved path lies under no confinement root.
    OutsideWorkspace,
    /// A root lookup failed; answered with [`WORKSPACE_STORE_UNAVAILABLE`].
    Store,
}

impl PathRefusal {
    /// The tool's error text for this refusal. It echoes none of the caller's path.
    pub fn error_text(&self) -> String {
        match self {
            Self::Invalid(oserror) => format!("Invalid attachment path: {oserror}"),
            Self::NotAFile => "Attachment path is not a file".to_owned(),
            Self::TooLarge(cap) => over_cap_text(*cap),
            Self::Unavailable => ATTACHMENT_UNAVAILABLE.to_owned(),
            Self::WorkspaceUnavailable => "Attachment workspace is unavailable".to_owned(),
            Self::OutsideWorkspace => "Attachment path is outside the workspace".to_owned(),
            Self::Store => WORKSPACE_STORE_UNAVAILABLE.to_owned(),
        }
    }
}

/// The attachment cap: the active value of [`ATTACHMENT_CAP_KEY`], else the contract default.
/// `None` when neither is a positive integer.
pub fn attachment_cap(epoch: &ConfigEpoch) -> Option<u64> {
    positive_setting(epoch, ATTACHMENT_CAP_KEY)
}

/// Python's 413 detail for content over `cap`, shared by the route and the tools: the
/// configured cap only, never the content's size.
pub fn over_cap_text(cap: u64) -> String {
    format!("content exceeds {cap} bytes")
}

/// The active value of `key`, else its contract default. `None` when neither is a positive
/// integer.
pub(crate) fn positive_setting(epoch: &ConfigEpoch, key: &str) -> Option<u64> {
    let positive = |value: &Value| value.as_u64().filter(|&value| value > 0);
    epoch
        .active_values
        .get(key)
        .and_then(positive)
        .or_else(|| exact_key_default(key).and_then(positive))
}

/// Python's `mimetypes.guess_type(name)[0] or "application/octet-stream"`, over Python's
/// built-in strict tables (the system `mime.types` files Python also reads are not consulted).
pub fn guess_content_type(name: &str) -> &'static str {
    mime::guess(name).unwrap_or("application/octet-stream")
}

/// Python's `_outbound_session_id`: the calling session from `context`, which an explicit
/// `requested` reference must resolve to (in the call's project), or the tool's refusal: a
/// `ValueError` answer with `error_type`. A failed lookup answers the fixed
/// [`SESSION_STORE_UNAVAILABLE`].
pub async fn outbound_session(
    pool: &Pool,
    context: &ToolContext,
    requested: Option<&str>,
) -> Result<Option<String>, Value> {
    let caller = context.session_id.clone();
    let Some(reference) = requested else {
        return Ok(caller);
    };
    let client = pool
        .get()
        .await
        .map_err(|_| json!({"success": false, "error": SESSION_STORE_UNAVAILABLE}))?;
    match resolve_reference(&client, reference, context.project_id.as_deref()).await {
        Ok(resolved) if caller.as_deref() == Some(resolved.as_str()) => Ok(caller),
        Ok(_) => Err(value_error(SESSION_MISMATCH)),
        Err(SessionRefError::Query(_)) => {
            Err(json!({"success": false, "error": SESSION_STORE_UNAVAILABLE}))
        }
        Err(refusal) => Err(value_error(&refusal.to_string())),
    }
}

fn value_error(error: &str) -> Value {
    json!({"success": false, "error": error, "error_type": "ValueError"})
}
