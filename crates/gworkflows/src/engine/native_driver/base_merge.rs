//! Prove a structured write belongs to a registered, conflicted base merge.
//!
//! The check reads the prepared event. For a patch or a change list, every file the input names
//! must be conflicted, and a path sent beside it must be one of those files. Input that cannot
//! be read in full is refused.

use std::collections::HashSet;
use std::path::{Component, Path};
use std::time::Instant;

use serde_json::{Map, Value};
use uuid::Uuid;

use super::{CheckoutReads, DeliveryNode, DriverStore, checkout_git, checkout_revision};
use crate::event::{HookEvent, HookEventType};
use crate::normalize::pyre::{py_splitlines, py_strip};
use crate::normalize::{compact_tool_name, original_tool_input_paths, tool_input_error};

const PATCH_TEXT_FIELDS: [&str; 4] = ["patch", "content", "text", "diff"];
const PATCH_PATH_HEADERS: [&str; 4] = [
    "*** Add File: ",
    "*** Update File: ",
    "*** Delete File: ",
    "*** Move to: ",
];
const PATCH_MARKERS: [&str; 3] = ["*** Begin Patch", "*** End Patch", "*** End of File"];

/// Called once, before the lifecycle can rewrite any part of this input.
pub(super) async fn conflicted_write(
    store: &impl DriverStore,
    checkout: &mut CheckoutReads<'_, DeliveryNode>,
    event: &HookEvent,
    session_id: Uuid,
    project_id: Uuid,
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
    if ["command", "cmd", "CommandLine"]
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

    let branches = store
        .base_merge_branches(session_id, project_id, &root)
        .await?;
    let integration = branch_revision(&branches.integration)?;
    let landing = branch_revision(&branches.landing)?;
    let merge_head = checkout_revision(checkout, &root, "MERGE_HEAD", deadline)?;
    let integration_tip = checkout_revision(checkout, &root, &integration, deadline)?;
    let landing_tip = checkout_revision(checkout, &root, &landing, deadline)?;
    if merge_head != integration_tip && merge_head != landing_tip {
        return None;
    }

    let output = checkout_git(
        checkout,
        &root,
        ["diff", "-z", "--name-only", "--diff-filter=U"],
        deadline,
    )?;
    let conflicted: HashSet<&str> = std::str::from_utf8(&output)
        .ok()?
        .strip_suffix('\0')?
        .split_terminator('\0')
        .filter(|path| !path.is_empty())
        .collect();
    let mut conflicted_file = |path: &str| {
        let resolved = checkout.resolve_tool_path(path, Some(cwd)).ok().flatten()?;
        let relative = resolved.strip_prefix(&root).ok()?;
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return None;
        }
        conflicted.get(relative.to_str()?).copied()
    };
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
/// `~`, which a patch takes literally.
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
