use std::{fmt::Write as _, time::Duration};

use reqwest::Method;
use serde_json::{json, Value};

use super::{
    click::{Click, ValueOption},
    operator::{escape_terminal_text, OperatorOutput},
    operator_dispatch::OperatorContext,
    CommandError,
};

const GROUP: Click<'static> = Click {
    command: "nodes",
    usage: "Usage: gobby nodes [OPTIONS] COMMAND [ARGS]...\n",
};
const LIST: Click<'static> = Click {
    command: "nodes list",
    usage: "Usage: gobby nodes list [OPTIONS]\n",
};
const GROUP_HELP: &str = "\n  Inspect the operator's nodes.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  list  List the operator's nodes; the daemon's own node is marked local.\n";
const LIST_HELP: &str = "\n  List the operator's nodes; the daemon's own node is marked local.\n\nOptions:\n  --node TEXT  Show only this node (ref, id, hostname, or label)\n  --json       Output as JSON\n  --help       Show this message and exit.\n";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (leaf, arguments) = match GROUP.subcommand(arguments, GROUP_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    if leaf != "list" {
        return GROUP.unknown_command(leaf);
    }
    let options = [ValueOption {
        long: "--node",
        short: None,
    }];
    let parsed = match LIST.parse(arguments, &["--json"], &options) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return LIST.help(LIST_HELP);
    }
    if let Err(output) = LIST.exact_positions(&parsed.positions, &[]) {
        return output;
    }
    list(context, parsed.value("--node"), parsed.has("--json"))
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

async fn list(
    context: &OperatorContext,
    node: Option<&str>,
    json_format: bool,
) -> Result<OperatorOutput, CommandError> {
    let client = context.client()?;
    let arguments = node.map_or_else(|| json!({}), |node| json!({"node": node}));
    let response = client
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "gobby-workspaces", "tools", "list_nodes"],
            &[],
            None,
            Some(&arguments),
            Duration::from_secs(30),
        )
        .await?;
    if !response.status.is_success() {
        return Err(click_error(&format!(
            "HTTP Error {}: {}",
            response.status.as_u16(),
            escape_terminal_text(&response.text)
        )));
    }
    let Some(outer) = response.body.filter(Value::is_object) else {
        return Err(click_error(
            "Invalid response from Gobby daemon for list_nodes: expected a JSON object",
        ));
    };
    let payload = outer
        .get("result")
        .filter(|value| value.is_object())
        .unwrap_or(&outer);
    if payload["success"].as_bool() == Some(false) {
        let reason = payload["error"]
            .as_str()
            .filter(|reason| !reason.is_empty())
            .unwrap_or("No failure reason was provided");
        let mut message = format!("Failed to list nodes: {}", escape_terminal_text(reason));
        if let Some(code) = payload["code"].as_str().filter(|code| !code.is_empty()) {
            let _ = write!(message, " ({})", escape_terminal_text(code));
        }
        return Err(click_error(&message));
    }
    if outer["success"].as_bool() != Some(true) {
        return Err(click_error(
            "Invalid response from Gobby daemon for list_nodes: missing boolean 'success'",
        ));
    }
    if json_format {
        return OperatorOutput::json(payload);
    }

    let mut stdout = String::new();
    let rows = payload["nodes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for row in rows.iter().filter(|row| row.is_object()) {
        let reference = row["ref"]
            .as_i64()
            .map_or_else(|| "None".into(), |n| n.to_string());
        let hostname = row["hostname"].as_str().unwrap_or("None");
        let _ = write!(stdout, "{reference}  {}", escape_terminal_text(hostname));
        if let Some(label) = row["label"].as_str().filter(|label| !label.is_empty()) {
            let _ = write!(stdout, "  {}", escape_terminal_text(label));
        }
        if row["local"].as_bool() == Some(true) {
            stdout.push_str("  local");
        }
        stdout.push('\n');
    }
    if stdout.is_empty() {
        stdout.push_str("No nodes found.\n");
    }
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

fn click_error(message: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Error: {message}"),
    }
}
