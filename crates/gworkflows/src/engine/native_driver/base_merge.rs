//! Prove an original structured write belongs to a registered, conflicted base merge.

use std::collections::HashSet;
use std::path::{Component, Path};
use std::time::Instant;

use serde_json::Value;
use uuid::Uuid;

use super::{CheckoutReads, DeliveryNode, DriverStore, checkout_git, checkout_revision};
use crate::event::{HookEvent, HookEventType};
use crate::normalize::{original_tool_input_paths, tool_input_error};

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
    paths
        .all(|path| {
            let Some(resolved) = checkout.resolve_tool_path(path, Some(cwd)).ok().flatten() else {
                return false;
            };
            let Ok(relative) = resolved.strip_prefix(&root) else {
                return false;
            };
            relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
                && relative
                    .to_str()
                    .is_some_and(|path| conflicted.contains(path))
        })
        .then_some(())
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
