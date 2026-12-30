use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::route_family::BoxFut;
use gobby_runtime::classifier::ValidationDetectionConfig;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::CheckoutChanges;
use crate::engine::observers::Read;
use crate::evidence::{TranscriptEvidenceReads, TranscriptScope};
use crate::seams::PathKind;

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub struct ForeignPathOwner {
    pub path: String,
    pub session_ref: String,
    pub task_ref: String,
    pub owner_session_id: String,
    pub owner_task_id: Option<String>,
    pub ledger_task_id: Option<String>,
    pub edited_at: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub struct CleanLedgerRelease {
    pub owner_session_id: String,
    pub checkout_root: String,
    pub paths: BTreeSet<String>,
}

#[derive(Debug)]
pub enum OwnershipReadError {
    TimedOut,
    Database,
    Unavailable(String),
}

impl fmt::Display for OwnershipReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TimedOut => "workflow evaluation timeout",
            Self::Database => "database ownership inspection failed",
            Self::Unavailable(detail) => detail,
        })
    }
}

impl std::error::Error for OwnershipReadError {}

pub type PathOwners = BTreeMap<String, Vec<ForeignPathOwner>>;

/// Current claim IDs and paths carried by those claims in the requested checkout.
#[derive(Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub struct ClaimedTaskCarriers {
    pub task_ids: BTreeSet<String>,
    pub paths: BTreeSet<String>,
}

/// An unclaimed task candidate returned by the found-work query.
#[derive(Debug)]
pub struct UnclaimedFoundWorkRow {
    pub seq_num: Option<i64>,
    pub labels: Value,
}

/// Stored text fallback for a stop event without assistant text.
#[derive(Debug)]
pub struct FoundWorkAssistantRow {
    pub last_assistant_content: Option<String>,
    pub handoff_markdown: Option<String>,
}

/// A linked task's close and labeled-deferral evidence.
#[derive(Debug)]
pub struct FoundWorkLinkedTask {
    pub created_in_session_id: Option<String>,
    pub closed_in_session_id: Option<String>,
    pub closed_at: Option<OffsetDateTime>,
    pub labels: Vec<String>,
    pub action: String,
    pub link_created_at: Option<OffsetDateTime>,
    pub created_at: Option<OffsetDateTime>,
    pub title: String,
    pub description: Option<String>,
    pub delegated_to_session_id: Option<String>,
}

/// A session row admitted for stop transcript evidence.
#[derive(Debug)]
pub struct StopSessionRow {
    pub project_id: Option<String>,
    pub created_at: OffsetDateTime,
}

/// External reads used to assemble rule facts.
pub trait FactReads: Send + Sync {
    /// Missing means no absolute checkout root; Unavailable means resolution failed.
    fn checkout_root<'a>(&'a self, raw: &'a str) -> BoxFut<'a, Read<String>>;

    /// Missing means no managed worktree row; Unavailable means its lookup failed.
    fn worktree_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>>;

    /// Missing means no managed clone row; Unavailable means its lookup failed.
    fn clone_branch_owner<'a>(
        &'a self,
        project_id: &'a str,
        branch: &'a str,
    ) -> BoxFut<'a, Read<Option<String>>>;

    /// Ok contains every completed Git run, whatever its exit status.
    /// Map an unreachable node or a cwd that is not a directory to SpawnFailed.
    fn git<'a>(
        &'a self,
        cwd: &'a str,
        args: &'a [&'a str],
        timeout: Duration,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>>;

    /// The files that changed in the checkout holding `cwd`, with the outcomes of `git` and a
    /// limit of ten seconds. A checkout that cannot be read is never an empty success.
    fn changed_paths<'a>(
        &'a self,
        cwd: &'a str,
        changes: CheckoutChanges<'a>,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>>;

    /// The NUL-terminated names of the paths a Git operation left conflicted in the checkout at
    /// `root`, with the outcomes and the limit of `changed_paths`.
    fn conflicted_paths<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<GitOutput, GitChildError>>;

    /// Missing means no registered target. Unavailable means its lookup failed.
    fn main_checkout_target<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Read<(String, String)>>;

    /// Missing means no usable session definition. Unavailable means its lookup failed.
    fn session_has_capability<'a>(
        &'a self,
        session_id: &'a str,
        capability: &'a str,
    ) -> BoxFut<'a, Read<bool>>;

    /// Available includes zero when the session has no active coordination holds.
    /// Unavailable means the lookup failed and counts as no wait.
    fn active_coordination_wait_count<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<u64>>;

    /// True when this session has a durable subscription to an active or recoverable run.
    /// Unavailable means the lookup failed and counts as no wait.
    fn has_active_agent_wait<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>>;

    /// True when each task has an active external blocker or a documented escalation.
    /// The host resolves short refs, including bare numbers and `#N` when unique across projects.
    /// Unavailable means the lookup failed and counts as no wait.
    fn all_tasks_have_durable_stop_wait<'a>(
        &'a self,
        task_ids: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>>;

    /// Ok contains one kind per input path in order. Missing proves no entry exists.
    /// A dangling symlink is Other. Outside means outside the admitted scope.
    /// Return Err when the admitted origin cannot prove the path kind.
    fn path_kinds<'a>(
        &'a self,
        cwd: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Result<Vec<PathKind>, OwnershipReadError>>;

    /// Ok contains the live foreign owners for the checkout and requested paths.
    /// An empty map proves no matches. Err means ownership could not be inspected.
    fn live_path_owners<'a>(
        &'a self,
        root: &'a str,
        exclude_session_id: &'a str,
        paths: Option<&'a BTreeSet<String>>,
    ) -> BoxFut<'a, Result<PathOwners, OwnershipReadError>>;

    /// Ok(Some(identity)) identifies the observed Git operation; Ok(None) proves
    /// there is no active operation marker. Err means the host could not verify it.
    fn operation_identity<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, OwnershipReadError>>;

    /// Available(Some(hash)) proves a complete fingerprint; Available(None) proves
    /// the path is absent. Missing supplies no verified fingerprint.
    /// Report a truncated or unreadable file as Unavailable. Never hash a prefix.
    fn file_fingerprints<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, BTreeMap<String, Read<Option<String>>>>;

    /// Ok(Some((root, relative_path))) identifies an admitted edit target.
    /// Ok(None) proves that the path has no admitted checkout. Err means the host could not prove it.
    fn resolve_edit_target<'a>(
        &'a self,
        raw: &'a str,
        cwd: Option<&'a str>,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<(String, String)>, OwnershipReadError>>;

    /// A target whose Git backing cannot be ruled out is in the returned set.
    fn git_backed_targets<'a>(
        &'a self,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<BTreeSet<String>, OwnershipReadError>>;

    /// Empty sets mean a completed read that found none. Err means the read was not served.
    fn claimed_task_carriers<'a>(
        &'a self,
        session_id: &'a str,
        root: &'a str,
        paths: &'a BTreeSet<String>,
    ) -> BoxFut<'a, Result<ClaimedTaskCarriers, OwnershipReadError>>;

    /// Available(false) proves that no other call is in flight. The current execution is excluded.
    fn has_calls_in_flight<'a>(
        &'a self,
        root: &'a str,
        current_execution_id: Option<&'a str>,
    ) -> BoxFut<'a, Read<bool>>;

    /// Returns candidate rows in numeric sequence order. Available(empty) proves no matches.
    /// Unavailable means the query could not be completed.
    fn unclaimed_found_work_candidates<'a>(
        &'a self,
        session_id: &'a str,
        armed_after: OffsetDateTime,
    ) -> BoxFut<'a, Read<Vec<UnclaimedFoundWorkRow>>>;

    /// Missing means the session row was absent. Unavailable means the read failed.
    fn found_work_assistant_row<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<FoundWorkAssistantRow>>;

    /// Available(empty) proves that a completed link read found no tasks.
    fn found_work_linked_tasks<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<Vec<FoundWorkLinkedTask>>>;

    /// Project identity and creation time from the admitted stop session row.
    fn found_work_stop_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<StopSessionRow>>;

    /// The host's typed validation settings with daemon defaults applied.
    fn found_work_validation_settings(&self) -> BoxFut<'_, Read<ValidationDetectionConfig>>;

    /// Missing means the validation defaults apply: the metadata is absent or cannot be used.
    /// Unavailable means the read got no trusted answer.
    fn found_work_project_metadata<'a>(
        &'a self,
        project_path: &'a str,
    ) -> BoxFut<'a, Read<Map<String, Value>>>;

    /// An owned reader and scope from the same admitted session and origin.
    fn found_work_transcript<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFut<'a, Read<(TranscriptScope, Box<dyn TranscriptEvidenceReads + Send>)>>;

    /// Available carries the host confirmation verdict. Missing and Unavailable carry no verdict.
    fn confirm_found_work_shirk<'a>(
        &'a self,
        message: &'a str,
        user_prompt: &'a str,
    ) -> BoxFut<'a, Read<bool>>;

    /// Available reports membership in the live session statuses. Missing means no row.
    /// Unavailable means liveness could not be read.
    fn found_work_session_live<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Read<bool>>;

    /// True when every path resolves to temporary agent scratch outside the project checkout.
    /// Resolve candidate paths, the project and temp roots on the same admitted origin.
    /// Missing or Unavailable supplies no proof of scratch-only scope.
    fn found_work_scratchpad_scope<'a>(
        &'a self,
        project_path: Option<&'a str>,
        paths: &'a [&'a str],
    ) -> BoxFut<'a, Read<bool>>;
}
