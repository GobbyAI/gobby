use std::{fmt::Write as _, path::Path};

use super::*;

const RUN_FIELDS: &[&str] = &[
    "child_status",
    "wait_kind",
    "blocked_on_parent",
    "last_progress_at",
    "progress_age_seconds",
    "stall_suspected",
    "run_id",
    "id",
    "session_id",
    "parent_session_id",
    "machine_id",
    "child_session_id",
    "claimed_session_id",
    "workflow_name",
    "agent_name",
    "provider",
    "model",
    "is_local",
    "requested_reasoning_effort",
    "effective_reasoning_effort",
    "reasoning_required",
    "reasoning_status",
    "reasoning_message",
    "status",
    "prompt",
    "result",
    "error",
    "tool_calls_count",
    "turns_used",
    "started_at",
    "completed_at",
    "created_at",
    "updated_at",
    "task_id",
    "pid",
    "terminal_id",
    "worktree_id",
    "clone_id",
    "timeout_seconds",
    "continuation_prompt",
    "terminal_reason",
    "resume_metadata_json",
    "capture_id",
    "capture_revision",
    "pending_terminal_action",
    "pending_terminal_reason",
    "termination_requested_at",
    "sandbox",
];

pub(super) async fn run(
    verb: Verb,
    args: Args<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    if matches!(verb, Verb::RunsShow | Verb::Status) && args.word.trim().is_empty() {
        return Err(error("Error: Agent run reference cannot be empty"));
    }
    let client = context.client()?;
    match verb {
        Verb::RunsList => list(&args, &context.cwd, &client).await,
        Verb::Stats => stats(&args, &context.cwd, &client).await,
        Verb::Steps | Verb::Check => inspect(verb, &args, &context.cwd, &client).await,
        _ => {
            let row = run_detail(&client, args.word).await?;
            if matches!(verb, Verb::Status) {
                Ok(stdout(status(&row)))
            } else if args.has("--json") {
                OperatorOutput::json(&ordered_run(row))
            } else {
                Ok(stdout(show(&row)))
            }
        }
    }
}

fn ordered_run(mut row: Value) -> Value {
    let Some(fields) = row.as_object_mut() else {
        return row;
    };
    let mut ordered = serde_json::Map::new();
    for key in RUN_FIELDS {
        if let Some(value) = fields.shift_remove(*key) {
            ordered.insert((*key).to_owned(), value);
        }
    }
    ordered.extend(std::mem::take(fields));
    Value::Object(ordered)
}

async fn get(
    client: &OperatorClient,
    route: &str,
    query: &[(&str, &str)],
) -> Result<Value, CommandError> {
    client
        .request(
            Method::GET,
            &["api", "agents", "operator", route],
            query,
            None,
            None,
        )
        .await?
        .into_json()
}

async fn parent(
    args: &Args<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<Option<String>, CommandError> {
    match args
        .get("--session")
        .filter(|reference| !reference.is_empty())
    {
        Some(reference) => session(reference, cwd, client).await.map(Some),
        None => Ok(None),
    }
}

async fn list(
    args: &Args<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parent = parent(args, cwd, client).await?;
    let mut query = vec![("limit", args.get("--limit").unwrap_or("20"))];
    if let Some(parent) = parent.as_deref() {
        query.push(("session_id", parent));
    }
    if let Some(status) = args.get("--status") {
        query.push(("status", status));
    }
    let mut reply = get(client, "runs", &query).await?;
    let Value::Array(rows) = reply["runs"].take() else {
        return Err(CommandError::connection("invalid agent run list response"));
    };
    if args.has("--json") {
        return OperatorOutput::json(&Value::Array(rows.into_iter().map(ordered_run).collect()));
    }
    if rows.is_empty() {
        return Ok(stdout("No agent runs found.\n".to_owned()));
    }
    let mut rendered = format!("Found {} agent run(s):\n\n", rows.len());
    for row in rows {
        let status = text(&row["status"]);
        let prompt = text(&row["prompt"]);
        let clipped = prefix(prompt, 40);
        let tail = if clipped.len() < prompt.len() {
            "..."
        } else {
            ""
        };
        let _ = writeln!(
            rendered,
            "{} {}  {status:<10} {:<8} {}{tail}",
            icon(status),
            prefix(text(&row["id"]), 12),
            text(&row["provider"]),
            clipped.replace('\n', " ")
        );
    }
    Ok(stdout(rendered))
}

fn icon(status: &str) -> char {
    match status {
        "pending" => '○',
        "running" => '◐',
        "success" => '✓',
        "error" => '✗',
        "timeout" => '⏱',
        "cancelled" => '⊘',
        _ => '?',
    }
}

fn status(row: &Value) -> String {
    let status = text(&row["status"]);
    let mut rendered = format!("{} {}: {status}\n", icon(status), text(&row["id"]));
    if status == "running" && !row["started_at"].is_null() {
        let _ = writeln!(
            rendered,
            "   Running since: {}\n   Turns used: {}",
            display(&row["started_at"]),
            display(&row["turns_used"])
        );
    } else if !matches!(status, "pending" | "running") {
        for (key, label) in [("completed_at", "Completed"), ("error", "Error")] {
            let value = text(&row[key]);
            if !value.is_empty() {
                let _ = writeln!(rendered, "   {label}: {value}");
            }
        }
    }
    rendered
}

fn show(row: &Value) -> String {
    let mut rendered = format!(
        "Agent Run: {}\nStatus: {}\nProvider: {}\n",
        text(&row["id"]),
        text(&row["status"]),
        text(&row["provider"])
    );
    for (key, label) in [
        ("model", "Model"),
        ("parent_session_id", "Parent Session"),
        ("child_session_id", "Child Session"),
        ("workflow_name", "Workflow"),
    ] {
        let value = text(&row[key]);
        if !value.is_empty() || key == "parent_session_id" {
            let _ = writeln!(rendered, "{label}: {}", display(&row[key]));
        }
    }
    for (key, label) in [("prompt", "Prompt"), ("result", "Result")] {
        let value = text(&row[key]);
        if !value.is_empty() || key == "prompt" {
            let clipped = prefix(value, 500);
            let _ = writeln!(rendered, "\n{label}:\n{clipped}");
            if clipped.len() < value.len() {
                rendered.push_str("...\n");
            }
        }
    }
    if let Some(message) = row["error"].as_str().filter(|message| !message.is_empty()) {
        let _ = writeln!(rendered, "\nError: {message}");
    }
    let _ = writeln!(
        rendered,
        "\nTurns Used: {}\nTool Calls: {}\nCreated: {}",
        display(&row["turns_used"]),
        display(&row["tool_calls_count"]),
        display(&row["created_at"])
    );
    for (key, label) in [("started_at", "Started"), ("completed_at", "Completed")] {
        if let Some(value) = row[key].as_str() {
            let _ = writeln!(rendered, "{label}: {value}");
        }
    }
    rendered
}

async fn stats(
    args: &Args<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let parent = parent(args, cwd, client).await?;
    let query: Vec<_> = parent
        .as_deref()
        .map(|id| ("session_id", id))
        .into_iter()
        .collect();
    let counts = get(client, "run-stats", &query).await?;
    let total = counts["total"]
        .as_u64()
        .ok_or_else(|| CommandError::connection("invalid agent run statistics"))?;
    if let Some(parent) = parent {
        return Ok(stdout(format!(
            "Agent Statistics for session {}:\n  Total Runs: {total}\n",
            prefix(&parent, 12)
        )));
    }
    let mut rendered = format!("Agent Run Statistics:\n  Total Runs: {total}\n");
    for (key, label) in [
        ("running", "Running"),
        ("pending", "Pending"),
        ("success", "Success"),
        ("error", "Error"),
        ("timeout", "Timeout"),
        ("cancelled", "Cancelled"),
    ] {
        let _ = writeln!(rendered, "  {label}: {}", display(&counts[key]));
    }
    if total > 0 {
        let rate = counts["success"].as_f64().unwrap_or(0.0)
            / counts["total"].as_f64().unwrap_or(1.0)
            * 100.0;
        let _ = writeln!(rendered, "\n  Success Rate: {rate:.1}%");
    }
    Ok(stdout(rendered))
}

async fn inspect(
    verb: Verb,
    args: &Args<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let project = client.resolve_project(cwd, None).await?;
    let mut query = Vec::new();
    if let Some(project) = project.as_deref() {
        query.push(("project_id", project));
    }
    if matches!(verb, Verb::Check) {
        query.insert(0, ("name", args.word));
        let reply = get(client, "check", &query).await?;
        let valid = reply["valid"] == true;
        let mut result = if args.has("--json") {
            OperatorOutput::json(&reply)?
        } else {
            stdout(render_check(&reply, valid))
        };
        result.exit = i32::from(!valid);
        return Ok(result);
    }
    let session = parent(args, cwd, client).await?;
    if let Some(session) = session.as_deref() {
        query.insert(0, ("session_id", session));
    }
    let reply = get(client, "steps", &query)
        .await
        .map_err(|problem| error(format!("Error: {}", problem.message)))?;
    if args.has("--json") {
        OperatorOutput::json(&reply)
    } else {
        Ok(stdout(render_steps(&reply)))
    }
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn render_steps(reply: &Value) -> String {
    let session = text(&reply["session_id"]);
    if reply["has_instance"] != true {
        return format!("No agent-step instance for session {session}\n");
    }
    let steps = array(&reply["steps"])
        .iter()
        .map(text)
        .collect::<Vec<_>>()
        .join(", ");
    let mut rendered = format!(
        "Session: {session}\nAgent: {}\nCurrent step: {}\nSteps: {steps}\n",
        text(&reply["agent_name"]),
        display(&reply["current_step"])
    );
    if let Some(exit) = reply["exit_condition"]
        .as_str()
        .filter(|exit| !exit.is_empty())
    {
        let _ = writeln!(rendered, "Exit: {exit}");
    }
    if let Some(variables) = reply["variables"]
        .as_object()
        .filter(|variables| !variables.is_empty())
    {
        rendered.push_str("Variables:\n");
        let ordered: std::collections::BTreeMap<_, _> = variables.iter().collect();
        for (name, value) in ordered {
            let _ = writeln!(rendered, "  {name} = {}", representation(value));
        }
    }
    rendered
}

fn representation(value: &Value) -> String {
    match value {
        Value::String(value) => python_repr(value),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(representation)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(key, value)| format!("{}: {}", python_repr(key), representation(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => display(value),
    }
}

fn render_check(reply: &Value, valid: bool) -> String {
    let verdict = if valid { "VALID" } else { "INVALID" };
    let mut rendered = format!("{verdict}\n  Agent: {}\n", display(&reply["workflow_name"]));
    let variables = array(&reply["variables_declared"]);
    if !variables.is_empty() {
        let _ = writeln!(
            rendered,
            "  Variables: {}",
            variables.iter().map(text).collect::<Vec<_>>().join(", ")
        );
    }
    rendered.push('\n');
    for item in array(&reply["items"]) {
        let level = match text(&item["level"]) {
            "error" => "ERROR",
            "warning" => "WARN ",
            _ => "info ",
        };
        let _ = writeln!(
            rendered,
            "  {level} {}: {}",
            text(&item["code"]),
            text(&item["message"])
        );
    }
    let trace = array(&reply["step_trace"]);
    if !trace.is_empty() {
        rendered.push_str("\n  Steps:\n");
        for step in trace {
            let _ = write!(rendered, "    {}", text(&step["name"]));
            if let Some(description) = step["description"]
                .as_str()
                .filter(|description| !description.is_empty())
            {
                let _ = write!(rendered, " — {description}");
            }
            rendered.push('\n');
        }
    }
    rendered
}
