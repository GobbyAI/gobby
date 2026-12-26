use std::collections::HashSet;
use std::path::Path;

use gobby_sessions::approval_policy::{
    approval_key_for_tool, find_out_of_repo_write_path, has_readable_write_targets,
};
use serde_json::{Value, json};

use super::super::{Callbacks, interactions::PlanOutcome};
use super::wire::nonempty;
use crate::turn_hooks::{PendingAsk, ToolCall, ToolGate, ToolInput};
use crate::ws_reconnect::ReconnectPlan;

pub(super) struct Execution {
    pub(super) id: String,
    pub(super) call: ToolCall,
    pub(super) writes: bool,
}

pub(super) enum Decision {
    Allow,
    Ask(PendingAsk),
    Plan(ReconnectPlan),
}

impl Execution {
    pub(super) fn decode(tool: &Value, cwd: &Path) -> Option<Self> {
        if tool["type"] != "tool_use" {
            return None;
        }
        let id = nonempty(&tool["id"])?.to_owned();
        let original_name = nonempty(&tool["name"])?;
        let mut name = canonical_tool_name(original_name)?;
        let mut input = tool["input"].as_object()?.clone();
        match original_name {
            "Create" => name = "Write".into(),
            "ApplyPatch" => {
                name = "Edit".into();
                let paths = patch_paths(nonempty(input.get("patch")?)?)?;
                input.insert("file_paths".into(), json!(paths));
            }
            _ => {}
        }
        let file_write = matches!(name.as_str(), "Write" | "Edit" | "NotebookEdit");
        if file_write
            && (!has_readable_write_targets(&input)
                || find_out_of_repo_write_path(&name, &input, cwd, None).is_some())
        {
            return None;
        }
        let writes = file_write || name == "Bash";
        if name == "Bash" && input.get("command").and_then(nonempty).is_none() {
            return None;
        }
        if !writes
            && !name.starts_with("mcp__")
            && !matches!(
                name.as_str(),
                "Read"
                    | "Glob"
                    | "Grep"
                    | "LS"
                    | "TodoWrite"
                    | "WebSearch"
                    | "FetchUrl"
                    | "ExitSpecMode"
            )
        {
            return None;
        }
        let call = ToolCall {
            name,
            input: Value::Object(input),
            tool_use_id: Some(id.clone()),
        };
        Some(Self { id, call, writes })
    }

    pub(super) async fn gate(&self, callbacks: &Callbacks, turn: &str) -> Option<Decision> {
        let hooks = callbacks.hooks(turn).ok()?;
        if self.call.name == "ExitSpecMode" {
            let content = nonempty(&self.call.input["plan"])?;
            hooks.plan_permission(&self.id).await.ok()?;
            return Some(Decision::Plan(ReconnectPlan {
                content: content.to_owned(),
                allowed_prompts: json!([]),
                source: None,
                options: Vec::new(),
            }));
        }
        let answer = hooks.before_tool(self.call.clone()).await;
        match answer.gate {
            ToolGate::Allow(ToolInput::Unchanged(input)) if input == self.call.input => {
                Some(Decision::Allow)
            }
            ToolGate::Ask(pending) => Some(Decision::Ask(pending)),
            _ => None,
        }
    }

    pub(super) async fn resolve(
        &self,
        callbacks: &Callbacks,
        turn: &str,
        decision: Decision,
    ) -> bool {
        match decision {
            Decision::Allow => true,
            Decision::Plan(plan) => matches!(
                callbacks.plan(turn, &self.id, plan).await,
                Ok(PlanOutcome::Approved)
            ),
            Decision::Ask(pending) => {
                let Some(input) = self.call.input.as_object() else {
                    return false;
                };
                let key = approval_key_for_tool(&self.call.name, input);
                if callbacks
                    .approval_without_call(turn, &self.id, &key, input.clone())
                    .await
                    .is_err()
                {
                    return false;
                }
                matches!(pending.confirm().await, Ok(ToolInput::Unchanged(input)) if input == self.call.input)
            }
        }
    }
}

pub(super) fn batch(params: &Value, cwd: &Path) -> Option<Vec<Execution>> {
    let options = params["options"].as_array()?;
    if options
        .iter()
        .any(|option| nonempty(&option["value"]).is_none())
        || !options
            .iter()
            .any(|option| option["value"] == "proceed_once")
    {
        return None;
    }
    let tools = params["toolUses"].as_array()?;
    if tools.is_empty() {
        return None;
    }
    let mut ids = HashSet::new();
    tools
        .iter()
        .map(|entry| {
            let execution = Execution::decode(&entry["toolUse"], cwd)?;
            ids.insert(execution.id.clone()).then_some(execution)
        })
        .collect()
}

fn patch_paths(patch: &str) -> Option<Vec<&str>> {
    let mut lines = patch.lines();
    if lines.next()? != "*** Begin Patch" || lines.next_back()? != "*** End Patch" {
        return None;
    }
    let mut paths = Vec::new();
    for line in lines {
        if let Some(path) = [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ]
        .into_iter()
        .find_map(|marker| line.strip_prefix(marker))
        {
            if path.trim().is_empty() || path.trim() != path {
                return None;
            }
            paths.push(path);
        } else if line.starts_with("*** ") && line != "*** End of File" {
            return None;
        }
    }
    (!paths.is_empty()).then_some(paths)
}

fn canonical_tool_name(name: &str) -> Option<String> {
    if name == "Execute" {
        return Some("Bash".into());
    }
    if let Some(canonical) = name.strip_prefix("mcp__") {
        let (server, tool) = canonical.split_once("__")?;
        return mcp_name(server, tool);
    }
    if let Some((server, tool)) = name.split_once("___") {
        return mcp_name(server, tool);
    }
    valid_name(name).then(|| name.to_owned())
}

fn mcp_name(server: &str, tool: &str) -> Option<String> {
    (valid_name(server) && valid_name(tool)).then(|| format!("mcp__{server}__{tool}"))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('_')
        && !name.ends_with('_')
        && !name.contains("__")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

#[cfg(test)]
mod tests;
