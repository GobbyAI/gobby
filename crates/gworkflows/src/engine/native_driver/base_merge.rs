//! Prove a structured write or a git step belongs to a registered base merge.
//!
//! The checks read the prepared event. For a patch or a change list, every file the input names
//! must be conflicted, and a path sent beside it must be one of those files. Input that cannot
//! be read in full is refused.

use std::collections::HashSet;
use std::path::{Component, Path};
use std::time::Instant;

use gobby_core::hook_ledger::EpochScope;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::super::git_lone_command::{GitOperation, lone_git_command};
use super::{
    CheckoutReads, DeliveryNode, DriverStore, checkout_git, checkout_output, checkout_revision,
};
use crate::event::{HookEvent, HookEventType};
use crate::normalize::pyre::{py_splitlines, py_strip};
use crate::normalize::{compact_tool_name, original_tool_input_paths, tool_input_error};

/// The adapter's metadata mark for a shell call whose directory it cannot prove.
const UNPROVEN_SHELL_CWD: &str = "_native_shell_cwd_unproven";
const COMMAND_FIELDS: [&str; 3] = ["command", "cmd", "CommandLine"];
const PATCH_TEXT_FIELDS: [&str; 4] = ["patch", "content", "text", "diff"];
const PATCH_PATH_HEADERS: [&str; 4] = [
    "*** Add File: ",
    "*** Update File: ",
    "*** Delete File: ",
    "*** Move to: ",
];
const PATCH_MARKERS: [&str; 3] = ["*** Begin Patch", "*** End Patch", "*** End of File"];

/// The session asking to merge, its admitted project, and the machine its delivery came from.
#[derive(Clone, Copy)]
pub(super) struct Merger {
    pub(super) session_id: Uuid,
    pub(super) project_id: Uuid,
    pub(super) origin: EpochScope,
}

/// Called once, before the lifecycle can rewrite any part of this input.
pub(super) async fn conflicted_write(
    store: &impl DriverStore,
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
    merger: Merger,
    deadline: Instant,
) -> Option<()> {
    let data = &event.data;
    if event.event_type != HookEventType::BeforeTool
        || !matches!(
            data.get("tool_name").and_then(Value::as_str),
            Some("Edit" | "Write")
        )
        || tool_input_error(data).is_some()
    {
        return None;
    }
    let input = data.get("tool_input")?;
    let input_fields = input.as_object()?;
    if COMMAND_FIELDS
        .iter()
        .any(|key| data.contains_key(*key) || input_fields.contains_key(*key))
    {
        return None;
    }
    let targets = named_targets(event, input_fields)?;
    let mut paths = original_tool_input_paths(input).peekable();
    let cwd = Path::new(event.cwd.as_deref()?);
    if paths.peek().is_none() || !cwd.is_absolute() {
        return None;
    }
    let root = checkout.checkout_root(cwd).ok()??;
    if !root.is_absolute() {
        return None;
    }

    let branch = merge_branch(store, checkout, merger, &root, deadline).await?;
    let merge_head = checkout_revision(checkout, &root, "MERGE_HEAD", deadline)?;
    is_branch_tip(checkout, &root, &branch, &merge_head, deadline)?;

    let conflicted = conflicted_paths(checkout, &root, deadline)?;
    let mut conflicted_file =
        |path: &str| conflicted_file(checkout, &root, &conflicted, path, Some(cwd));
    let targets: HashSet<&str> = targets
        .into_iter()
        .map(&mut conflicted_file)
        .collect::<Option<_>>()?;
    paths
        .all(|path| {
            conflicted_file(path).is_some_and(|file| targets.is_empty() || targets.contains(file))
        })
        .then_some(())
}

/// Prove a shell call is one git step of a registered base merge: it starts the merge, or
/// stages, completes or aborts the one in progress. Preparation overwrites a command text sent
/// beside the input, so `sent` is the event data before it. The checkout is read only for a
/// command in the closed grammar.
pub(super) async fn git_step(
    store: &impl DriverStore,
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
    sent: &Map<String, Value>,
    merger: Merger,
    deadline: Instant,
) -> Option<()> {
    let data = &event.data;
    if event.event_type != HookEventType::BeforeTool
        || data.get("tool_name").and_then(Value::as_str) != Some("Bash")
        || tool_input_error(data).is_some()
        || event.metadata.contains_key(UNPROVEN_SHELL_CWD)
    {
        return None;
    }
    let input = data.get("tool_input")?.as_object()?;
    let command = input.get("command")?.as_str()?;
    if COMMAND_FIELDS
        .iter()
        .flat_map(|key| [sent.get(*key), input.get(*key)])
        .flatten()
        .any(|text| text.as_str() != Some(command))
    {
        return None;
    }
    let call = lone_git_command(command)?;

    let cwd = Path::new(event.cwd.as_deref()?);
    if !cwd.is_absolute() {
        return None;
    }
    let target = Path::new(call.target.unwrap_or("."));
    let mut resolve = |path: &Path| {
        checkout
            .resolve_tool_path(path.to_str()?, Some(cwd))
            .ok()
            .flatten()
    };
    // The call's own directory never selects the checkout: it must be the event's.
    if !target.is_absolute() {
        let event_directory = resolve(cwd)?;
        for key in ["workdir", "cwd", "Cwd"] {
            if let Some(directory) = input.get(key)
                && resolve(Path::new(literal_path(directory.as_str()?)?))? != event_directory
            {
                return None;
            }
        }
    }
    let anchor = resolve(&cwd.join(target))?;
    let root = checkout.checkout_root(&anchor).ok()??;
    if !root.is_absolute() {
        return None;
    }

    let branch = merge_branch(store, checkout, merger, &root, deadline).await?;
    let Some(merge_head) = checkout_revision(checkout, &root, "MERGE_HEAD", deadline) else {
        let GitOperation::Merge(reference) = call.operation else {
            return None;
        };
        // This name can stand for several commits, and a revision read answers for one.
        if reference == "FETCH_HEAD" {
            return None;
        }
        let commit = format!("{reference}^{{commit}}");
        let commit = checkout_revision(checkout, &root, &commit, deadline)?;
        is_branch_tip(checkout, &root, &branch, &commit, deadline)?;
        let changes =
            checkout_output(deadline, |timeout| checkout.tracked_changes(&root, timeout))?;
        return changes.trim_ascii().is_empty().then_some(());
    };
    is_branch_tip(checkout, &root, &branch, &merge_head, deadline)?;
    match call.operation {
        GitOperation::Merge(_) => None,
        GitOperation::MergeAbort => Some(()),
        GitOperation::MergeContinue | GitOperation::Commit => {
            let base = ["merge-base", "HEAD", &merge_head];
            let base = checkout_git(checkout, &root, base, deadline)?;
            let base = std::str::from_utf8(&base).ok()?.trim();
            // Without rename detection both paths of a rename are listed.
            let incoming = [
                "diff",
                "-z",
                "--name-only",
                "--no-renames",
                base,
                &merge_head,
            ];
            let incoming = listed_paths(checkout, &root, incoming, deadline)?;
            let staged = ["diff", "-z", "--name-only", "--no-renames", "--cached"];
            let staged = listed_paths(checkout, &root, staged, deadline)?;
            staged.is_subset(&incoming).then_some(())
        }
        GitOperation::Add(operands) => {
            let conflicted = conflicted_paths(checkout, &root, deadline)?;
            operands
                .split(' ')
                .all(|operand| {
                    anchor.join(operand).to_str().is_some_and(|path| {
                        conflicted_file(checkout, &root, &conflicted, path, None).is_some()
                    })
                })
                .then_some(())
        }
    }
}

/// The branch this session may merge into the checkout at `root`, as a revision: the one its
/// task's main checkout has checked out, which is both integration and landing target
/// (`land_commit.py:153-159`, `base_merge_commits.py:131-140`). The main checkout is read on
/// the delivering machine.
async fn merge_branch(
    store: &impl DriverStore,
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    merger: Merger,
    root: &Path,
    deadline: Instant,
) -> Option<String> {
    let Merger {
        session_id,
        project_id,
        origin,
    } = merger;
    let registered = store
        .base_merge_checkout(session_id, project_id, root, origin)
        .await?;
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let common = checkout_git(checkout, &registered, args, deadline)?;
    let common = Path::new(py_strip(std::str::from_utf8(&common).ok()?));
    let main = common.parent().filter(|_| common.is_absolute())?;
    let head = checkout_git(
        checkout,
        main,
        ["symbolic-ref", "--quiet", "HEAD"],
        deadline,
    )?;
    let head = py_strip(std::str::from_utf8(&head).ok()?);
    branch_revision(head.strip_prefix("refs/heads/")?)
}

/// The branch must resolve, and be at `commit`.
fn is_branch_tip(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    root: &Path,
    branch: &str,
    commit: &str,
    deadline: Instant,
) -> Option<()> {
    (checkout_revision(checkout, root, branch, deadline)? == commit).then_some(())
}

/// The paths one NUL-separated `git diff` lists, from the checkout root.
fn listed_paths<const N: usize>(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    root: &Path,
    args: [&str; N],
    deadline: Instant,
) -> Option<HashSet<String>> {
    nul_paths(&checkout_git(checkout, root, args, deadline)?)
}

/// The names in NUL-terminated Git output; `None` when it is cut short or not UTF-8.
fn nul_paths(output: &[u8]) -> Option<HashSet<String>> {
    let listed = std::str::from_utf8(output).ok()?;
    (listed.is_empty() || listed.ends_with('\0')).then(|| {
        listed
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// The paths the merge in progress left conflicted; `None` when there are none.
fn conflicted_paths(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    root: &Path,
    deadline: Instant,
) -> Option<HashSet<String>> {
    let output = checkout_output(deadline, |timeout| checkout.conflicted_paths(root, timeout))?;
    nul_paths(&output).filter(|paths| !paths.is_empty())
}

/// The conflicted path that `path` names.
fn conflicted_file<'c>(
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    root: &Path,
    conflicted: &'c HashSet<String>,
    path: &str,
    cwd: Option<&Path>,
) -> Option<&'c str> {
    let resolved = checkout.resolve_tool_path(path, cwd).ok().flatten()?;
    let relative = resolved.strip_prefix(root).ok()?;
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    conflicted.get(relative.to_str()?).map(String::as_str)
}

/// The files a patch or a change list names; empty only when the input holds neither. `None`
/// refuses the input.
fn named_targets<'a>(event: &HookEvent, input: &'a Map<String, Value>) -> Option<Vec<&'a str>> {
    let mut targets = Vec::new();
    // An adapter can move the provider's tool name from the data to the metadata.
    let is_patch = input.contains_key("patch")
        || input.contains_key("diff")
        || [
            event.data.get("_original_tool_name"),
            event.metadata.get("original_tool_name"),
        ]
        .into_iter()
        .any(|name| compact_tool_name(name) == "applypatch");
    let changes = input.get("changes");
    if (is_patch || changes.is_some())
        && (input.contains_key("cwd") || input.contains_key("workdir"))
    {
        return None;
    }
    if is_patch {
        let mut has_target = false;
        for (key, value) in input {
            let is_patch_text = PATCH_TEXT_FIELDS.contains(&key.as_str());
            let Some(text) = value.as_str() else {
                if is_patch_text {
                    return None;
                }
                continue;
            };
            let known = targets.len();
            patch_targets(text, &mut targets)?;
            has_target |= is_patch_text && targets.len() > known;
        }
        if !has_target {
            return None;
        }
    }
    let Some(changes) = changes else {
        return Some(targets);
    };
    let changes = changes.as_array()?;
    if changes.is_empty() {
        return None;
    }
    for change in changes {
        change_targets(change.as_object()?, &mut targets)?;
    }
    Some(targets)
}

/// Add each path a patch header names. A header outside the known forms refuses the text, and so
/// does one that shares its line with another line separator.
fn patch_targets<'a>(text: &'a str, targets: &mut Vec<&'a str>) -> Option<()> {
    for line in text.split('\n') {
        if !py_splitlines(line)
            .into_iter()
            .any(|part| py_strip(part).starts_with("***"))
        {
            continue;
        }
        if let Some(path) = PATCH_PATH_HEADERS
            .iter()
            .find_map(|header| line.strip_prefix(header))
        {
            targets.push(literal_path(path)?);
        } else if !PATCH_MARKERS.contains(&py_strip(line)) {
            return None;
        }
    }
    Some(())
}

/// Add each path one change entry names: its own and a move destination. The entry's `diff` and
/// `content` hold file text and are not searched for names.
fn change_targets<'a>(change: &'a Map<String, Value>, targets: &mut Vec<&'a str>) -> Option<()> {
    targets.push(literal_path(change.get("path")?.as_str()?)?);
    for (key, value) in change {
        match key.as_str() {
            "path" => {}
            "diff" | "content" if value.is_string() => {}
            "kind" => {
                let kind = value.as_object()?;
                let is_update = match kind.get("type")?.as_str()? {
                    "add" | "delete" => false,
                    "update" => true,
                    _ => return None,
                };
                for (key, value) in kind {
                    match (key.as_str(), value) {
                        ("type", _) => {}
                        ("move_path", Value::Null) if is_update => {}
                        ("move_path", Value::String(path)) if is_update => {
                            targets.push(literal_path(path)?);
                        }
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    Some(())
}

/// A path that the tool and the checkout read the same way. The checkout would expand a leading
/// `~`, which a patch takes literally and a shell tool's directory may.
fn literal_path(path: &str) -> Option<&str> {
    (!path.is_empty()
        && !path.starts_with('~')
        && py_strip(path) == path
        && !path
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')))
    .then_some(path)
}

fn branch_revision(branch: &str) -> Option<String> {
    // A registered branch name is a literal ref, never a caller-supplied rev expression.
    if branch.starts_with('-')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch
            .chars()
            .any(|ch| ch.is_ascii_control() || " ~^:?*[\\".contains(ch))
        || branch.contains("@{")
        || branch
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return None;
    }
    Some(format!("refs/heads/{branch}^{{commit}}"))
}
