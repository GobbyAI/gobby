//! MCP projection of the late-bound dream service.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolError};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::dream::{
    DreamApplyError, DreamRunRequest, DreamStoreError,
    service::{DreamBinding, UNAVAILABLE, status_payload, trigger_payload},
};

pub(crate) enum DreamTool {
    Trigger,
    Status,
    Decisions,
    Revert,
}

impl DreamTool {
    pub(crate) fn from_name(tool: &str) -> Option<Self> {
        match tool {
            "memory_dream" => Some(Self::Trigger),
            "memory_dream_status" => Some(Self::Status),
            "memory_dream_decisions" => Some(Self::Decisions),
            "memory_dream_revert" => Some(Self::Revert),
            _ => None,
        }
    }

    pub(crate) fn read_only(self) -> bool {
        matches!(self, Self::Status | Self::Decisions)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TriggerArgs {
    dry_run: bool,
    skip_consolidation: bool,
    memory_type: Option<String>,
    full_sweep: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    run_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionArgs {
    run_id: Uuid,
    #[serde(default)]
    offset: i64,
    #[serde(default = "default_limit")]
    limit: i64,
}

fn default_limit() -> i64 {
    50
}

pub(crate) async fn dispatch(
    binding: &DreamBinding,
    tool: &str,
    context: &ToolContext,
    arguments: Value,
) -> Result<Value, ToolError> {
    let tool = DreamTool::from_name(tool).ok_or_else(|| ToolError::UnknownTool {
        server: "gobby-memory".into(),
        tool: tool.into(),
    })?;
    if context.caller.is_none() {
        return Err(unverified());
    }
    let Some(service) = binding.get() else {
        return Ok(json!({"success": false, "error": UNAVAILABLE}));
    };
    match tool {
        DreamTool::Trigger => {
            let input: TriggerArgs = parse(arguments)?;
            // The gateway chooses the dispatch project before invoking the handler.
            let project_id = context
                .project_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| unverified())?;
            let request = DreamRunRequest {
                project_id,
                dry_run: input.dry_run,
                skip_consolidation: input.skip_consolidation,
                memory_type: input.memory_type,
                full_sweep: input.full_sweep,
                ..DreamRunRequest::default()
            };
            Ok(trigger_payload(Arc::clone(service).trigger(request).await))
        }
        DreamTool::Status => {
            let RunArgs { run_id } = parse(arguments)?;
            match service.status(run_id).await {
                Ok(Some(run)) => Ok(status_payload(run, false)),
                Ok(None) => Ok(missing_run(run_id)),
                Err(_) => Err(failed("Could not read memory dream run")),
            }
        }
        DreamTool::Decisions => {
            let DecisionArgs {
                run_id,
                offset,
                limit,
            } = parse(arguments)?;
            match service.decisions(run_id, offset, limit).await {
                Ok(page) => Ok(page),
                Err(
                    error @ (DreamStoreError::InvalidDecisionPage | DreamStoreError::UnknownRun(_)),
                ) => Err(ToolError::InvalidArguments(error.to_string())),
                Err(_) => Err(failed("Could not read memory dream decisions")),
            }
        }
        DreamTool::Revert => {
            let RunArgs { run_id } = parse(arguments)?;
            match Arc::clone(service).revert(run_id).await {
                Ok(result) => Ok(result),
                Err(DreamApplyError::UnknownRun(_)) => Ok(missing_run(run_id)),
                Err(_) => Err(failed("Could not revert memory dream run")),
            }
        }
    }
}

fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments)
        .map_err(|_| ToolError::InvalidArguments("Invalid memory dream arguments".into()))
}

fn unverified() -> ToolError {
    ToolError::Failed {
        code: "FORBIDDEN".into(),
        message: super::scope::UNVERIFIED.into(),
    }
}

fn missing_run(run_id: Uuid) -> Value {
    json!({"success": false, "error": format!("Dream run not found: {run_id}")})
}

fn failed(message: &str) -> ToolError {
    ToolError::Failed {
        code: "INTERNAL_ERROR".into(),
        message: message.into(),
    }
}
