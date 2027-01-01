//! Facts read by the native rule engine.

use std::collections::BTreeSet;

use gobby_runtime::classifier::shlex::shell_command_segments;
use serde_json::{Map, Value};

use super::lifecycle::truthy;
use super::observers::{Read, normalize_task_edited_path, shell_command, task_edited_files};
use crate::normalize::words::{possible_rtk_git, rtk_git};
use crate::normalize::{is_shell_tool, tool_input_error};

pub(super) mod reads;
use reads::FactReads;

pub(super) fn task_edited_file_set(
    variables: &Map<String, Value>,
    task_id: Option<&str>,
) -> BTreeSet<String> {
    task_edit_paths(variables, task_id)
        .into_iter()
        .filter_map(|path| match path {
            Value::String(path) => Some(path),
            _ => None,
        })
        .collect()
}

pub(super) fn target_task_has_edits(variables: &Map<String, Value>, task_id: Option<&str>) -> bool {
    !task_edit_paths(variables, task_id).is_empty()
}

pub(super) fn session_dirty_file_set(variables: &Map<String, Value>) -> BTreeSet<String> {
    variables
        .get("session_dirty_files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(normalize_task_edited_path)
        .collect()
}

fn task_edit_paths(variables: &Map<String, Value>, task_id: Option<&str>) -> Vec<Value> {
    match task_id
        .filter(|task_id| !task_id.is_empty())
        .and_then(|task_id| task_edited_files(variables).remove(task_id))
    {
        Some(Value::Array(paths)) => paths,
        _ => Vec::new(),
    }
}

pub(super) async fn session_dirty_file_set_for_checkout(
    reads: &dyn FactReads,
    variables: &Map<String, Value>,
    project_path: &str,
) -> Option<BTreeSet<String>> {
    if variables
        .get("session_dirty_file_checkouts")
        .and_then(Value::as_object)
        .is_none_or(Map::is_empty)
    {
        return Some(session_dirty_file_set(variables));
    }
    let root = match reads.checkout_root(project_path).await {
        Read::Available(root) => Some(root),
        Read::Missing => None,
        Read::Unavailable => return None,
    };
    Some(session_dirty_file_set_for_resolved_checkout(
        variables,
        root.as_deref(),
    ))
}

/// ledger_reconcile.py:102-123: the session's ledger paths `project_path` can verify that one
/// exact-path status reports clean, a directory entry staying while it covers a dirty child.
/// None when the status is unavailable.
pub(super) async fn clean_ledger_paths(
    reads: &dyn FactReads,
    variables: &Map<String, Value>,
    project_path: &str,
) -> Option<BTreeSet<String>> {
    let root = super::observers::normalize_task_checkout_root(project_path);
    let mut candidates = session_dirty_file_set_for_resolved_checkout(variables, root.as_deref());
    if candidates.is_empty() {
        return Some(candidates);
    }
    let dirty = ownership_evidence::dirty_paths(reads, project_path, &candidates)
        .await
        .ok()?;
    candidates.retain(|path| {
        !dirty
            .iter()
            .any(|dirty| ownership_evidence::covers(path, dirty))
    });
    Some(candidates)
}

fn session_dirty_file_set_for_resolved_checkout(
    variables: &Map<String, Value>,
    root: Option<&str>,
) -> BTreeSet<String> {
    let mut dirty = session_dirty_file_set(variables);
    let Some(checkouts) = variables
        .get("session_dirty_file_checkouts")
        .and_then(Value::as_object)
        .filter(|checkouts| !checkouts.is_empty())
    else {
        return dirty;
    };
    let mut visible = BTreeSet::new();
    let mut recorded_elsewhere = BTreeSet::new();
    for (checkout, paths) in checkouts {
        let Some(paths) = paths.as_array() else {
            continue;
        };
        let normalized = paths.iter().filter_map(normalize_task_edited_path);
        if root == Some(checkout.as_str()) {
            visible.extend(normalized);
        } else {
            recorded_elsewhere.extend(normalized);
        }
    }
    dirty.retain(|path| visible.contains(path) || !recorded_elsewhere.contains(path));
    dirty
}

pub(super) async fn is_foreign_landing_merge(
    reads: &dyn FactReads,
    command: &Value,
    session_id: &str,
    project_id: &str,
) -> bool {
    let Some(branch) = merge_branch_name(command) else {
        return false;
    };
    let candidates = std::iter::once(branch.as_str()).chain(branch.strip_prefix("refs/heads/"));
    for candidate in candidates {
        let owner = match reads.worktree_branch_owner(project_id, candidate).await {
            Read::Missing => reads.clone_branch_owner(project_id, candidate).await,
            result => result,
        };
        match owner {
            Read::Available(owner) => {
                return owner.is_some_and(|owner| !owner.is_empty() && owner != session_id);
            }
            Read::Missing => {}
            Read::Unavailable => return false,
        }
    }
    false
}

fn merge_branch_name(command: &Value) -> Option<String> {
    let command = command
        .as_str()
        .filter(|command| !command.trim().is_empty())?;
    let segments = shell_command_segments(command);
    // Git behind an unknown rtk option may be a second operation, so nothing is proven.
    if segments.iter().any(|segment| {
        let words = after_prefix_words(segment);
        rtk_git(words).is_none() && !possible_rtk_git(words).is_empty()
    }) {
        return None;
    }
    let mut review_gated = segments
        .iter()
        .filter_map(|segment| git_subcommand(segment))
        .filter(|(subcommand, _)| {
            matches!(*subcommand, "commit" | "merge" | "cherry-pick" | "revert")
        });
    let ("merge", args) = review_gated.next()? else {
        return None;
    };
    if review_gated.next().is_some() {
        return None;
    }
    merge_head(args).map(str::to_owned)
}

const GIT_GLOBAL_VALUE_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
];
const GIT_GLOBAL_FLAGS: &[&str] = &[
    "--no-pager",
    "--paginate",
    "-p",
    "--bare",
    "--literal-pathspecs",
    "--no-optional-locks",
];
const MERGE_VALUE_OPTIONS: &[&str] = &[
    "-m",
    "--message",
    "-s",
    "--strategy",
    "-X",
    "--strategy-option",
    "--cleanup",
    "--into-name",
];

fn after_prefix_words(tokens: &[String]) -> &[String] {
    let prefix_count = tokens
        .iter()
        .take_while(|token| {
            is_env_assignment(token)
                || matches!(token.as_str(), "sudo" | "command" | "do" | "then" | "else")
        })
        .count();
    &tokens[prefix_count..]
}

fn git_subcommand(tokens: &[String]) -> Option<(&str, &[String])> {
    let words = after_prefix_words(tokens);
    let (program, mut args) = rtk_git(words).unwrap_or(words).split_first()?;
    if program.rsplit('/').next() != Some("git") {
        return None;
    }
    while let Some((option, rest)) = args.split_first() {
        if GIT_GLOBAL_VALUE_OPTIONS.contains(&option.as_str()) {
            args = rest.get(1..)?;
        } else if GIT_GLOBAL_FLAGS.contains(&option.as_str())
            || option
                .split_once('=')
                .is_some_and(|(name, _)| GIT_GLOBAL_VALUE_OPTIONS.contains(&name))
        {
            args = rest;
        } else {
            return Some((option, rest));
        }
    }
    None
}

fn is_env_assignment(word: &str) -> bool {
    let Some((key, value)) = word.split_once('=') else {
        return false;
    };
    let mut key = key.bytes();
    key.next().is_some_and(|first| first == b'_' || first.is_ascii_alphabetic())
        && key.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
        // Python's non-DOTALL .* followed by $ permits one final newline.
        && !value.strip_suffix('\n').unwrap_or(value).contains('\n')
}

fn merge_head(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    let mut head = None;
    let mut end_of_options = false;
    while let Some(token) = args.next().map(String::as_str) {
        if !end_of_options {
            match token {
                "--" => {
                    end_of_options = true;
                    continue;
                }
                "--abort" | "--continue" | "--quit" => return None,
                token if MERGE_VALUE_OPTIONS.contains(&token) => {
                    args.next()?;
                    continue;
                }
                token if token.starts_with('-') => continue,
                _ => {}
            }
        }
        if head.replace(token).is_some() {
            return None;
        }
    }
    head
}

/// What both before-tool ownership facts read once Python's gates pass (hooks.py:586-618).
pub(super) struct OwnershipInput<'a> {
    pub(super) session_id: &'a str,
    pub(super) project_id: &'a str,
    pub(super) project_path: &'a str,
    /// `effective_tool_cwd(event.cwd, data)`, resolved by the host.
    pub(super) cwd: Option<&'a str>,
    /// `tool_execution_id` (events.py:193-196).
    pub(super) execution_id: Option<&'a str>,
    pub(super) data: &'a Map<String, Value>,
    pub(super) variables: &'a Map<String, Value>,
}

/// Both facts, and the clean-ledger releases their inspections found, staged-commit's first.
pub(super) struct OwnershipFacts {
    pub(super) staged_commit: String,
    pub(super) dirty_edit: String,
    pub(super) releases: Vec<reads::CleanLedgerRelease>,
}

pub(super) fn is_shell_call(data: &Map<String, Value>) -> bool {
    data.get("tool_name")
        .and_then(Value::as_str)
        .is_some_and(is_shell_tool)
}

pub(super) fn is_named_write(data: &Map<String, Value>) -> bool {
    data.get("canonical_tool_kind").and_then(Value::as_str) == Some("write")
        && (truthy(data.get("canonical_file_paths")) || truthy(data.get("canonical_file_path")))
}

/// hooks.py:596-618: staged-commit on every gated event, then dirty-edit only for a write
/// that names canonical paths; otherwise dirty-edit keeps Python's "".
pub(super) async fn ownership_facts(
    reads: &dyn FactReads,
    input: OwnershipInput<'_>,
) -> OwnershipFacts {
    let data = input.data;
    let shell_tool = is_shell_call(data);
    let staged = foreign_staged_commit::foreign_staged_commit_conflict(
        reads,
        foreign_staged_commit::StagedCommitInput {
            shell_tool,
            undecodable_input: tool_input_error(data).is_some(),
            command: shell_command(data),
            cwd: input.cwd,
            project_path: input.project_path,
            session_id: input.session_id,
            variables: Some(input.variables),
        },
    )
    .await;
    let dirty = foreign_dirty_edit::foreign_dirty_edit_conflict(
        reads,
        foreign_dirty_edit::DirtyEditInput {
            write_tool: is_named_write(data),
            shell_tool,
            cwd: input.cwd,
            session_id: input.session_id,
            project_id: input.project_id,
            execution_id: input.execution_id,
            paths: data,
            variables: Some(input.variables),
        },
    )
    .await;
    let mut releases = staged.releases;
    releases.extend(dirty.releases);
    OwnershipFacts {
        staged_commit: staged.reason,
        dirty_edit: dirty.reason,
        releases,
    }
}

mod checkout_changes;
pub use checkout_changes::{CheckoutChanges, git_changed_paths, git_conflicted_paths};
#[cfg(test)]
mod checkout_landing_tests;
pub(super) mod commit_review;
mod commit_scope;
#[cfg(test)]
mod edit_ledger_tests;
mod foreign_dirty_edit;
mod foreign_staged_commit;
#[cfg(test)]
mod ledger_release_tests;
mod ownership_evidence;
pub use ownership_evidence::read_status_paths;
pub(super) mod stop_analysis;
mod stop_foreign_paths;
mod stop_validation_config;
pub(super) use stop_validation_config::resolve_rule_validation_config;
pub(super) mod stop_wait;
pub(super) mod unclaimed_found_work;
mod validation_cover;
mod validation_evidence;
mod validation_failures;
