use std::{fmt::Write as _, time::Duration};

use serde_json::json;

use super::*;
use crate::command::comms::Console;

const MCP_DEADLINE: Duration = Duration::from_secs(30);

pub(super) async fn run(
    verb: Verb,
    args: Args<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    match verb {
        Verb::Spawn => spawn(&args, context).await,
        Verb::Cleanup => cleanup(&args, context).await,
        _ => {
            let mut confirm = |question: &str| match Console::stdin() {
                Ok(mut console) => console.confirm(question).map_err(OperatorOutput::from),
                Err(problem) => Err(OperatorOutput::from_error(error(format!(
                    "Error: {problem}"
                )))),
            };
            terminate(verb, &args, context, &mut confirm).await
        }
    }
}

async fn relay(
    client: &OperatorClient,
    tool: &str,
    arguments: &Value,
) -> Result<Value, CommandError> {
    client
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "gobby-agents", "tools", tool],
            &[],
            None,
            Some(arguments),
            MCP_DEADLINE,
        )
        .await?
        .into_json()
}

async fn spawn(args: &Args<'_>, context: &OperatorContext) -> Result<OperatorOutput, CommandError> {
    let client = context.client()?;
    let parent = session(
        args.get("--session").unwrap_or_default(),
        &context.cwd,
        &client,
    )
    .await?;
    let timeout = args
        .get("--timeout")
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(120.0);
    let mut request = json!({
        "prompt": args.word,
        "parent_session_id": parent,
        "provider": args.get("--provider").unwrap_or("claude"),
        "timeout": timeout,
        "claim": !args.has("--no-claim"),
    });
    for (flag, field) in [
        ("--workflow", "workflow"),
        ("--task", "task_id"),
        ("--model", "model"),
        ("--network", "network"),
    ] {
        if let Some(value) = args.get(flag).filter(|value| !value.is_empty()) {
            request[field] = json!(value);
        }
    }
    if let Some(effort) = args
        .get("--reasoning-effort")
        .filter(|value| !value.is_empty())
    {
        request["reasoning_effort"] = json!(effort);
        request["reasoning_required"] = json!(args.has("--reasoning-required"));
    }
    let reply = relay(&client, "spawn_agent", &request).await?;
    let success = reply["success"] == true;
    if args.has("--json") {
        let mut result = OperatorOutput::json(&reply)?;
        result.exit = i32::from(!success);
        return Ok(result);
    }
    if !success {
        return Err(error(format!(
            "Failed to start agent: {}",
            reply["error"].as_str().unwrap_or("Unknown error")
        )));
    }
    let reply = &reply["result"];
    let get = |key: &str| reply.get(key).map_or_else(|| "unknown".to_owned(), display);
    let mut rendered = format!(
        "Started agent run: {}\n  Child session: {}\n  Status: {}\n",
        get("run_id"),
        get("child_session_id"),
        get("status")
    );
    if let Some(message) = reply["message"].as_str().filter(|value| !value.is_empty()) {
        let _ = writeln!(rendered, "  {message}");
    }
    if let Some(reason) = reply["reasoning"]["message"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        let _ = writeln!(rendered, "  Reasoning: {reason}");
    }
    if let Some(content) = reply["output"].as_str().filter(|value| !value.is_empty()) {
        let _ = writeln!(rendered, "\nOutput:\n{content}");
    }
    Ok(stdout(rendered))
}

async fn terminate(
    verb: Verb,
    args: &Args<'_>,
    context: &OperatorContext,
    confirm: &mut impl FnMut(&str) -> Result<bool, OperatorOutput>,
) -> Result<OperatorOutput, CommandError> {
    let stopping = matches!(verb, Verb::Stop);
    let yes = args.has("--yes");
    if stopping && !yes {
        match confirm("Are you sure you want to stop this agent run?") {
            Ok(true) => {}
            Ok(false) => return Ok(output(1, String::new(), "Aborted!\n".to_owned())),
            Err(output) => return Ok(output),
        }
    }
    if args.word.trim().is_empty() {
        return Err(error("Error: Agent run reference cannot be empty"));
    }
    let client = context.client()?;
    let run = run_detail(&client, args.word).await?;
    let id = run["id"]
        .as_str()
        .ok_or_else(|| CommandError::connection("missing agent run ID"))?;
    let (force, stop) = (args.has("--force"), args.has("--stop"));
    if stopping {
        let status = text(&run["status"]);
        if !matches!(status, "pending" | "running") {
            return Err(error(format!(
                "Error: Cannot stop agent in status: {status}"
            )));
        }
    } else if !yes {
        let action = if force {
            "Force kill agent"
        } else {
            "Kill agent"
        };
        let workflow = if stop { " and end workflow for" } else { "" };
        let safe_id = escape_terminal_text(prefix(id, 12));
        match confirm(&format!("{action}{workflow} {safe_id}?")) {
            Ok(true) => {}
            Ok(false) => return Ok(OperatorOutput::default()),
            Err(output) => return Ok(output),
        }
    }
    let (tool, arguments) = if stopping {
        ("stop_agent", json!({"run_id": id}))
    } else {
        (
            "kill_agent",
            json!({"run_id": id, "force": force, "stop": stop}),
        )
    };
    let reply = relay(&client, tool, &arguments).await?;
    if reply["success"] != true {
        return Err(error(format!(
            "Error: Failed: {}",
            display(&reply["error"])
        )));
    }
    if stopping {
        return Ok(stdout(format!("Stopped agent run: {id}\n")));
    }
    let reply = reply
        .get("result")
        .filter(|result| result.is_object())
        .unwrap_or(&reply);
    let mut rendered = format!(
        "{}\n",
        reply
            .get("message")
            .map_or_else(|| format!("Killed agent {id}"), display)
    );
    if reply["found_via"] == "pgrep" {
        let _ = writeln!(
            rendered,
            "  (found via pgrep, PID {})",
            display(&reply["pid"])
        );
    }
    if reply["already_dead"] == true {
        rendered.push_str("  (process was already terminated)\n");
    }
    if reply["workflow_stopped"] == true {
        rendered.push_str("  (workflow ended)\n");
    }
    Ok(stdout(rendered))
}

async fn cleanup(
    args: &Args<'_>,
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let timeout = args
        .get("--timeout")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(30);
    if args.has("--dry-run") {
        let timeout = timeout.to_string();
        let body = context
            .client()?
            .request(
                Method::GET,
                &["api", "agents", "operator", "cleanup-preview"],
                &[("timeout_minutes", &timeout)],
                None,
                None,
            )
            .await?
            .into_json()?;
        let mut rendered = String::new();
        for (status, age, action) in [
            ("running", timeout.as_str(), "started"),
            ("pending", "60", "created"),
        ] {
            let _ = writeln!(
                rendered,
                "Stale {status} runs (>{age}m): {}",
                display(&body[format!("{status}_count")])
            );
            let timestamp = format!("{action}_at");
            if let Some(samples) = body[status].as_array() {
                for row in samples.iter().take(5) {
                    let _ = writeln!(
                        rendered,
                        "  {}: {action} {}",
                        text(&row["id"]),
                        text(&row[&timestamp])
                    );
                }
            }
        }
        return Ok(stdout(rendered));
    }
    if timeout < 1 {
        return Err(error(
            "Error: Agent cleanup failed: timeout_minutes must be positive",
        ));
    }
    let result = context
        .client()?
        .request(
            Method::POST,
            &["api", "agents", "cleanup"],
            &[],
            None,
            Some(&json!({"timeout_minutes": timeout})),
        )
        .await
        .and_then(|reply| reply.into_json())
        .map_err(|problem| error(format!("Error: Agent cleanup failed: {}", problem.message)))?;
    let Some(ids) = result["run_ids"]
        .as_array()
        .filter(|ids| ids.iter().all(Value::is_string))
    else {
        return Err(error(
            "Error: Agent cleanup failed: Daemon cleanup response has invalid run_ids",
        ));
    };
    Ok(stdout(format!(
        "Cleaned up {} stale agent runs.\n",
        ids.len()
    )))
}
