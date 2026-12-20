//! Prepare an admitted event and read its checkout facts within the hook deadline.

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use gobby_core::git_child::{GitChildError, GitExit, GitOutput};
use serde_json::Value;
use uuid::Uuid;

use super::{DeliveryNode, DriverError};
use crate::event::HookEvent;
use crate::normalize::normalize_tool_fields;
use crate::seams::{CheckoutReadError, CheckoutReads};

/// The event metadata key rule conditions read the session id from.
const PLATFORM_SESSION_ID: &str = "_platform_session_id";

/// The copy of the event that observers, enforcement and the pass read (workflows/hooks.py:316-325,
/// core.py:259-278). The verified session id replaces any id that came with the event, and a
/// resolved project path replaces the metadata's (hook_project_path.py:62-63).
pub(super) fn prepare_event(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
    session_id: Option<Uuid>,
    can_rewrite_input: bool,
    project_path: Option<String>,
) -> Result<HookEvent, DriverError> {
    let mut prepared = event.clone();
    if let Some(path) = project_path {
        prepared
            .metadata
            .insert("project_path".into(), Value::String(path));
    }
    prepared
        .data
        .entry("cwd")
        .or_insert_with(|| event.cwd.clone().map_or(Value::Null, Value::String));
    if let Some(Value::String(path)) = prepared.metadata.get("project_path")
        && !path.is_empty()
    {
        prepared
            .data
            .entry("project_path")
            .or_insert_with(|| Value::String(path.clone()));
    }
    normalize_tool_fields(checkout, &mut prepared.data, can_rewrite_input)
        .map_err(|_| DriverError::InputUnavailable)?;
    match session_id {
        Some(id) => prepared
            .metadata
            .insert(PLATFORM_SESSION_ID.into(), Value::String(id.to_string())),
        None => prepared.metadata.remove(PLATFORM_SESSION_ID),
    };
    Ok(prepared)
}

pub(super) fn checkout_revision(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    cwd: &Path,
    revision: &str,
    deadline: Instant,
) -> Option<String> {
    let output = checkout_git(
        checkout,
        cwd,
        ["rev-parse", "--verify", "-q", revision],
        deadline,
    )?;
    let oid = std::str::from_utf8(&output).ok()?.trim();
    (matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| oid.to_owned())
}

pub(super) fn checkout_git<const N: usize>(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    cwd: &Path,
    args: [&str; N],
    deadline: Instant,
) -> Option<Vec<u8>> {
    checkout_output(deadline, |timeout| {
        checkout.run_git(cwd, &args.map(OsString::from), None, timeout)
    })
}

/// The output of one successful Git read, within `deadline` and five seconds.
pub(super) fn checkout_output(
    deadline: Instant,
    read: impl FnOnce(Duration) -> Result<Result<GitOutput, GitChildError>, CheckoutReadError>,
) -> Option<Vec<u8>> {
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(5));
    if timeout.as_millis() == 0 {
        return None;
    }
    let output = read(timeout).ok()?.ok()?;
    (output.status == GitExit::Code(0)).then_some(output.stdout)
}
