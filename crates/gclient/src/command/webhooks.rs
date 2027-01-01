use std::fmt::Write as _;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use super::click::{Click, ValueOption};
use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;

const DEADLINE: Duration = Duration::from_secs(30);
const GROUP: Click<'_> = Click {
    command: "webhooks",
    usage: "Usage: gobby webhooks [OPTIONS] COMMAND [ARGS]...\n",
};
const GROUP_HELP: &str = "\n  Manage webhook endpoints.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  list  List configured webhook endpoints.\n  test  Test a webhook endpoint by sending a test event.\n";
const LIST: Click<'_> = Click {
    command: "webhooks list",
    usage: "Usage: gobby webhooks list [OPTIONS]\n",
};
const LIST_HELP: &str = "\n  List configured webhook endpoints.\n\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n";
const TEST: Click<'_> = Click {
    command: "webhooks test",
    usage: "Usage: gobby webhooks test [OPTIONS] WEBHOOK_NAME\n",
};
const TEST_HELP: &str = "\n  Test a webhook endpoint by sending a test event.\n\n  WEBHOOK_NAME is the name of the webhook endpoint to test.\n\nOptions:\n  -e, --event TEXT  Event type to send (default: notification)\n  --json            Output as JSON\n  --help            Show this message and exit.\n";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (verb, arguments) = match GROUP.subcommand(arguments, GROUP_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    let event = [ValueOption {
        long: "--event",
        short: Some("-e"),
    }];
    let (click, help, value_options): (_, _, &[_]) = match verb {
        "list" => (LIST, LIST_HELP, &[]),
        "test" => (TEST, TEST_HELP, &event),
        _ => return GROUP.unknown_command(verb),
    };
    let parsed = match click.parse(arguments, &["--json"], value_options) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return click.help(help);
    }
    let as_json = parsed.has("--json");
    if verb == "list" {
        if !parsed.positions.is_empty() {
            return LIST.extra_arguments(&parsed.positions);
        }
        return list(context, as_json).await;
    }
    if let Err(output) = TEST.exact_positions(&parsed.positions, &["WEBHOOK_NAME"]) {
        return output;
    }
    test(
        context,
        parsed.positions[0],
        parsed.value("--event").unwrap_or("notification"),
        as_json,
    )
    .await
}

async fn request(
    context: &OperatorContext,
    method: Method,
    path: &[&str],
    body: Option<&Value>,
) -> Result<Value, String> {
    let client = context.client().map_err(|error| error.message)?;
    let reply = client
        .request_with_deadline(method, path, &[], None, body, DEADLINE)
        .await
        .map_err(|error| error.message)?;
    if reply.status != StatusCode::OK {
        return Err(format!("HTTP {}", reply.status.as_u16()));
    }
    reply
        .body
        .filter(Value::is_object)
        .ok_or_else(|| "Invalid webhook response".into())
}

fn request_failed(error: &str, action: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {}\n{action}\n", escape_terminal_text(error)),
        ..OperatorOutput::default()
    }
}

async fn list(context: &OperatorContext, as_json: bool) -> OperatorOutput {
    let answer = match request(context, Method::GET, &["api", "webhooks"], None).await {
        Ok(answer) => answer,
        Err(error) => return request_failed(&error, "Failed to list webhooks"),
    };
    if as_json {
        return OperatorOutput::json(&answer).unwrap_or_else(OperatorOutput::from_error);
    }
    let endpoints = answer["endpoints"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let stdout = if answer["enabled"] != true {
        "Webhook system is disabled in configuration.\nEnable with: hook_extensions.webhooks.enabled: true\n".into()
    } else if endpoints.is_empty() {
        concat!(
            "No webhook endpoints configured.\n\n",
            "Configure webhooks via gobby-config MCP tools or the web UI:\n",
            "  hook_extensions:\n    webhooks:\n      endpoints:\n",
            "        - name: my-webhook\n          url: https://example.com/hook\n"
        )
        .into()
    } else {
        list_endpoints(endpoints)
    };
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn list_endpoints(endpoints: &[Value]) -> String {
    let mut stdout = format!("Webhook Endpoints ({}):\n\n", endpoints.len());
    for endpoint in endpoints {
        let name = escape_terminal_text(endpoint["name"].as_str().unwrap_or_default());
        let status = if endpoint["enabled"] == false {
            "disabled"
        } else {
            "enabled"
        };
        let url = match endpoint.get("url") {
            Some(Value::Null) => "None",
            Some(Value::String(url)) => url,
            _ => "not configured",
        };
        let _ = writeln!(
            stdout,
            "  {name} [{status}]\n    URL: {}",
            escape_terminal_text(url)
        );
        let events: Vec<_> = endpoint["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if events.is_empty() {
            stdout.push_str("    Events: all\n");
        } else {
            let _ = writeln!(
                stdout,
                "    Events: {}",
                escape_terminal_text(&events.join(", "))
            );
        }
        if endpoint["can_block"] == true {
            stdout.push_str("    Can block: yes\n");
        }
    }
    stdout
}

async fn test(context: &OperatorContext, name: &str, event: &str, as_json: bool) -> OperatorOutput {
    let body = json!({"name": name, "event_type": event});
    let name = escape_terminal_text(name);
    let answer = match request(
        context,
        Method::POST,
        &["api", "webhooks", "test"],
        Some(&body),
    )
    .await
    {
        Ok(answer) => answer,
        Err(error) => return request_failed(&error, &format!("Failed to test webhook: {name}")),
    };
    if as_json {
        return OperatorOutput::json(&answer).unwrap_or_else(OperatorOutput::from_error);
    }
    let status = answer["status_code"].as_u64();
    if answer["success"] == true {
        let status = status.map_or_else(|| "unknown".into(), |status| status.to_string());
        let mut stdout = format!("Webhook '{name}' test successful!\n  Status: {status}\n");
        if let Some(ms) = answer["response_time_ms"].as_f64().filter(|ms| *ms != 0.0) {
            let _ = writeln!(stdout, "  Response time: {ms:.0}ms");
        }
        return OperatorOutput {
            stdout,
            ..OperatorOutput::default()
        };
    }
    let error = escape_terminal_text(answer["error"].as_str().unwrap_or("Unknown error"));
    OperatorOutput {
        exit: 1,
        stdout: status
            .filter(|status| *status != 0)
            .map_or_else(String::new, |status| format!("  Status: {status}\n")),
        stderr: format!("Webhook test failed: {error}\n"),
    }
}
