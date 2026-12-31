use std::{fmt::Write as _, time::Duration};

use serde_json::json;

use super::*;
use crate::command::operator::Fetched;

const PATH: &[&str] = &["api", "agents", "definitions"];
const PROJECT_HEADER: &str = "x-gobby-definition-project-id";

pub(super) async fn run(
    verb: Verb,
    args: Args<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let client = context.client()?;
    let project = client.resolve_project(&context.cwd, None).await?;
    let mut query = Vec::new();
    if let Some(project) = project.as_deref() {
        query.push(("project_id", project));
    }
    if matches!(verb, Verb::Show) {
        return show(&client, &args, &query).await;
    }
    query.insert(0, ("resolved", "true"));
    if args.has("--enabled") {
        query.push(("enabled", "true"));
    }
    if args.has("--disabled") {
        query.push(("enabled", "false"));
    }
    if let Some(surface) = args.get("--surface").filter(|surface| !surface.is_empty()) {
        query.push(("surface_filter", surface));
    }
    let body = client
        .request(Method::GET, PATH, &query, None, None)
        .await?
        .into_json()?;
    let Some(items) = body["definitions"].as_array() else {
        return Err(CommandError::connection(
            "invalid agent definition list response",
        ));
    };
    let agents: Vec<_> = items.iter().map(summary).collect();
    if args.has("--json") {
        return OperatorOutput::json(&json!({"agents": agents, "count": agents.len()}));
    }
    let mut stderr = String::new();
    if let Some(invalid) = body["invalid_definitions"].as_array() {
        for name in invalid.iter().filter_map(Value::as_str) {
            let _ = writeln!(
                stderr,
                "Skipping invalid agent definition {}",
                escape_terminal_text(name)
            );
        }
    }
    if agents.is_empty() {
        return Ok(output(
            0,
            "No agent definitions found.\n".to_owned(),
            stderr,
        ));
    }
    let mut rendered = format!("Found {} agent definition(s):\n\n", agents.len());
    for agent in agents {
        let status = if agent["enabled"] == true {
            "on "
        } else {
            "off"
        };
        let surfaces = fields(&agent["surfaces"]).join(",");
        let provider = agent["provider"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or("inherit");
        let model = agent["model"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map_or(String::new(), |value| format!(" {value}"));
        let desc = agent["description"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map_or(String::new(), |value| format!(" - {value}"));
        let _ = writeln!(
            rendered,
            "  {status}  {}  {provider}{model}  [{surfaces}]{desc}",
            text(&agent["name"])
        );
    }
    Ok(output(0, rendered, stderr))
}

async fn show(
    client: &OperatorClient,
    args: &Args<'_>,
    query: &[(&str, &str)],
) -> Result<OperatorOutput, CommandError> {
    let path = ["api", "agents", "definitions", args.word];
    let (reply, project) = match client
        .fetch(Method::GET, &path, query, Duration::from_secs(5))
        .await?
    {
        Fetched::Streaming(response) => {
            let project = response
                .headers()
                .get(PROJECT_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            (OperatorClient::read_reply(response).await?, project)
        }
        Fetched::Refused(reply) => (reply, None),
    };
    let name = escape_terminal_text(args.word);
    if reply.status == StatusCode::NOT_FOUND {
        return Err(error(format!("Agent definition not found: {name}")));
    }
    let mut item = reply.into_json()?["definition"].take();
    if !item["definition"].is_object() {
        return Err(error(format!(
            "Failed to parse agent definition '{name}': invalid stored definition"
        )));
    }
    if let Some(project) = project {
        item["project_id"] = json!(project);
    }
    let detail = detail(item);
    if args.has("--json") {
        OperatorOutput::json(&detail)
    } else {
        Ok(stdout(render_detail(&detail)))
    }
}

fn fields(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn summary(item: &Value) -> Value {
    let body = &item["definition"];
    let workflow = body.get("step_workflow").filter(|value| value.is_object());
    json!({
        "id": item["db_id"],
        "name": body["name"],
        "description": body["description"],
        "provider": body.get("provider").cloned().unwrap_or_else(|| json!("inherit")),
        "model": body["model"],
        "mode": body["mode"],
        "checkout_mode": body.get("checkout_mode").cloned().unwrap_or_else(|| json!("inherit")),
        "surfaces": body.get("surfaces").cloned().unwrap_or_else(|| json!(["spawn"])),
        "has_steps": workflow.is_some(),
        "step_count": workflow.and_then(|value| value["steps"].as_array()).map_or(0, Vec::len),
        "enabled": item["enabled"],
        "source": item["source"],
        "project_id": item["project_id"],
    })
}

fn detail(mut item: Value) -> Value {
    let mut summary = summary(&item);
    let body = item["definition"].as_object_mut();
    let Some(body) = body else { return summary };
    let scope = json!({"task_types": null, "categories": null, "own_claim_only": false, "assigned_only": false});
    let defaults = json!({
        "version": null,
        "sources": null,
        "prompts": {"persona": null, "agent": null},
        "execution_mode": "one_shot",
        "idle_ttl_seconds": null,
        "reasoning_effort": null,
        "reasoning_required": null,
        "fallback_agent": null,
        "fallbacks": [],
        "api_base": null,
        "network": "none",
        "prewarm_pre_commit_store": true,
        "base_branch": "inherit",
        "timeout": 0.0,
        "persistent_workspace": false,
        "read_all_agent_workspaces": false,
        "workflows": {
            "pipeline": null, "rules": [], "rule_selectors": {"include": [], "exclude": []},
            "variable_selectors": null, "skill_selectors": null, "skill_format": null, "variables": {},
        },
        "spawnable_agents": [],
        "reviews": [],
        "blocked_tools": [],
        "blocked_mcp_tools": [],
        "send_message_targets": ["parent"],
        "operator_messaging": false,
        "communications_admin": false,
        "capabilities": [],
        "direct_integration_commit_paths": [],
        "task_categories": [],
        "implementation_domains": [],
        "message_sender_capabilities": [],
        "spawner_capabilities": [],
        "monitor_report_recipients": [],
        "task_attestation_writes": [],
        "task_attestation_scope": scope,
        "task_attestation_kinds": {},
        "task_close_scope": scope,
        "task_land_scope": scope,
        "task_claim_scope": scope,
        "respect_task_protections": false,
        "supplemental_review": false,
        "step_workflow": null,
    });
    for (field, value) in defaults.as_object().into_iter().flatten() {
        summary[field] = body.shift_remove(field).map_or_else(
            || value.clone(),
            |provided| with_defaults(value.clone(), provided),
        );
    }
    if let Some(fields) = summary.as_object_mut() {
        for (field, value) in std::mem::take(body) {
            if !matches!(field.as_str(), "api_token" | "is_local") {
                fields.entry(field).or_insert(value);
            }
        }
    }
    summary["tags"] = item["tags"].take();
    summary
}

fn with_defaults(mut default: Value, provided: Value) -> Value {
    if let (Some(default), Value::Object(provided)) = (default.as_object_mut(), &provided) {
        for (field, value) in provided {
            let previous = default.get(field).cloned().unwrap_or(Value::Null);
            default.insert(field.clone(), with_defaults(previous, value.clone()));
        }
    } else {
        return provided;
    }
    default
}

fn render_detail(detail: &Value) -> String {
    let mut rendered = format!("Agent: {}\n", text(&detail["name"]));
    for (field, label, always) in [
        ("description", "Description", false),
        ("enabled", "Enabled", true),
        ("provider", "Provider", true),
        ("model", "Model", false),
        ("checkout_mode", "Checkout mode", true),
    ] {
        if always || !text(&detail[field]).is_empty() {
            let _ = writeln!(rendered, "{label}: {}", display(&detail[field]));
        }
    }
    let _ = writeln!(
        rendered,
        "Surfaces: {}\nSource: {}",
        fields(&detail["surfaces"]).join(", "),
        display(&detail["source"])
    );
    if let Some(project) = detail["project_id"].as_str() {
        let _ = writeln!(rendered, "Project: {project}");
    }
    if detail["timeout"]
        .as_f64()
        .is_some_and(|timeout| timeout != 0.0)
    {
        let _ = writeln!(rendered, "Timeout: {}", display(&detail["timeout"]));
    }
    for (field, label) in [("persona", "Persona"), ("agent", "Agent")] {
        if let Some(prompt) = detail["prompts"][field]
            .as_str()
            .filter(|value| !value.is_empty())
        {
            let _ = writeln!(rendered, "\n{label} prompt:\n{prompt}");
        }
    }
    if let Some(steps) = detail["steps"].as_array().filter(|steps| !steps.is_empty()) {
        let _ = writeln!(rendered, "\nSteps: {}", steps.len());
    }
    rendered
}
