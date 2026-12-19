//! The outbound attachment surface of `gobby-communications`: a port of Python's
//! `send_attachment` (`src/gobby/mcp_proxy/tools/communications.py`), its
//! `send_operator_attachment` (`src/gobby/mcp_proxy/tools/communications_reports.py`) and the
//! `POST /api/comms/attachment` route (`src/gobby/servers/routes/communications.py`).
//!
//! Python's communications manager owns every adapter connection, the outbound rows, the
//! per-platform size limits, the rate limiter and the `comms.attachment_sent` event until
//! COMMS-2 activates, so the send itself goes through [`AttachmentSend`], a seam nothing
//! implements yet. The tools ([`tools::SendAttachmentTools`]) and the route
//! ([`http::attachment_router`]) are dormant: no registry builds the tools and the family does
//! not mount the route.
//!
//! What this module owns natively is everything Python decides before the manager runs: the
//! path a caller names, resolved as Python resolves it and confined to the project checkout,
//! the project's registered worktrees on this machine and the caller's own agent workspace
//! ([`roots`]); the calling session the send is bound to; the content type; and the operator
//! gate ([`operator`]).

pub mod http;
pub mod operator;
pub mod roots;
pub mod tools;

use std::path::{Path, PathBuf};

use gobby_core::family::ConfigEpoch;
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

pub use crate::send::SendError;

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

/// The text RED stubs answer. GREEN removes it.
pub(crate) const NOT_IMPLEMENTED: &str = "not implemented";

/// One attachment send, as Python's `CommunicationsManager.send_attachment` takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachmentSendRequest {
    pub channel_name: String,
    /// The admitted file: fully resolved, inside a confinement root.
    pub file: PathBuf,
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

/// The owner of attachment sends. Nothing implements it yet.
pub trait AttachmentSend: Send + Sync {
    fn send_attachment<'a>(&'a self, request: &'a AttachmentSendRequest) -> AttachmentCall<'a>;
}

/// Why a caller-named path is not admitted, in Python's check order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathRefusal {
    /// Resolution failed: the [`caller_failure_text`], e.g.
    /// `[Errno 2] No such file or directory: '/corpus-missing'`.
    Invalid(String),
    /// The resolved path is not a regular file.
    NotAFile,
    /// The call's project has no checkout on this machine.
    WorkspaceUnavailable,
    /// The resolved path lies under no confinement root.
    OutsideWorkspace,
    /// A root lookup failed; answered with [`WORKSPACE_STORE_UNAVAILABLE`].
    Store,
}

impl PathRefusal {
    /// The tool's error text for this refusal of `file_path`, the caller's own argument.
    pub fn error_text(&self, file_path: &str) -> String {
        let _ = file_path;
        NOT_IMPLEMENTED.to_owned()
    }
}

/// The route's content cap in UTF-8 bytes: the active value of [`ATTACHMENT_CAP_KEY`], else
/// the contract default. `None` when neither is a positive integer.
pub fn attachment_cap(epoch: &ConfigEpoch) -> Option<u64> {
    let _ = epoch;
    None
}

/// Python's `mimetypes.guess_type(name)[0] or "application/octet-stream"`.
pub fn guess_content_type(name: &str) -> &'static str {
    let _ = name;
    ""
}

/// Python's `Path(file_path).expanduser().absolute()`: the path normalized as `PurePosixPath`
/// normalizes it (repeated separators and `.` components dropped, `..` kept), a leading `~`
/// expanded with `home`, and a relative path joined onto `cwd`.
pub fn expand_requested(file_path: &str, cwd: &Path, home: Option<&Path>) -> PathBuf {
    let _ = (file_path, cwd, home);
    PathBuf::new()
}

/// Why strict resolution failed: the OS error and where. `depth` counts the `Normal`
/// components of the requested path through the one whose resolution failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveFailure {
    pub errno: i32,
    /// The C library's message for `errno`, as Python's `OSError.strerror` gives it.
    pub strerror: String,
    pub depth: usize,
}

/// Python's `Path.resolve(strict=True)` of an absolute path: every symlink followed. A failed
/// component answers its [`ResolveFailure`], which names no path: the public text is built
/// from the caller's own text by [`caller_failure_text`].
pub fn resolve_strict(requested: &Path) -> Result<PathBuf, ResolveFailure> {
    let _ = requested;
    Err(ResolveFailure {
        errno: 0,
        strerror: NOT_IMPLEMENTED.to_owned(),
        depth: 0,
    })
}

/// The OSError text the tool answers for a failed resolution (named divergence D9):
/// `[Errno N] <strerror>: <repr>`, where the path is the caller's own `file_path` normalized as
/// `PurePosixPath` normalizes it (repeated separators and `.` dropped, `..` kept, a leading `~`
/// and a relative path kept as written), cut after the caller component at which resolution
/// failed. A failure in the base (the working directory or home) before any caller component
/// names the caller's whole normalized text. It never names a resolved, cwd-joined or
/// symlink-target path. `repr` quoting is Python's: single quotes, or double quotes when the
/// text contains `'` and no `"`. For an absolute caller path without symlinks this is
/// Python's own text.
pub fn caller_failure_text(file_path: &str, requested: &Path, failure: &ResolveFailure) -> String {
    let _ = (file_path, requested, failure);
    NOT_IMPLEMENTED.to_owned()
}

/// Python's `_is_within`: whether `resolved` lies under `root` once `root` resolves strictly.
/// A root that does not resolve contains nothing.
pub fn within(resolved: &Path, root: &Path) -> bool {
    let _ = (resolved, root);
    false
}

/// Python's `_outbound_session_id`: the calling session from `context`, which an explicit
/// `requested` reference must resolve to (in the call's project), or the tool's refusal: a
/// `ValueError` answer with `error_type`.
pub async fn outbound_session(
    pool: &Pool,
    context: &ToolContext,
    requested: Option<&str>,
) -> Result<Option<String>, Value> {
    let _ = (pool, context, requested);
    Err(json!({"success": false, "error": NOT_IMPLEMENTED}))
}
