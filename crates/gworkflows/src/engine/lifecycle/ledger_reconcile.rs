//! The after-tool ledger reconcile (hooks.py:714-737, ledger_reconcile.py:51-140): after the
//! session's own git activity, one exact-path status over the admitted checkout's ledger paths
//! releases those git reports clean, through the store's release owner, and both ledger keys
//! are reread from the store for the rest of the pass.
//!
//! The store owns the reconciled ledger: the pass reads the reread keys and the final merge
//! never writes them back, so a path another writer appends after the reread survives. Python
//! copies the reread values back through its end-of-hook merge (hooks.py:688, :838).

use gobby_core::tool_outcomes::hook_event_tool_outcome;
use serde_json::{Value, json};

use super::state::State;
use super::{DriverError, HookEvent, HookEventType, LifecycleContext, PassProject, PassRunner};
use crate::engine::CleanLedgerRelease;
use crate::engine::facts::clean_ledger_paths;
use crate::engine::native_driver::ReleaseError;
use crate::engine::observers::{commit_link_succeeded, shell_command};
use crate::normalize::pyre::{py_isspace, py_word_char};

const DIRTY_FILES: &str = "session_dirty_files";
const DIRTY_CHECKOUTS: &str = "session_dirty_file_checkouts";

/// Reconcile the ledger in `state` against git. A release or reread failure fails the event, as
/// Python's raise does (hooks.py:866); an unavailable status releases nothing.
pub(super) async fn reconcile(
    context: &LifecycleContext<'_>,
    pass: &mut dyn PassRunner,
    state: &mut State,
) -> Result<(), DriverError> {
    let event = context.event;
    let Some(session_id) = context.session_id else {
        return Ok(());
    };
    if event.event_type != HookEventType::AfterTool
        || !matches!(context.project, PassProject::Project(_))
    {
        return Ok(());
    }
    let Some((reads, project_path)) = pass.reconcile_reads() else {
        return Ok(());
    };
    if !git_activity_detected(event)? {
        return Ok(());
    }
    let Some(paths) = clean_ledger_paths(reads, &state.vars, project_path).await else {
        tracing::warn!(
            %session_id,
            project_path,
            "Edit ledger reconcile skipped; git status unavailable"
        );
        return Ok(());
    };
    if paths.is_empty() {
        return Ok(());
    }
    let release = CleanLedgerRelease {
        owner_session_id: session_id.to_string(),
        checkout_root: project_path.to_owned(),
        paths,
    };
    pass.release_clean_ledger(std::slice::from_ref(&release))
        .await
        .map_err(|error| match error {
            ReleaseError::TimedOut => DriverError::DeadlineExceeded,
            ReleaseError::Database => DriverError::SeamUnavailable,
        })?;
    let stored = pass
        .reload_variables(session_id)
        .await
        .map_err(|error| match error {
            DriverError::DeadlineExceeded => error,
            _ => DriverError::SeamUnavailable,
        })?;
    for (key, absent) in [(DIRTY_FILES, json!([])), (DIRTY_CHECKOUTS, json!({}))] {
        state.eager.remove(key);
        let value = stored.get(key).cloned().unwrap_or(absent);
        state.vars.insert(key.to_owned(), value);
    }
    Ok(())
}

/// `git_activity_detected` (ledger_reconcile.py:51-58): a git invocation that is not a stash
/// and did not fail, or else a successful commit link. A malformed commit-link input raises in
/// Python outside the observer guard.
/// Whether an after-tool delivery needs to inspect the checkout for clean ledger paths.
pub fn git_activity_detected(event: &HookEvent) -> Result<bool, DriverError> {
    let command = shell_command(&event.data);
    if git_invocations(command).next().is_none() {
        return commit_link_succeeded(event).map_err(|_| DriverError::InputUnavailable);
    }
    if git_invocations(command).any(is_stash) {
        return Ok(false);
    }
    let outcome = hook_event_tool_outcome(
        &Value::Object(event.data.clone()),
        &Value::Object(event.metadata.clone()),
    );
    Ok(outcome.succeeded() != Some(false))
}

/// The text after each `(?:^|[\s;&|(`])git\b` match.
fn git_invocations(command: &str) -> impl Iterator<Item = &str> {
    command.match_indices("git").filter_map(move |(at, _)| {
        let rest = &command[at + 3..];
        let opens = command[..at]
            .chars()
            .next_back()
            .is_none_or(|before| py_isspace(before) || ";&|(`".contains(before));
        (opens && rest.chars().next().is_none_or(|after| !py_word_char(after))).then_some(rest)
    })
}

/// `git\s+stash\b`, given the text after `git`.
fn is_stash(rest: &str) -> bool {
    let spaced = rest.trim_start_matches(py_isspace);
    spaced.len() < rest.len()
        && spaced
            .strip_prefix("stash")
            .is_some_and(|after| after.chars().next().is_none_or(|next| !py_word_char(next)))
}
