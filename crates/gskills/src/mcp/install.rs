use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::require_caller;
use crate::install::{InstallFixture, InstallSource};

pub(super) fn tool(install: &Arc<InstallFixture>) -> ToolDefinition {
    let install = Arc::clone(install);
    ToolDefinition::from_input_schema(
        "install_skill",
        "Install a skill from a local path, GitHub URL, or ZIP archive. Auto-detects source type.",
        json!({
            "type":"object",
            "properties":{
                "source":{"type":["string","null"]},
                "project_scoped":{"type":"boolean","default":false},
            },
            "required":[],
        }),
        move |context, value| {
            let install = Arc::clone(&install);
            async move { run(&install, &context, value).await }
        },
    )
    .read_only(false)
}

#[derive(Deserialize)]
struct Args {
    source: Option<String>,
    #[serde(default)]
    project_scoped: bool,
}

async fn run(
    install: &InstallFixture,
    context: &ToolContext,
    value: Value,
) -> Result<Value, ToolError> {
    require_caller(context)?;
    let args: Args = serde_json::from_value(value)
        .map_err(|_| ToolError::InvalidArguments("Invalid skill install arguments".to_owned()))?;
    let Some(source) = args
        .source
        .as_deref()
        .map(str::trim)
        .filter(|source| !source.is_empty())
    else {
        return Ok(failure("source parameter is required"));
    };
    let project = if args.project_scoped {
        let Some(project) = caller_project(context) else {
            return Ok(failure(
                "project_scoped install needs a caller project; run it from a session bound to a project",
            ));
        };
        Some(project)
    } else {
        None
    };
    let snapshot = match install
        .acquire_one(InstallSource::Import(source.to_owned()), project)
        .await
    {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(failure(error.public_error().message())),
    };
    let name = snapshot.skill.name.clone();
    let origin = snapshot.origin.as_str();
    let result = match install.publish(snapshot, project).await {
        Ok(receipt) => {
            json!({"success":true,"installed":true,"skill_id":receipt.id,"skill_name":name,"source_type":origin})
        }
        Err(error) => failure(error.public_error().message()),
    };
    Ok(result)
}

pub(super) fn caller_project(context: &ToolContext) -> Option<Uuid> {
    let project = match context.caller.as_ref()? {
        ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. } => project_id,
        ToolCaller::DaemonOwned { launcher } => launcher.run_fact()?.project_id(),
        ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. } => return None,
    };
    Uuid::parse_str(project).ok()
}

fn failure(message: &str) -> Value {
    json!({"success":false,"error":message})
}
